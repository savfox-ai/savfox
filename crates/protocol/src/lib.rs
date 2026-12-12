//! Protocol types and definitions for the Savfox AI platform.
//!
//! This crate contains the core protocol definitions, data types, and models
//! used across the Savfox ecosystem for communication between different components.
//!
//! # Modules
//!
//! - [`protocol`] - Core protocol definitions and types
//! - [`openai_models`] - OpenAI API compatible models
//! - [`models`] - Savfox-specific model definitions
//! - [`session_id`] - Session identification types
//! - [`approvals`] - Approval workflow types
//! - [`config_types`] - Configuration type definitions
//! - [`message_history`] - Message history types
//! - [`items`] - Protocol item definitions
//! - [`mcp`] - Model Context Protocol types
//! - [`custom_prompts`] - Custom prompt types
//! - [`dynamic_tools`] - Dynamic tool definitions
//! - [`request_user_input`] - User input request types
//! - [`user_input`] - User input types
//! - [`account`] - Account-related types
//! - [`parse_command`] - Command parsing utilities
//! - [`plan_tool`] - Planning tool types

#![allow(missing_debug_implementations)]
#![allow(
    clippy::manual_let_else,
    clippy::ref_option,
    clippy::return_self_not_must_use
)]
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod account;
mod session_id;
pub use session_id::SessionId;
pub mod approvals;
pub mod config_types;
pub mod custom_prompts;
pub mod dynamic_tools;
pub mod items;
pub mod mcp;
pub mod message_history;
pub mod models;
pub mod openai_models;
pub mod parse_command;
pub mod plan_tool;
pub mod protocol;
pub mod request_user_input;
pub mod tool_names;
pub mod user_input;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
#[ts(type = "string")]
pub struct GitSha(pub String);

impl GitSha {
    #[must_use]
    pub fn new(sha: &str) -> Self {
        Self(sha.to_owned())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v1/")]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub logo_url: Option<String>,
    pub logo_url_dark: Option<String>,
    pub distribution_channel: Option<String>,
    pub install_url: Option<String>,
    #[serde(default)]
    pub is_accessible: bool,
}
