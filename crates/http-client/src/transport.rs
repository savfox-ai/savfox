use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use http::{HeaderMap, Method, StatusCode};
use tokio::time::{Instant, timeout_at};
use tracing::trace;

use crate::default_client::{HttpClient, RequestBuilder};
use crate::error::TransportError;
use crate::request::{Request, RequestCompression, Response};

pub type ByteStream = BoxStream<'static, Result<Bytes, TransportError>>;

pub struct StreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub bytes: ByteStream,
}

// async-trait adds must_use to futures already covered by that lint.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn execute(&self, req: Request) -> Result<Response, TransportError>;
    async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError>;

    /// Bound a single attempt to open a stream. The returned stream has its own idle timer.
    async fn open_stream(
        &self,
        req: Request,
        timeout: Duration,
    ) -> Result<StreamResponse, TransportError> {
        tokio::time::timeout(timeout, self.stream(req))
            .await
            .map_err(|_| TransportError::Timeout)?
    }
}

#[derive(Clone, Debug)]
pub struct ReqwestTransport {
    client: HttpClient,
}

impl ReqwestTransport {
    #[must_use]
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client: HttpClient::new(client),
        }
    }

    fn build(&self, req: Request) -> Result<RequestBuilder, TransportError> {
        trace!(request = ?req, "sending HTTP request");
        let Request {
            method,
            url,
            mut headers,
            body,
            compression,
            timeout,
            ..
        } = req;

        let mut builder = self.client.request(
            Method::from_bytes(method.as_str().as_bytes()).unwrap_or(Method::GET),
            &url,
        );

        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }

        if let Some(body) = body {
            if compression != RequestCompression::None {
                if headers.contains_key(http::header::CONTENT_ENCODING) {
                    return Err(TransportError::Build(
                        "request compression was requested but content-encoding is already set"
                            .to_owned(),
                    ));
                }

                let json = serde_json::to_vec(&body)
                    .map_err(|err| TransportError::Build(err.to_string()))?;
                let pre_compression_bytes = json.len();
                let compression_start = std::time::Instant::now();
                let (compressed, content_encoding) = match compression {
                    RequestCompression::None => unreachable!("guarded by compression != None"),
                    RequestCompression::Zstd => (
                        zstd::stream::encode_all(std::io::Cursor::new(json), 3)
                            .map_err(|err| TransportError::Build(err.to_string()))?,
                        http::HeaderValue::from_static("zstd"),
                    ),
                };
                let post_compression_bytes = compressed.len();
                let compression_duration = compression_start.elapsed();

                // Ensure the server knows to unpack the request body.
                headers.insert(http::header::CONTENT_ENCODING, content_encoding);
                if !headers.contains_key(http::header::CONTENT_TYPE) {
                    headers.insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("application/json"),
                    );
                }

                tracing::info!(
                    pre_compression_bytes,
                    post_compression_bytes,
                    compression_duration_ms = compression_duration.as_millis(),
                    "Compressed request body with zstd"
                );

                builder = builder.headers(headers).body(compressed);
            } else {
                builder = builder.headers(headers).json(&body);
            }
        } else {
            builder = builder.headers(headers);
        }
        Ok(builder)
    }

    fn map_error(err: reqwest::Error) -> TransportError {
        if err.is_timeout() {
            TransportError::Timeout
        } else {
            TransportError::Network(err.to_string())
        }
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn execute(&self, req: Request) -> Result<Response, TransportError> {
        let url = req.url.clone();
        let builder = self.build(req)?;
        let resp = builder.send().await.map_err(Self::map_error)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.map_err(Self::map_error)?;
        if !status.is_success() {
            let body = String::from_utf8(bytes.to_vec()).ok();
            return Err(TransportError::Http {
                status,
                url: Some(url),
                headers: Some(headers),
                body,
            });
        }
        Ok(Response {
            status,
            headers,
            body: bytes,
        })
    }

    async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError> {
        self.start_stream(req, None).await
    }

    async fn open_stream(
        &self,
        req: Request,
        timeout: Duration,
    ) -> Result<StreamResponse, TransportError> {
        self.start_stream(req, Instant::now().checked_add(timeout))
            .await
    }
}

