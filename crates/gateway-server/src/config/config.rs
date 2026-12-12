use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Default gateway listen port.
pub const DEFAULT_PORT: u16 = 18881;

/// Gateway-specific configuration that can be set via config.toml `[gateway]` or CLI flags.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// Host address to bind to.
    #[serde(default = "default_host")]
    pub host: IpAddr,

    /// Port to listen on.
    #[serde(default = "default_port")]
    #[schemars(range(min = 1, max = 65535))]
    pub port: u16,

    /// Static bearer token for authentication. If `None`, a previously generated token is
    /// reused, or a new one is generated and persisted when none exists.
    #[serde(default)]
    pub token: Option<String>,

    /// TLS certificate path (PEM). If set alongside `tls_key`, enables HTTPS.
    #[serde(default)]
    pub tls_cert: Option<String>,

    /// TLS private key path (PEM).
    #[serde(default)]
    pub tls_key: Option<String>,

    /// Explicit command-line values take precedence over persisted settings.
    #[serde(skip)]
    pub cli_overrides: std::collections::HashSet<&'static str>,

    /// Response footer rendering configuration.
    #[serde(default)]
    pub response_footer: ResponseFooterConfig,

    /// Rate-limit configuration applied at the bearer-auth hoop and the
    /// WebSocket upgrade handler. Operators can override the defaults
    /// (100 req/min/IP, 10 concurrent WS connections per IP) per
    /// deployment via the gateway config file.
    #[serde(default)]
    pub rate_limit: RateLimitTomlConfig,

    /// Trust the `X-Forwarded-For` header when a request arrives via a
    /// reverse proxy. **Defaults to `false`** — turning this on while
    /// the gateway is directly reachable from the public internet
    /// allows clients to spoof their source IP and bypass the per-IP
    /// rate limit.
    #[serde(default)]
    pub trust_x_forwarded_for: bool,
}

/// Operator-tunable rate-limit knobs. Mirrors
/// [`crate::security::rate_limit::RateLimitConfig`] but uses serde-friendly
/// scalar fields instead of `Duration`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RateLimitTomlConfig {
    /// Maximum requests per `window_secs` per remote IP for the
    /// bearer-auth hoop. Default 100.
    #[serde(default = "default_rate_limit_max_requests")]
    pub max_requests: u32,
    /// Window duration in seconds. Default 60.
    #[serde(default = "default_rate_limit_window_secs")]
    pub window_secs: u64,
    /// Maximum concurrent WebSocket connections per remote IP.
    /// Default 10.
    #[serde(default = "default_rate_limit_max_connections_per_ip")]
    pub max_connections_per_ip: u32,
}

impl Default for RateLimitTomlConfig {
    fn default() -> Self {
        Self {
            max_requests: default_rate_limit_max_requests(),
            window_secs: default_rate_limit_window_secs(),
            max_connections_per_ip: default_rate_limit_max_connections_per_ip(),
        }
    }
}

fn default_rate_limit_max_requests() -> u32 {
    100
}

fn default_rate_limit_window_secs() -> u64 {
    60
}

fn default_rate_limit_max_connections_per_ip() -> u32 {
    10
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            token: None,
            tls_cert: None,
            tls_key: None,
            cli_overrides: Default::default(),
            response_footer: ResponseFooterConfig::default(),
            rate_limit: RateLimitTomlConfig::default(),
            trust_x_forwarded_for: false,
        }
    }
}

impl GatewayConfig {
    /// Apply settings without CLI equivalents from the effective configuration.
    pub(crate) fn with_runtime_settings(
        mut self,
        effective: &toml::Value,
    ) -> std::io::Result<Self> {
        if let Some(value) = effective.get("gateway") {
            let mut document = serde_json::json!({"gateway":value});
            super::catalog::clean(&mut document);
            let configured: Self = serde_json::from_value(document["gateway"].clone())
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if !self.cli_overrides.contains("host") && self.host == default_host() {
                self.host = configured.host;
            }
            if !self.cli_overrides.contains("port") && self.port == default_port() {
                self.port = configured.port;
            }
            self.token = self.token.or(configured.token);
            self.tls_cert = self.tls_cert.or(configured.tls_cert);
            self.tls_key = self.tls_key.or(configured.tls_key);
            self.response_footer = configured.response_footer;
            self.rate_limit = configured.rate_limit;
            self.trust_x_forwarded_for = configured.trust_x_forwarded_for;
        }
        Ok(self)
    }
}

