use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue};
use savfox_http_client::TransportError;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, error, info, trace};
use url::Url;

use crate::auth::AuthProvider;
use crate::common::{ResponseEvent, ResponseStream, ResponsesWsRequest};
use crate::error::ApiError;
use crate::provider::Provider;
use crate::sse::responses::{ResponsesStreamEvent, process_responses_event};
use crate::telemetry::WebsocketTelemetry;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
const X_SAVFOX_TURN_STATE_HEADER: &str = "x-savfox-turn-state";
const X_REASONING_INCLUDED_HEADER: &str = "x-reasoning-included";

pub struct ResponsesWebsocketConnection {
    stream: Arc<Mutex<Option<WsStream>>>,
    // TODO (pakrym): is this the right place for timeout?
    idle_timeout: Duration,
    server_reasoning_included: bool,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
}

impl ResponsesWebsocketConnection {
    fn new(
        stream: WsStream,
        idle_timeout: Duration,
        server_reasoning_included: bool,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Self {
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
            idle_timeout,
            server_reasoning_included,
            telemetry,
        }
    }

    pub async fn is_closed(&self) -> bool {
        self.stream.lock().await.is_none()
    }

    pub async fn stream_request(
        &self,
        request: ResponsesWsRequest,
    ) -> Result<ResponseStream, ApiError> {
        let (tx_event, rx_event) =
            mpsc::channel::<std::result::Result<ResponseEvent, ApiError>>(1600);
        let stream = Arc::clone(&self.stream);
        let idle_timeout = self.idle_timeout;
        let server_reasoning_included = self.server_reasoning_included;
        let telemetry = self.telemetry.clone();
        let request_body = serde_json::to_value(&request).map_err(|err| {
            ApiError::Stream(format!("failed to encode websocket request: {err}"))
        })?;

        tokio::spawn(async move {
            if server_reasoning_included {
                let _ = tx_event
                    .send(Ok(ResponseEvent::ServerReasoningIncluded(true)))
                    .await;
            }
            let mut guard = stream.lock().await;
            let Some(ws_stream) = guard.as_mut() else {
                let _ = tx_event
                    .send(Err(ApiError::Stream(
                        "websocket connection is closed".to_owned(),
                    )))
                    .await;
                return;
            };

            if let Err(err) = run_websocket_response_stream(
                ws_stream,
                tx_event.clone(),
                request_body,
                idle_timeout,
                telemetry,
            )
            .await
            {
                // A peer that stopped reading may never accept a close frame.
                *guard = None;
                let _ = tx_event.send(Err(err)).await;
            }
        });

        Ok(ResponseStream { rx_event })
    }
}

pub struct ResponsesWebsocketClient<A: AuthProvider> {
    provider: Provider,
    auth: A,
}

impl<A: AuthProvider> ResponsesWebsocketClient<A> {
    pub fn new(provider: Provider, auth: A) -> Self {
        Self { provider, auth }
    }

    pub async fn connect(
        &self,
        extra_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        let ws_url = self
            .provider
            .websocket_url_for_path("responses")
            .map_err(|err| ApiError::Stream(format!("failed to build websocket URL: {err}")))?;

        let mut headers = self.provider.headers.clone();
        headers.extend(extra_headers);
        apply_auth_headers(&mut headers, &self.auth);
        let header_keys = headers
            .keys()
            .map(http::header::HeaderName::as_str)
            .collect::<Vec<_>>();
        debug!(
            provider = %self.provider.id,
            url = %ws_url,
            has_bearer_auth = headers.contains_key(http::header::AUTHORIZATION),
            has_account_id = headers.contains_key("ChatGPT-Account-ID"),
            headers = ?header_keys,
            "connecting responses websocket"
        );

        let (stream, server_reasoning_included) =
            connect_websocket(ws_url, headers, turn_state).await?;
        Ok(ResponsesWebsocketConnection::new(
            stream,
            self.provider.stream_idle_timeout,
            server_reasoning_included,
            telemetry,
        ))
    }
}

// TODO (pakrym): share with /auth
fn apply_auth_headers(headers: &mut HeaderMap, auth: &impl AuthProvider) {
    if let Some(token) = auth.bearer_token()
        && let Ok(header) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        let _ = headers.insert(http::header::AUTHORIZATION, header);
    }
    if let Some(account_id) = auth.account_id()
        && let Ok(header) = HeaderValue::from_str(&account_id)
    {
        let _ = headers.insert("ChatGPT-Account-ID", header);
    }
}

