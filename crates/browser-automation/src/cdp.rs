use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, warn};

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Reply = oneshot::Sender<Result<Value>>;
struct PendingRequests(std::sync::Mutex<Option<HashMap<u64, Reply>>>);

impl PendingRequests {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<HashMap<u64, Reply>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn remove(&self, id: u64) -> Option<Reply> {
        self.lock().as_mut()?.remove(&id)
    }

    fn close(&self) {
        // Dropping all senders wakes callers, including those still waiting on the writer.
        let pending = self.lock().take();
        drop(pending);
    }
}

struct Registration<'a>(&'a PendingRequests, u64);

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.0.remove(self.1);
    }
}

struct Reader(Arc<PendingRequests>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.close();
    }
}

type Callback = Arc<dyn Fn(Value) + Send + Sync>;
type EventHandlers = Arc<RwLock<HashMap<String, Vec<Callback>>>>;

pub struct CdpClient {
    ws_tx: Mutex<futures_util::stream::SplitSink<WsStream, WsMessage>>,
    next_id: AtomicU64,
    pending: Arc<PendingRequests>,
    reader: tokio::task::JoinHandle<()>,
    event_handlers: EventHandlers,
    dispatcher: tokio::task::JoinHandle<()>,
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.reader.abort();
        self.dispatcher.abort();
    }
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Self> {
        let (ws_stream, _) = connect_async(url).await?;
        let (ws_tx, mut ws_rx) = ws_stream.split();

        let pending = Arc::new(PendingRequests(std::sync::Mutex::new(Some(HashMap::new()))));
        let event_handlers: EventHandlers = Arc::default();
        // Keep callback work off the socket reader, including on a single-thread runtime.
        // Process one event at a time to preserve registration and wire order.
        let (events, mut incoming) = mpsc::channel::<(Vec<Callback>, Value)>(128);
        let dispatcher = tokio::spawn(async move {
            while let Some((callbacks, params)) = incoming.recv().await {
                let result = tokio::task::spawn_blocking(move || {
                    for callback in callbacks {
                        callback(params.clone());
                    }
                })
                .await;
                if let Err(error) = result {
                    warn!(%error, "CDP event callback failed");
                }
            }
        });

        let guard = Reader(pending.clone());
        let handlers_clone = event_handlers.clone();

        let reader = tokio::spawn(async move {
            let guard = guard;
            while let Some(msg) = ws_rx.next().await {
                match msg {
                    Ok(WsMessage::Text(text)) => {
                        if let Ok(response) = serde_json::from_str::<CdpResponse>(&text) {
                            if let Some(id) = response.id {
                                if let Some(tx) = guard.0.remove(id) {
                                    let result = if let Some(error) = response.error {
                                        Err(anyhow!("CDP error {}: {}", error.code, error.message))
                                    } else {
                                        Ok(response.result.unwrap_or(Value::Null))
                                    };
                                    let _ = tx.send(result);
                                }
                            } else if let Some(method) = response.method {
                                debug!(method = %method, "CDP event received");
                                let callbacks = handlers_clone.read().await.get(&method).cloned();
                                if let Some(callbacks) = callbacks {
                                    let params = response.params.unwrap_or(Value::Null);
                                    if events.try_send((callbacks, params)).is_err() {
                                        warn!(%method, "CDP callback queue unavailable, dropping newest event");
                                    }
                                }
                            }
                        }
                    }
                    Ok(WsMessage::Close(_)) => break,
                    Err(e) => {
                        warn!("WebSocket error: {}", e);
                        break;
                    }
                    _ => {}
                }
            }
        });

        Ok(Self {
            ws_tx: Mutex::new(ws_tx),
            next_id: AtomicU64::new(1),
            pending,
            reader,
            dispatcher,
            event_handlers,
        })
    }

    pub async fn send_request(&self, method: &str, params: Value) -> Result<Value> {
        self.request(method, params, None, REQUEST_TIMEOUT).await
    }

    pub async fn send_request_to_session(
        &self,
        method: &str,
        params: Value,
        session_id: &str,
    ) -> Result<Value> {
        self.request(method, params, Some(session_id), REQUEST_TIMEOUT)
            .await
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: std::time::Duration,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = serde_json::to_string(&CdpRequest {
            id: Some(id),
            method: method.to_owned(),
            params: Some(params),
            session_id: session_id.map(str::to_owned),
        })?;
        let (tx, mut rx) = oneshot::channel();
        self.pending
            .lock()
            .as_mut()
            .ok_or_else(|| anyhow!("CDP connection closed"))?
            .insert(id, tx);
        let _registration = Registration(&self.pending, id);
        let send = async {
            self.ws_tx
                .lock()
                .await
                .send(WsMessage::Text(message.into()))
                .await
        };
        tokio::time::timeout(timeout, async {
            let response = tokio::select! {
                reply = &mut rx => reply,
                sent = send => {
                    if let Err(err) = sent {
                        self.pending.close();
                        return Err(err.into());
                    }
                    rx.await
                }
            };
            response.map_err(|_| anyhow!("CDP connection closed"))?
        })
        .await
        .map_err(|_| anyhow!("CDP request {method} timed out"))?
    }

    /// Callbacks run in order outside the reader. If 128 events are waiting,
    /// newer events are dropped so responses can still be received.
    pub async fn on_event<F>(&self, event_name: &str, handler: F)
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        let mut handlers = self.event_handlers.write().await;
        handlers
            .entry(event_name.to_owned())
            .or_insert_with(Vec::new)
            .push(Arc::new(handler));
    }
}