fn default_host() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResponseFooterConfig {
    /// Global switch for appending response footers.
    #[serde(default = "default_response_footer_enabled")]
    pub enabled: bool,
    /// Template used when no channel-specific template is defined.
    /// Placeholders: `{model}`, `{provider}`, `{profile}`, `{tokens}`, `{cost}`,
    /// `{profile_segment}`, `{tokens_segment}`, `{cost_segment}`.
    #[serde(default = "default_response_footer_template")]
    pub template: String,
    /// Channel-specific template overrides, keyed by platform
    /// (e.g. `discord`, `telegram`, `slack`).
    #[serde(default)]
    pub channel_templates: HashMap<String, String>,
    /// Per-channel footer max length; values above this will be truncated with `...`.
    #[serde(default)]
    pub channel_max_length: HashMap<String, usize>,
    /// Global fallback max length for channels not in `channel_max_length`.
    #[serde(default = "default_response_footer_max_length")]
    pub max_length: usize,
}

impl Default for ResponseFooterConfig {
    fn default() -> Self {
        Self {
            enabled: default_response_footer_enabled(),
            template: default_response_footer_template(),
            channel_templates: default_response_footer_channel_templates(),
            channel_max_length: default_response_footer_channel_max_length(),
            max_length: default_response_footer_max_length(),
        }
    }
}

fn default_response_footer_enabled() -> bool {
    true
}

fn default_response_footer_template() -> String {
    "model: {model} | provider: {provider}{profile_segment}{tokens_segment}{cost_segment}"
        .to_owned()
}

fn default_response_footer_max_length() -> usize {
    240
}

fn default_response_footer_channel_templates() -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert(
        "discord".to_owned(),
        "m:{model} | p:{provider}{tokens_segment}{cost_segment}".to_owned(),
    );
    map.insert(
        "telegram".to_owned(),
        "m:{model} | p:{provider}{tokens_segment}{cost_segment}".to_owned(),
    );
    map.insert(
        "slack".to_owned(),
        "m:{model} | p:{provider}{tokens_segment}{cost_segment}".to_owned(),
    );
    map
}