async fn connect_websocket(
    url: Url,
    headers: HeaderMap,
    turn_state: Option<Arc<OnceLock<String>>>,
) -> Result<(WsStream, bool), ApiError> {
    info!("connecting to websocket: {url}");

    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|err| ApiError::Stream(format!("failed to build websocket request: {err}")))?;
    request.headers_mut().extend(headers);

    let response = tokio_tungstenite::connect_async(request).await;

    let (stream, response) = match response {
        Ok((stream, response)) => {
            // Log only header names, never values — server handshake responses
            // can carry sensitive headers (e.g. set-cookie).
            let header_names: Vec<&str> = response.headers().keys().map(|k| k.as_str()).collect();
            info!("successfully connected to websocket: {url}, headers: {header_names:?}");
            (stream, response)
        }
        Err(err) => {
            error!("failed to connect to websocket: {err}, url: {url}");
            return Err(map_ws_error(err, &url));
        }
    };

    let reasoning_included = response.headers().contains_key(X_REASONING_INCLUDED_HEADER);
    if let Some(turn_state) = turn_state
        && let Some(header_value) = response
            .headers()
            .get(X_SAVFOX_TURN_STATE_HEADER)
            .and_then(|value| value.to_str().ok())
    {
        let _ = turn_state.set(header_value.to_owned());
    }
    Ok((stream, reasoning_included))
}

fn map_ws_error(err: WsError, url: &Url) -> ApiError {
    match err {
        WsError::Http(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            let body = response
                .body()
                .as_ref()
                .and_then(|bytes| String::from_utf8(bytes.clone()).ok());
            ApiError::Transport(TransportError::Http {
                status,
                url: Some(url.to_string()),
                headers: Some(headers),
                body,
            })
        }
        WsError::ConnectionClosed | WsError::AlreadyClosed => {
            ApiError::Stream("websocket closed".to_owned())
        }
        WsError::Io(err) => ApiError::Transport(TransportError::Network(err.to_string())),
        other => ApiError::Transport(TransportError::Network(other.to_string())),
    }
}

async fn run_websocket_response_stream(
    ws_stream: &mut WsStream,
    tx_event: mpsc::Sender<std::result::Result<ResponseEvent, ApiError>>,
    request_body: Value,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
) -> Result<(), ApiError> {
    let request_text = match serde_json::to_string(&request_body) {
        Ok(text) => text,
        Err(err) => {
            return Err(ApiError::Stream(format!(
                "failed to encode websocket request: {err}"
            )));
        }
    };
    let request_type = request_body
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let input_items = request_body
        .get("input")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    debug!(
        request_type,
        input_items,
        request_bytes = request_text.len(),
        "sending websocket responses request"
    );

    let request_start = Instant::now();
    let result = upload_request(ws_stream, request_text, idle_timeout).await;
    if let Some(t) = telemetry.as_ref() {
        t.on_ws_request(request_start.elapsed(), result.as_ref().err());
    }
    let mut early = result?;

    loop {
        let poll_start = Instant::now();
        let response = if let Some(message) = early.pop_front() {
            Ok(Some(Ok(message)))
        } else {
            tokio::time::timeout(idle_timeout, ws_stream.next())
                .await
                .map_err(|_| ApiError::Stream("idle timeout waiting for websocket".into()))
        };
        if let Some(t) = telemetry.as_ref() {
            t.on_ws_event(&response, poll_start.elapsed());
        }
        let message = match response {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => {
                return Err(ApiError::Stream(err.to_string()));
            }
            Ok(None) => {
                return Err(ApiError::Stream(
                    "stream closed before response.completed".into(),
                ));
            }
            Err(err) => {
                return Err(err);
            }
        };

        match message {
            Message::Text(text) => {
                trace!("websocket event: {text}");
                let event = match serde_json::from_str::<ResponsesStreamEvent>(&text) {
                    Ok(event) => event,
                    Err(err) => {
                        debug!("failed to parse websocket event: {err}, data: {text}");
                        continue;
                    }
                };
                match process_responses_event(event) {
                    Ok(Some(event)) => {
                        let is_completed = matches!(event, ResponseEvent::Completed { .. });
                        let _ = tx_event.send(Ok(event)).await;
                        if is_completed {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return Err(error.into_api_error());
                    }
                }
            }
            Message::Binary(_) => {
                return Err(ApiError::Stream("unexpected binary websocket event".into()));
            }
            Message::Ping(_) => {
                // Tungstenite queues a pong when reading the ping.
                tokio::time::timeout(idle_timeout, ws_stream.flush())
                    .await
                    .map_err(|_| ApiError::Stream("timed out sending websocket pong".into()))?
                    .map_err(|err| ApiError::Stream(err.to_string()))?;
            }
            Message::Close(frame) => return Err(closed_by_peer(frame)),
            _ => {}
        }
    }

    Ok(())
}

fn closed_by_peer(frame: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> ApiError {
    let detail = frame.map(|frame| format!(" ({frame})")).unwrap_or_default();
    ApiError::Stream(format!(
        "websocket closed by server before response.completed{detail}"
    ))
}

async fn upload_request<S>(
    ws: &mut WebSocketStream<S>,
    text: String,
    timeout: Duration,
) -> Result<VecDeque<Message>, ApiError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    const MAX_EARLY_EVENTS: usize = 32;
    const MAX_EARLY_BYTES: usize = 1024 * 1024;
    let (mut writer, mut reader) = ws.split();
    let send = writer.send(Message::Text(text.into()));
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(send, deadline);

    let mut early = VecDeque::new();
    let mut bytes = 0;
    loop {
        tokio::select! {
            biased;
            _ = &mut deadline => return Err(ApiError::Stream("timed out uploading websocket request".into())),
            incoming = reader.next() => match incoming {
                Some(Ok(Message::Close(frame))) => return Err(closed_by_peer(frame)),
                None => return Err(closed_by_peer(None)),
                Some(Err(err)) => return Err(ApiError::Stream(err.to_string())),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    // The reader queues the automatic pong. Poll the upload on the next iteration.
                }
                Some(Ok(msg)) => {
                    if let Message::Text(text) = &msg
                        && let Ok(event) = serde_json::from_str::<ResponsesStreamEvent>(text)
                        && matches!(event.kind.as_str(), "error" | "response.failed")
                        && let Err(err) = process_responses_event(event)
                    {
                        return Err(err.into_api_error());
                    }
                    if early.len() == MAX_EARLY_EVENTS || msg.len() > MAX_EARLY_BYTES - bytes {
                        return Err(ApiError::Stream("too many websocket events during upload".into()));
                    }
                    bytes += msg.len();
                    early.push_back(msg);
                }
            },
            result = &mut send => {
                result.map_err(|err| ApiError::Stream(format!("failed to send websocket request: {err}")))?;
                return Ok(early);
            }
        }
    }
}

