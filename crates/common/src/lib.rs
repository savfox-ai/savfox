#![allow(unreachable_pub)]
#![allow(clippy::future_not_send, clippy::manual_let_else)]
#![cfg_attr(test, allow(clippy::unwrap_used))]

#[cfg(feature = "cli")]
mod approval_mode_cli_arg;

#[cfg(feature = "elapsed")]
pub mod elapsed;

#[cfg(feature = "cli")]
pub use approval_mode_cli_arg::ApprovalModeCliArg;

#[cfg(feature = "cli")]
mod sandbox_mode_cli_arg;

#[cfg(feature = "cli")]
pub use sandbox_mode_cli_arg::SandboxModeCliArg;

#[cfg(feature = "cli")]
pub mod format_env_display;

#[cfg(feature = "service")]
pub mod service_runtime;

#[cfg(feature = "sandbox_summary")]
mod sandbox_summary;

#[cfg(feature = "sandbox_summary")]
pub use sandbox_summary::summarize_sandbox_policy;

#[cfg(feature = "config-summary")]
mod config_summary;

#[cfg(feature = "config-summary")]
pub use config_summary::create_config_summary_entries;
#[cfg(feature = "agent-boundary")]
pub mod agent_boundary;

// Unified permission presets (sandbox + approval + tool access) for TUI and Gateway.
#[cfg(feature = "permission-presets")]
pub mod permission_presets;
// Shared OSS provider utilities used by TUI and exec
#[cfg(feature = "local-models")]
pub mod oss;

#[cfg(feature = "cli")]
pub mod num_format;