#[derive(Debug, Serialize)]
struct CdpRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CdpResponse {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<CdpError>,
}

#[derive(Debug, Deserialize)]
struct CdpError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    use super::CdpClient;

    #[tokio::test]
    async fn timeout_and_failed_write_release_pending_requests() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}", listener.local_addr()?);
        let (client, mut peer) = tokio::join!(CdpClient::connect(&url), async {
            accept_async(listener.accept().await.expect("accept").0)
                .await
                .expect("ws")
        });
        let client = Arc::new(client?);
        let error = client
            .request("timeout", json!({}), None, Duration::from_millis(25))
            .await
            .expect_err("timeout");
        assert!(error.to_string().contains("timed out"));
        assert!(client.pending.lock().as_ref().expect("open").is_empty());
        peer.next().await.expect("first")?;
        let pending = client.clone();
        let task = tokio::spawn(async move { pending.send_request("pending", json!({})).await });
        peer.next().await.expect("second")?;
        client.ws_tx.lock().await.close().await?;
        assert!(client.send_request("after close", json!({})).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), task)
                .await??
                .is_err()
        );
        assert!(client.pending.lock().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_late_reply_and_disconnect_clean_up() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}", listener.local_addr()?);
        let (client, mut peer) = tokio::join!(CdpClient::connect(&url), async {
            accept_async(listener.accept().await.expect("accept").0)
                .await
                .expect("ws")
        });
        let client = Arc::new(client?);
        let request = || {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_request_to_session("test", json!({}), "child")
                    .await
            })
        };
        let first = request();
        let frame = peer.next().await.expect("frame")?.into_text()?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&frame)?["sessionId"],
            "child"
        );
        first.abort();
        assert!(first.await.expect_err("cancel").is_cancelled());
        assert!(client.pending.lock().as_ref().expect("open").is_empty());
        let second = request();
        let third = request();
        for _ in 0..2 {
            peer.next().await.expect("frame")?;
        }
        peer.send(WsMessage::Text(
            json!({"id":1,"result":true}).to_string().into(),
        ))
        .await?;
        peer.close(None).await?;
        for task in [second, third] {
            assert!(
                tokio::time::timeout(Duration::from_secs(2), task)
                    .await??
                    .is_err()
            );
        }
        assert!(client.pending.lock().is_none());
        assert!(client.send_request("closed", json!({})).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn send_request_roundtrip_with_mock_cdp_server() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept socket");
            let mut ws = accept_async(stream).await.expect("accept websocket");
            let req = ws.next().await.expect("message").expect("websocket frame");
            let text = req.into_text().expect("text frame");
            let value: serde_json::Value =
                serde_json::from_str(&text).expect("decode json request");
            let id = value["id"].as_u64().expect("request id");
            ws.send(WsMessage::Text(
                json!({
                    "id": id,
                    "result": {"ok": true}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send response");
        });

        let client = CdpClient::connect(&format!("ws://{addr}"))
            .await
            .expect("connect client");
        let response = client
            .send_request("Runtime.enable", json!({}))
            .await
            .expect("request response");
        assert_eq!(response["ok"], json!(true));

        server.await.expect("server joined");
    }

    #[tokio::test]
    async fn blocked_callback_does_not_delay_responses_or_reorder_events() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock CDP server");
        let addr = listener.local_addr().expect("read listener address");
        let (started, mut wait) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept client");
            let mut ws = accept_async(socket).await.expect("upgrade WebSocket");
            let frame = ws
                .next()
                .await
                .expect("request frame")
                .expect("receive request")
                .into_text()
                .expect("text frame");
            let request: serde_json::Value = serde_json::from_str(&frame).expect("parse request");
            for number in [1, 2] {
                ws.send(WsMessage::Text(
                    json!({"method":"slow", "params":number}).to_string().into(),
                ))
                .await
                .expect("send event");
            }
            wait.recv().await.expect("callback started");
            ws.send(WsMessage::Text(
                json!({"id":request["id"],"result":true}).to_string().into(),
            ))
            .await
            .expect("send response");
        });
        let client = CdpClient::connect(&format!("ws://{addr}"))
            .await
            .expect("connect client");
        let (release, gate) = std::sync::mpsc::channel();
        let gate = StdMutex::new(gate);
        let (done, mut received) = tokio::sync::mpsc::unbounded_channel();
        client
            .on_event("slow", move |number| {
                if number == 1 {
                    started.send(()).expect("signal callback start");
                    gate.lock()
                        .expect("callback gate poisoned")
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release callback in time");
                }
                done.send(number).expect("deliver event");
            })
            .await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.send_request("test", json!({})),
        )
        .await;
        release.send(()).expect("open gate");
        assert_eq!(
            result
                .expect("timely response")
                .expect("successful request"),
            json!(true)
        );
        for expected in [1, 2] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), received.recv())
                    .await
                    .expect("receive event in time"),
                Some(json!(expected))
            );
        }
        server.await.expect("mock server joined");
        assert!(
            client
                .pending
                .lock()
                .as_ref()
                .is_none_or(|pending| pending.is_empty())
        );
    }

    #[tokio::test]
    async fn event_handler_receives_mock_cdp_event() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept socket");
            let mut ws = accept_async(stream).await.expect("accept websocket");
            let req = ws.next().await.expect("message").expect("websocket frame");
            let text = req.into_text().expect("text frame");
            let value: serde_json::Value =
                serde_json::from_str(&text).expect("decode json request");
            let id = value["id"].as_u64().expect("request id");

            ws.send(WsMessage::Text(
                json!({
                    "id": id,
                    "result": {}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send ack");

            ws.send(WsMessage::Text(
                json!({
                    "method": "Network.responseReceived",
                    "params": {
                        "requestId": "abc",
                        "response": {
                            "url": "https://example.com",
                            "status": 200
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send event");
        });

        let client = CdpClient::connect(&format!("ws://{addr}"))
            .await
            .expect("connect client");

        let (tx, rx) = oneshot::channel();
        let tx_ref = Arc::new(StdMutex::new(Some(tx)));
        let tx_clone = Arc::clone(&tx_ref);
        client
            .on_event("Network.responseReceived", move |params| {
                if let Ok(mut lock) = tx_clone.lock()
                    && let Some(sender) = lock.take()
                {
                    let _ = sender.send(params);
                }
            })
            .await;

        let _ = client
            .send_request("Network.enable", json!({}))
            .await
            .expect("enable network");

        let event = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("event wait timeout")
            .expect("oneshot event");
        assert_eq!(event["response"]["status"], json!(200));

        server.await.expect("server joined");
    }
}