#[cfg(test)]
mod upload_tests {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};

    use super::*;

    async fn pair() -> (
        WebSocketStream<tokio::io::DuplexStream>,
        WebSocketStream<tokio::io::DuplexStream>,
    ) {
        let (client, server) = tokio::io::duplex(256);
        tokio::join!(
            WebSocketStream::from_raw_socket(client, Role::Client, None),
            WebSocketStream::from_raw_socket(server, Role::Server, None)
        )
    }

    #[tokio::test]
    async fn rejection_and_timeout_are_visible_while_upload_is_blocked() {
        let (mut client, mut server) = pair().await;
        let (error, _) = tokio::join!(
            upload_request(&mut client, "x".repeat(65536), Duration::from_secs(3)),
            async {
                server
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "server declined".into(),
                    })))
                    .await
                    .unwrap();
            }
        );
        assert!(error.unwrap_err().to_string().contains("server declined"));
        let (mut client, _server) = pair().await;
        assert!(
            upload_request(&mut client, "x".repeat(65536), Duration::from_millis(30))
                .await
                .unwrap_err()
                .to_string()
                .contains("timed out uploading")
        );
    }

    #[tokio::test]
    async fn early_data_is_bounded_and_ping_is_answered() {
        let (mut client, mut server) = pair().await;
        let (result, ()) = tokio::join!(
            upload_request(&mut client, "x".repeat(65536), Duration::from_secs(3)),
            async {
                for _ in 0..33 {
                    server.send(Message::Text("{}".into())).await.unwrap();
                }
            }
        );
        assert!(result.unwrap_err().to_string().contains("too many"));
        let (mut client, mut server) = pair().await;
        let exchange = async {
            tokio::join!(
                async {
                    let early =
                        upload_request(&mut client, "x".repeat(65536), Duration::from_secs(3))
                            .await
                            .unwrap();
                    assert_eq!(early, [Message::Text("early".into())]);
                    client.flush().await.unwrap();
                },
                async {
                    server.send(Message::Ping(vec![7].into())).await.unwrap();
                    server.send(Message::Text("early".into())).await.unwrap();
                    while let Some(Ok(frame)) = server.next().await {
                        if frame == Message::Pong(vec![7].into()) {
                            return;
                        }
                    }
                    panic!("missing pong");
                }
            )
        };
        tokio::time::timeout(Duration::from_secs(4), exchange)
            .await
            .unwrap();
    }
}
