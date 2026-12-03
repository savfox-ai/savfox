# savfox-http-client

Generic transport layer that wraps HTTP requests, retries, and streaming primitives without any Savfox/OpenAI awareness.

- Defines `HttpTransport` and a default `ReqwestTransport` plus thin `Request`/`Response` types.
- Provides retry utilities (`RetryPolicy`, `RetryOn`, `run_with_retry`, `backoff`) that callers plug into for unary and streaming calls.
- Supplies the `sse_stream` helper to turn byte streams into raw SSE `data:` frames with idle timeouts and surfaced stream errors.
- Consumed by higher-level crates like `savfox-api-client`; it stays neutral on endpoints, headers, or API-specific error shapes.

For retryable HTTP 429 responses, the client waits for both its local backoff and the server’s `Retry-After` delay (seconds or an HTTP date). A requested wait longer than 60 seconds returns the original response error to the caller. Missing or invalid advice uses the normal backoff. The attempt limit still applies.
