use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, warn};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Replies = HashMap<u64, oneshot::Sender<Result<Value>>>;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

// None marks a closed transport. Registration and shutdown share one short,
// synchronous critical section so a cancelled future can unregister in Drop.
struct PendingRequests(StdMutex<Option<Replies>>);

impl PendingRequests {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Replies>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn remove(&self, id: u64) -> Option<oneshot::Sender<Result<Value>>> {
        self.lock().as_mut()?.remove(&id)
    }
}

struct Registration<'a> {
    pending: &'a PendingRequests,
    id: u64,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.pending.remove(self.id);
    }
}

struct ReaderGuard(Arc<PendingRequests>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        // Dropping the senders wakes every outstanding call, including on EOF.
        let replies = self.0.lock().take();
        drop(replies);
    }
}

pub struct CdpClient {
    ws_tx: Mutex<futures_util::stream::SplitSink<WsStream, WsMessage>>,
    next_id: AtomicU64,
    pending: Arc<PendingRequests>,
    reader: tokio::task::AbortHandle,
    event_handlers: Arc<RwLock<HashMap<String, Vec<Box<dyn Fn(Value) + Send + Sync>>>>>,
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Self> {
        let (ws_stream, _) = connect_async(url).await?;
        let (ws_tx, mut ws_rx) = ws_stream.split();

        let pending = Arc::new(PendingRequests(StdMutex::new(Some(HashMap::new()))));
        let event_handlers: Arc<RwLock<HashMap<String, Vec<Box<dyn Fn(Value) + Send + Sync>>>>> =
            Arc::new(RwLock::new(HashMap::new()));

        let guard = ReaderGuard(Arc::clone(&pending));
        let handlers_clone = event_handlers.clone();

        let reader = tokio::spawn(async move {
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
                                let handlers = handlers_clone.read().await;
                                if let Some(callbacks) = handlers.get(&method) {
                                    let params = response.params.unwrap_or(Value::Null);
                                    for callback in callbacks {
                                        callback(params.clone());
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
            reader: reader.abort_handle(),
            event_handlers,
        })
    }

    pub async fn send_request(&self, method: &str, params: Value) -> Result<Value> {
        self.request(method, params, None).await
    }

    pub async fn send_request_to_session(
        &self,
        method: &str,
        params: Value,
        session_id: &str,
    ) -> Result<Value> {
        self.request(method, params, Some(session_id)).await
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = CdpRequest {
            id: Some(id),
            method: method.to_owned(),
            params: Some(params),
            session_id: session_id.map(str::to_owned),
        };
        let message = serde_json::to_string(&request)?;
        let (tx, mut rx) = oneshot::channel();
        self.pending
            .lock()
            .as_mut()
            .ok_or_else(|| anyhow!("CDP connection closed"))?
            .insert(id, tx);
        let _registration = Registration {
            pending: &self.pending,
            id,
        };

        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let send = async {
                self.ws_tx
                    .lock()
                    .await
                    .send(WsMessage::Text(message.into()))
                    .await
            };
            let reply = tokio::select! {
                reply = &mut rx => reply,
                sent = send => {
                    sent?;
                    rx.await
                }
            };
            reply.map_err(|_| anyhow!("CDP connection closed"))?
        })
        .await
        .map_err(|_| anyhow!("CDP request {method} timed out"))?
    }

    pub async fn on_event<F>(&self, event_name: &str, handler: F)
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        let mut handlers = self.event_handlers.write().await;
        handlers
            .entry(event_name.to_owned())
            .or_insert_with(Vec::new)
            .push(Box::new(handler));
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.reader.abort();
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
    async fn close_releases_both_request_kinds_and_rejects_new_work() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = accept_async(stream).await.expect("upgrade");
            let mut sessions = Vec::new();
            for _ in 0..2 {
                let msg = ws.next().await.expect("request").expect("frame");
                let frame: serde_json::Value =
                    serde_json::from_str(msg.to_text().expect("text")).expect("json");
                sessions.push(frame["sessionId"].clone());
            }
            assert!(sessions.contains(&json!("session")));
            assert!(sessions.contains(&serde_json::Value::Null));
            ws.close(None).await.expect("close");
        });
        let client = CdpClient::connect(&format!("ws://{addr}"))
            .await
            .expect("client");
        let (one, two) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                client.send_request("Browser.getVersion", json!({})),
                client.send_request_to_session("Runtime.enable", json!({}), "session")
            )
        })
        .await
        .expect("close must wake both calls");
        server.await.expect("server");
        for response in [
            one,
            two,
            client.send_request("Browser.getVersion", json!({})).await,
        ] {
            assert!(
                response
                    .expect_err("disconnected")
                    .to_string()
                    .contains("closed")
            );
        }
        assert!(client.pending.lock().is_none());
    }

    #[tokio::test]
    async fn cancelling_while_waiting_for_the_writer_removes_the_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            accept_async(stream).await.expect("upgrade")
        });
        let client = CdpClient::connect(&format!("ws://{addr}"))
            .await
            .expect("client");
        let _socket = server.await.expect("server");
        let _writer = client.ws_tx.lock().await;
        {
            let mut request = std::pin::pin!(client.send_request("Browser.getVersion", json!({})));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(request.as_mut().poll(&mut context).is_pending());
            assert_eq!(client.pending.lock().as_ref().expect("connected").len(), 1);
        }
        assert!(
            client
                .pending
                .lock()
                .as_ref()
                .expect("connected")
                .is_empty()
        );

        tokio::time::pause();
        let error = client
            .send_request("Browser.getVersion", json!({}))
            .await
            .expect_err("writer timeout");
        assert!(error.to_string().contains("timed out"));
        assert!(
            client
                .pending
                .lock()
                .as_ref()
                .expect("connected")
                .is_empty()
        );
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
