#![allow(missing_debug_implementations)]
#![allow(clippy::result_large_err)]

pub mod custom_ca;
mod default_client;
mod error;
mod request;
mod retry;
mod sse;
mod telemetry;
mod transport;

pub use crate::default_client::{HttpClient, RequestBuilder};
pub use crate::error::{StreamError, TransportError};
pub use crate::request::{Request, RequestCompression, Response};
pub use crate::retry::{
    MAX_RETRY_WAIT, RetryOn, RetryPolicy, backoff, retry_after, run_with_retry,
};
pub use crate::sse::sse_stream;
pub use crate::telemetry::RequestTelemetry;
pub use crate::transport::{ByteStream, HttpTransport, ReqwestTransport, StreamResponse};
