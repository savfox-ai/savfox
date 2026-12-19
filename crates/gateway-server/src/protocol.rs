pub use savfox_channels::contract::ChannelAction;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Current protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Gateway WebSocket frame envelope types.
///
/// Authentication, keepalive and server-push controls. Business requests and
/// responses use JSON-RPC 2.0 directly, without a typed request wrapper.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum GatewayMessage {
    /// Server challenge sent immediately after WebSocket upgrade.
    /// Client must sign this with their token to complete authentication.
    ConnectChallenge {
        /// Random nonce for replay protection.
        nonce: String,
        /// Server timestamp (ms since epoch).
        ts: u64,
    },

    /// Client authentication handshake (first message after WS connect).
    Connect {
        token: String,
        #[serde(default)]
        client_info: Option<ClientInfo>,
        /// Minimum protocol version the client supports.
        #[serde(default)]
        min_protocol: Option<u32>,
        /// Maximum protocol version the client supports.
        #[serde(default)]
        max_protocol: Option<u32>,
        /// Client role: "operator" or "node".
        #[serde(default)]
        role: Option<ClientRole>,
        /// Requested scopes.
        #[serde(default)]
        scopes: Vec<String>,
    },

    /// Server acknowledgement of successful authentication.
    Connected {
        session_id: String,
        server_version: String,
        /// Negotiated protocol version.
        #[serde(default)]
        protocol: Option<u32>,
        /// Server policy (e.g., tick interval).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<ConnectionPolicy>,
    },

    /// Server-push event (wraps `ServerNotification`).
    Event {
        event: String,
        payload: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },

    /// Error envelope.
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        code: i64,
        message: String,
    },

    /// Ping for keepalive.
    Ping,

    /// Pong reply.
    Pong,
}

/// Information about the connecting client.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    /// Client name (e.g. "discord-bridge", "web-ui").
    #[serde(default)]
    pub name: Option<String>,

    /// Client version string.
    #[serde(default)]
    pub version: Option<String>,

    /// Platform identifier (e.g. "macos", "linux", "windows", "ios", "android").
    #[serde(default)]
    pub platform: Option<String>,
}

/// Client role determines available methods and events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ClientRole {
    /// CLI/UI/automation client with full operator capabilities.
    #[default]
    Operator,
    /// Capability host (camera, screen, canvas, voice)  - typically a mobile device.
    Node,
    /// Web-based chat client with limited scope.
    WebChat,
}

/// Server-side connection policy sent with the Connected message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionPolicy {
    /// Suggested tick/heartbeat interval in milliseconds.
    #[serde(default)]
    pub tick_interval_ms: Option<u64>,
}
