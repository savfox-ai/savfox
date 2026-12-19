# savfox-common

Enable only the features used by the entry point. The default build has no runtime dependencies.

| Feature | Consumers and responsibilities |
| --- | --- |
| `service` | Gateway, app server and MCP server logging and standard input |
| `cli` | Command-line flags, environment display and number formatting |
| `elapsed` | Duration formatting for TUI and exec |
| `sandbox_summary` | Display a sandbox policy |
| `config-summary` | Summarize a resolved engine configuration |
| `permission-presets` | Map gateway presets to TUI policies |
| `local-models` | Prepare local model services for TUI and exec |

Use `cargo tree -p savfox-common --features service -e normal` to check the service dependency graph in isolation. It should exclude the engine, terminal UI and model adapters.
