# savfox-local-models

The `lmstudio` and `ollama` features enable independent clients for local model services. Both are enabled by default. Callers supply an HTTP client, the resolved base URL and an optional model name. The adapters do not load Savfox configuration.

- `lmstudio::ensure_oss_ready` checks the service, downloads missing models and starts background loading. It defaults to `openai/gpt-oss-20b`.
- `ollama::ensure_oss_ready` checks the configured endpoint and pulls a missing model with a progress reporter. It defaults to `gpt-oss:20b`. Version detection treats 0.13.4 and newer and development version 0.0.0 as supporting Responses.

Run `cargo test -p savfox-local-models` for both providers, or pass `--no-default-features --features lmstudio` or `--no-default-features --features ollama` to test one.
