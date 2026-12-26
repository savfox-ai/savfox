# savfox-http-client

Generic transport layer that wraps HTTP requests, retries, and streaming primitives without any Savfox/OpenAI awareness.

- Defines `HttpTransport` and a default `ReqwestTransport` plus thin `Request`/`Response` types.
- Provides retry utilities (`RetryPolicy`, `RetryOn`, `run_with_retry`, `backoff`) that callers plug into for unary and streaming calls.
- Supplies the `sse_stream` helper to turn byte streams into raw SSE `data:` frames with idle timeouts and surfaced stream errors.
- Consumed by higher-level crates like `savfox-llm-client`; it stays neutral on endpoints, headers, or API-specific error shapes.

For retryable HTTP 429 responses, the client waits for both its local backoff and the server’s `Retry-After` delay (seconds or an HTTP date). Each call to `run_with_retry` has a cumulative 60-second sleep budget across all retryable failures. If the next wait would exceed the remaining budget, the client returns the original error immediately. Request execution time is excluded. Missing or invalid advice uses the normal backoff. The attempt limit still applies.