fn default_response_footer_channel_max_length() -> HashMap<String, usize> {
    let mut map = HashMap::new();
    map.insert("discord".to_owned(), 180);
    map.insert("telegram".to_owned(), 220);
    map.insert("slack".to_owned(), 220);
    map
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordChannelConfig {
    pub enabled: bool,
    pub bot_token: String,
    #[serde(default)]
    pub application_id: Option<String>,
    #[serde(default)]
    pub application_public_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DingtalkChannelConfig {
    pub enabled: bool,
    /// DingTalk custom robot webhook URL.
    #[serde(default)]
    pub webhook_url: Option<String>,
    /// DingTalk custom robot access token (used when webhook_url is not provided).
    #[serde(default)]
    pub access_token: Option<String>,
    /// DingTalk custom robot signing secret.
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramChannelConfig {
    pub enabled: bool,
    pub bot_token: String,
    #[serde(default)]
    pub webhook_secret_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackChannelConfig {
    pub enabled: bool,
    pub bot_token: String,
    pub signing_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MsTeamsChannelConfig {
    pub enabled: bool,
    /// Microsoft App ID (Bot registration).
    pub app_id: String,
    /// Microsoft App Password (client secret).
    pub app_password: String,
    /// Optional tenant ID for single-tenant bots.
    #[serde(default)]
    pub tenant_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookChannelConfig {
    pub enabled: bool,
    /// URL to send outbound events to.
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Shared secret for HMAC-SHA256 signature verification of inbound requests.
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhatsAppChannelConfig {
    pub enabled: bool,
    /// WhatsApp Business Phone Number ID.
    pub phone_number_id: String,
    /// WhatsApp Business Access Token.
    pub access_token: String,
    /// Webhook verify token for initial setup.
    #[serde(default)]
    pub verify_token: Option<String>,
    /// App secret for webhook signature verification.
    #[serde(default)]
    pub app_secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalChannelConfig {
    pub enabled: bool,
    /// Signal phone number (account identifier).
    #[serde(default)]
    pub phone_number: Option<String>,
    /// signal-cli JSON-RPC URL.
    #[serde(default)]
    pub rpc_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IMessageChannelConfig {
    pub enabled: bool,
    /// BlueBubbles server URL (e.g. "http://localhost:1234").
    pub api_url: String,
    /// BlueBubbles server password for API authentication.
    pub password: String,
    /// Polling interval in seconds. Defaults to 5 if not set.
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZaloChannelConfig {
    pub enabled: bool,
    /// Zalo OA App ID.
    pub app_id: String,
    /// Zalo OA App Secret (used for webhook signature verification).
    pub app_secret: String,
    /// Zalo OA Access Token for sending messages.
    pub access_token: String,
    /// Optional webhook verify token for initial setup handshake.
    #[serde(default)]
    pub webhook_verify_token: Option<String>,
}

/// CLI arguments for `savfox gateway`.
#[derive(Debug, Parser)]
pub struct GatewayCommand {
    /// Host address to bind to (default: 127.0.0.1). Use 0.0.0.0 for all interfaces.
    #[arg(long)]
    pub host: Option<IpAddr>,

    /// Port to listen on.
    #[arg(long)]
    pub port: Option<u16>,

    /// Bearer token for authentication. Reused from disk or generated if omitted.
    #[arg(
        long,
        env = "SAVFOX_GATEWAY_TOKEN",
        hide_env_values = true,
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    pub token: Option<String>,

    /// Path to TLS certificate (PEM).
    #[arg(long)]
    pub tls_cert: Option<String>,

    /// Path to TLS private key (PEM).
    #[arg(long)]
    pub tls_key: Option<String>,

    /// Gateway subcommand. If omitted, starts the gateway server.
    #[command(subcommand)]
    pub subcommand: Option<GatewaySubcommand>,
}

/// Gateway management subcommands.
#[derive(Debug, Subcommand)]
pub enum GatewaySubcommand {
    /// Check the status of a running gateway.
    Status {
        /// Gateway URL to query.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
    },

    /// View gateway logs (connects to a running gateway).
    Logs {
        /// Gateway URL to connect to.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
        /// Number of recent log lines to show.
        #[arg(long, default_value_t = 50)]
        lines: usize,
        /// Follow logs in real-time.
        #[arg(long)]
        follow: bool,
    },

    /// List available models from the gateway.
    Models {
        /// Gateway URL to query.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
    },

    /// Manage exec approval requests.
    Approvals {
        /// Gateway URL to query.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
        /// Subcommand for approvals.
        #[command(subcommand)]
        action: Option<ApprovalsAction>,
    },

    /// Manage device pairing tokens.
    Devices {
        /// Gateway URL to query.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
        /// Subcommand for devices.
        #[command(subcommand)]
        action: Option<DevicesAction>,
    },

    /// Manage chat channel integrations.
    Channels {
        /// Gateway URL to query.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
    },

    /// Manage connected nodes.
    Nodes {
        /// Gateway URL to query.
        #[arg(long, default_value = "http://127.0.0.1:18881")]
        url: String,
    },

    /// Start the gateway as a background daemon.
    Start {
        /// Port to listen on.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Host address to bind to.
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        /// PID file location. Defaults to `{savfox_home}/gateway.pid`.
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },

    /// Stop a running gateway daemon.
    Stop {
        /// PID file to read. Defaults to `{savfox_home}/gateway.pid`.
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },

    /// Restart the gateway daemon (stop then start).
    Restart {
        /// Port to listen on.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Host address to bind to.
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        /// PID file location. Defaults to `{savfox_home}/gateway.pid`.
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },

    /// Install gateway as a system service (systemd on Linux, launchd on macOS).
    Install {
        /// Service name.
        #[arg(long, default_value = "savfox-gateway")]
        name: String,
        /// Runtime/service manager override (`auto`, `systemd`, `launchd`, `windows-task`).
        #[arg(long, default_value = "auto")]
        runtime: String,
    },

    /// Uninstall gateway system service.
    Uninstall {
        /// Service name.
        #[arg(long, default_value = "savfox-gateway")]
        name: String,
        /// Runtime/service manager override (`auto`, `systemd`, `launchd`, `windows-task`).
        #[arg(long, default_value = "auto")]
        runtime: String,
    },
}

/// Approval management actions.
#[derive(Debug, Subcommand)]
pub enum ApprovalsAction {
    /// List pending approval requests.
    List,
    /// Approve a pending request by ID.
    Approve {
        /// Approval request ID.
        id: String,
    },
    /// Deny a pending request by ID.
    Deny {
        /// Approval request ID.
        id: String,
        /// Reason for denial.
        #[arg(long)]
        reason: Option<String>,
    },
}

/// Device management actions.
#[derive(Debug, Subcommand)]
pub enum DevicesAction {
    /// List paired devices.
    List,
    /// Generate a new pairing token.
    Pair {
        /// Display name for the device.
        #[arg(long)]
        name: Option<String>,
    },
    /// Revoke a device by ID.
    Revoke {
        /// Device ID to revoke.
        id: String,
    },
}

impl GatewayCommand {
    /// Merge CLI flags into a `GatewayConfig`, with CLI taking precedence.
    #[must_use]
    pub fn into_config(self) -> GatewayConfig {
        let mut cli_overrides = std::collections::HashSet::new();
        if self.host.is_some() {
            cli_overrides.insert("host");
        }
        if self.port.is_some() {
            cli_overrides.insert("port");
        }
        GatewayConfig {
            host: self.host.unwrap_or_else(default_host),
            port: self.port.unwrap_or_else(default_port),
            token: self.token,
            tls_cert: self.tls_cert,
            tls_key: self.tls_key,
            cli_overrides,
            response_footer: ResponseFooterConfig::default(),
            rate_limit: RateLimitTomlConfig::default(),
            trust_x_forwarded_for: false,
        }
    }
}

#[cfg(test)]
mod runtime_settings_tests {
    use super::*;

    #[test]
    fn gateway_token_uses_the_compose_environment_and_rejects_empty_values() {
        use clap::CommandFactory;

        let command = GatewayCommand::command();
        let token = command
            .get_arguments()
            .find(|arg| arg.get_id() == "token")
            .unwrap();
        assert_eq!(
            token.get_env(),
            Some(std::ffi::OsStr::new("SAVFOX_GATEWAY_TOKEN"))
        );
        assert!(GatewayCommand::try_parse_from(["gateway", "--token", ""]).is_err());
        let explicit = GatewayCommand::parse_from(["gateway", "--token", "explicit"]);
        assert_eq!(explicit.into_config().token.as_deref(), Some("explicit"));
    }

    #[test]
    fn configured_runtime_settings_preserve_listener_and_credentials() {
        let effective: toml::Value = toml::from_str(
            r#"
[gateway]
host = "0.0.0.0"
port = 19000
token = "file-token"
trust_x_forwarded_for = true
[gateway.response_footer]
enabled = false
[gateway.rate_limit]
max_requests = 17
"#,
        )
        .expect("valid TOML");
        let original = GatewayConfig {
            cli_overrides: ["host"].into_iter().collect(),
            port: 19001,
            token: Some("cli-token".to_owned()),
            tls_cert: Some("cli-cert.pem".to_owned()),
            tls_key: Some("cli-key.pem".to_owned()),
            ..GatewayConfig::default()
        };
        let configured = original
            .with_runtime_settings(&effective)
            .expect("valid gateway settings");
        assert_eq!(configured.host, default_host());
        assert_eq!(configured.port, 19001);
        assert_eq!(configured.token.as_deref(), Some("cli-token"));
        assert_eq!(configured.tls_cert.as_deref(), Some("cli-cert.pem"));
        assert_eq!(configured.tls_key.as_deref(), Some("cli-key.pem"));
        assert!(!configured.response_footer.enabled);
        assert_eq!(configured.rate_limit.max_requests, 17);
        assert_eq!(configured.rate_limit.window_secs, 60);
        assert!(configured.trust_x_forwarded_for);
    }

    #[test]
    fn persisted_listener_settings_are_used_and_explicit_cli_defaults_win() {
        let effective: toml::Value =
            toml::from_str("[gateway]\nhost='0.0.0.0'\nport=19000").unwrap();
        let configured = GatewayConfig::default()
            .with_runtime_settings(&effective)
            .unwrap();
        assert_eq!(configured.host, "0.0.0.0".parse::<IpAddr>().unwrap());
        assert_eq!(configured.port, 19000);
        let cli = GatewayCommand::parse_from(["gateway", "--host", "127.0.0.1", "--port", "18881"]);
        let configured = cli.into_config().with_runtime_settings(&effective).unwrap();
        assert_eq!(configured.host, default_host());
        assert_eq!(configured.port, DEFAULT_PORT);
    }

    #[test]
    fn absent_gateway_settings_keep_existing_configuration() {
        let effective: toml::Value =
            toml::from_str("model_provider = 'fixture'").expect("valid TOML");
        let mut original = GatewayConfig::default();
        original.response_footer.enabled = false;
        let configured = original
            .with_runtime_settings(&effective)
            .expect("absent gateway");
        assert!(!configured.response_footer.enabled);
    }

    #[test]
    fn omitted_footer_uses_product_default() {
        let effective: toml::Value =
            toml::from_str("[gateway]\ntrust_x_forwarded_for = false").expect("valid TOML");
        let configured = GatewayConfig::default()
            .with_runtime_settings(&effective)
            .expect("valid gateway");
        assert!(configured.response_footer.enabled);
    }

    #[test]
    fn malformed_gateway_settings_do_not_fall_back_to_defaults() {
        for source in [
            "gateway = false",
            "[gateway.response_footer]\nenabled = 'false'",
        ] {
            let effective: toml::Value = toml::from_str(source).expect("valid TOML syntax");
            let error = GatewayConfig::default()
                .with_runtime_settings(&effective)
                .expect_err("invalid gateway must stop startup");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        }
    }
}