impl ReqwestTransport {
    async fn start_stream(
        &self,
        req: Request,
        deadline: Option<Instant>,
    ) -> Result<StreamResponse, TransportError> {
        let url = req.url.clone();
        let builder = self.build(req)?;
        let response = match deadline {
            Some(at) => timeout_at(at, builder.send())
                .await
                .map_err(|_| TransportError::Timeout)?,
            None => builder.send().await,
        };
        let resp = response.map_err(Self::map_error)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !status.is_success() {
            // A stalled error body must not erase the status or retry advice.
            let body = match deadline {
                Some(at) => timeout_at(at, resp.text()).await.ok().and_then(Result::ok),
                None => resp.text().await.ok(),
            };
            return Err(TransportError::Http {
                status,
                url: Some(url),
                headers: Some(headers),
                body,
            });
        }
        let stream = resp
            .bytes_stream()
            .map(|result| result.map_err(Self::map_error));
        Ok(StreamResponse {
            status,
            headers,
            bytes: Box::pin(stream),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek};

    use super::*;

    async fn open_with_partial_response(
        headers: &'static [u8],
    ) -> (
        Result<StreamResponse, TransportError>,
        tokio::net::TcpStream,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let req = Request::new(
            Method::GET,
            format!(
                "http://{}/",
                listener.local_addr().expect("listener address")
            ),
        );
        let transport = ReqwestTransport::new(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("build local client"),
        );
        let server = async {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut buf = [0; 1024];
            assert!(socket.read(&mut buf).await.expect("read request") > 0);
            socket.write_all(headers).await.expect("send headers");
            socket
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                transport.open_stream(req, Duration::from_millis(500)),
                server
            )
        })
        .await
        .expect("stream setup did not finish")
    }

    #[tokio::test]
    async fn opening_timeout_bounds_headers_and_keeps_http_error_metadata() {
        let (result, _) = open_with_partial_response(b"").await;
        assert!(matches!(result, Err(TransportError::Timeout)));
        let (result, _) = open_with_partial_response(
            b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 100\r\nRetry-After: 7\r\n\r\nx",
        )
        .await;
        let Err(TransportError::Http {
            status,
            headers: Some(headers),
            body,
            ..
        }) = result
        else {
            panic!("expected the original HTTP error");
        };
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers["retry-after"], "7");
        assert!(body.is_none());
    }

    #[tokio::test]
    async fn successful_headers_release_the_opening_timeout() {
        use tokio::io::AsyncWriteExt;

        let (result, mut socket) =
            open_with_partial_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n").await;
        let mut stream = result.expect("open stream").bytes;
        tokio::time::sleep(Duration::from_millis(600)).await;
        socket
            .write_all(b"ok")
            .await
            .expect("send delayed response");
        assert_eq!(
            stream
                .next()
                .await
                .expect("response chunk")
                .expect("read chunk"),
            "ok"
        );
    }

    #[test]
    fn sensitive_payload_is_delivered_but_absent_from_trace_and_debug()
    -> Result<(), Box<dyn std::error::Error>> {
        // Callsite interest is shared process-wide. Isolate this subscriber from
        // concurrent requests that first register the same callsite.
        const CHILD: &str = "SAVFOX_HTTP_REDACTION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .env(CHILD, "1")
                .arg("sensitive_payload_is_delivered_but_absent_from_trace_and_debug")
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let mut output = tempfile::tempfile()?;
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::sync::Mutex::new(output.try_clone()?))
            .without_time()
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let transport = ReqwestTransport::new(reqwest::Client::new());
        let content = serde_json::json!({"input": "synthetic-private-marker"});
        for compression in [RequestCompression::None, RequestCompression::Zstd] {
            let mut request = Request::new(Method::POST, "https://example.test".into())
                .with_json(&content)
                .with_compression(compression);
            request.redact_body = true;
            assert!(!format!("{request:?}").contains("synthetic-private-marker"));
            let native = transport.build(request)?.build_native()?;
            let bytes = native
                .body()
                .expect("redacted requests still carry a body")
                .as_bytes()
                .expect("JSON and compressed JSON requests use buffered bodies");
            let json = match compression {
                RequestCompression::None => bytes.to_vec(),
                RequestCompression::Zstd => zstd::stream::decode_all(bytes)?,
            };
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&json)?, content);
        }
        output.rewind()?;
        let mut trace = String::new();
        output.read_to_string(&mut trace)?;
        assert!(trace.contains("[redacted]"));
        assert!(!trace.contains("synthetic-private-marker"));
        Ok(())
    }
}
