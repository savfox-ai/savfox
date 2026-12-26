//! Root of the `savfox-core` library.

// Prevent accidental direct writes to stdout/stderr in library code. All
// user-visible output must go through the appropriate abstraction (e.g.,
// the TUI or the tracing stack).
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![allow(unreachable_pub)]
#![allow(missing_debug_implementations)]
#![allow(
    clippy::future_not_send,
    clippy::manual_clamp,
    clippy::manual_let_else,
    clippy::needless_continue,
    clippy::needless_pass_by_ref_mut,
    clippy::option_option,
    clippy::ref_option,
    clippy::result_large_err,
    clippy::return_self_not_must_use,
    clippy::unused_self
)]
#![cfg_attr(test, allow(clippy::unwrap_used))]

mod analytics_client;
pub mod api_bridge;
mod apply_patch;
pub mod async_utils;
pub mod auth;
pub mod auth_profiles;
pub mod input;
pub use savfox_channel_contract as channel;
mod client;
mod client_common;
pub mod commands;
mod compact_remote;
pub mod developer_instructions;
pub mod savfox;
mod savfox_session;
pub use savfox_session::{SavfoxSession, SessionConfigSnapshot};
mod agent;
pub mod config;
pub mod config_loader;
pub mod connectors;
mod context_manager;
pub mod embedding;
pub mod env;
mod environment_context;
pub mod error;
mod event_queue;
pub mod exec;
pub mod exec_env;
mod exec_policy;
pub use exec_policy::{ExecPolicySimulation, simulate_exec_policy};
mod discovery;
pub mod external_content;
pub mod features;
mod flags;
pub mod git_info;
pub mod landlock;
pub mod mcp;
mod mcp_connection_manager;
pub mod md_memory;
pub mod prompting;
pub mod providers;
mod savfox_delegate;
mod transport_manager;
pub use mcp_connection_manager::{
    MCP_SANDBOX_STATE_CAPABILITY, MCP_SANDBOX_STATE_METHOD, SandboxState,
};
mod mcp_tool_call;
mod mentions;
mod message_history;
pub use providers::{
    fallback as model_fallback, manager as models_manager, remote as remote_models,
};
pub(crate) use providers::{identifiers as model_identifiers, info as model_provider_info};
pub mod path_utils;
mod proposed_plan_parser;
pub mod sandboxing;
mod session_prefix;
mod stream_events_utils;
mod tagged_block_parser;
mod text_encoding;
pub mod token_data;
mod truncate;
mod unified_exec;
pub mod windows_sandbox;
pub use model_identifiers::{parse_provider_prefixed_model, request_model_for_provider};
pub use model_provider_info::{
    CHAT_WIRE_API_DEPRECATION_SUMMARY, DEFAULT_LMSTUDIO_PORT, DEFAULT_OLLAMA_PORT,
    LMSTUDIO_OSS_PROVIDER_ID, ModelProviderInfo, OLLAMA_CHAT_PROVIDER_ID, OLLAMA_OSS_PROVIDER_ID,
    WireApi, built_in_model_providers, create_oss_provider_with_base_url,
    get_bearer_token_override, inject_provider_auth_overrides_from_store,
    provider_default_base_url, remove_bearer_token_override, remove_env_override,
    set_bearer_token_override, set_env_override,
};
mod event_mapping;
pub mod reviewing;
mod session_manager;
pub mod web_search;
// Re-export common auth types for workspace consumers
pub use auth::{AuthManager, SavfoxAuth};
pub use savfox_protocol::protocol::InitialHistory;
pub use session_manager::{AgentSessions, NewSession, SessionManager};
pub mod default_client;
pub mod rollout;
pub(crate) mod safety;
#[allow(unsafe_code)]
pub mod seatbelt;
pub mod skills;
pub mod spawn;
pub mod state_db;
pub mod subagent;
pub mod terminal;
mod tools;
pub mod transcript_policy;
/// Agent-to-agent communication types, delegation chain tracking,
/// and capability discovery structures.
pub mod a2a {
    pub use crate::tools::handlers::a2a_types::*;
}
mod turn_metadata;
pub mod updater;
pub use prompting::{custom_prompts, instructions, project_doc};
pub use reviewing::{review_format, review_prompts, turn_diff_tracker};
pub use rollout::list::{
    Cursor, SessionItem, SessionSortKey, SessionsPage, parse_cursor, read_head_for_summary,
    read_session_meta_line,
};
pub use rollout::session_index::find_session_names_by_ids;
pub use rollout::{
    ARCHIVED_SESSIONS_SUBDIR, INTERACTIVE_SESSION_SOURCES, RolloutRecorder, RolloutRecorderParams,
    SESSIONS_SUBDIR, SessionMeta, find_archived_session_path_by_id_str,
    find_session_path_by_id_str, find_session_path_by_name_str, rollout_date_parts,
};
pub use transport_manager::TransportManager;
mod function_tool;
mod state;
mod tasks;
mod user_notification;
mod user_shell_command;
pub mod util;

pub use apply_patch::SAVFOX_APPLY_PATCH_ARG1;
pub use client::{
    ModelClient, ModelClientSession, WEB_SEARCH_ELIGIBLE_HEADER, X_SAVFOX_TURN_METADATA_HEADER,
};
pub use client_common::{Prompt, REVIEW_PROMPT, ResponseEvent, ResponseStream};
pub use command_safety::{is_dangerous_command, is_safe_command};
pub(crate) use commands::safety as command_safety;
pub use commands::{bash, parse_command, powershell, shell, shell_snapshot};
pub use compact::content_items_to_text;
pub use event_mapping::parse_turn_item;
pub use exec_policy::{ExecPolicyError, check_execpolicy_for_warnings, load_exec_policy};
// Re-export the protocol types from the standalone `savfox-protocol` crate so existing
// `savfox_core::protocol::...` references continue to work across the workspace.
pub use safety::get_platform_sandbox;
pub use savfox_model_catalog::{canonical_provider_id, provider_model_info};
// Re-export protocol config enums to ensure call sites can use the same types
// as those in the protocol crate when constructing protocol messages.
pub use savfox_protocol::config_types as protocol_config_types;
pub use savfox_protocol::models::{
    ContentItem, LocalShellAction, LocalShellExecAction, LocalShellStatus, ResponseItem,
};
pub use savfox_protocol::protocol;
pub use tools::spec::parse_tool_input_schema;
pub mod compact;
pub mod cron;
pub mod otel_init;
