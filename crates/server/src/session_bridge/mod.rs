//! Connect authenticated platform messages to agent sessions.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use savfox_core::config::Config;
use savfox_core::config_loader::CloudRequirementsLoader;
use savfox_core::{AuthManager, SessionManager};
use savfox_protocol::SessionId;
use tokio::sync::{Mutex, RwLock, broadcast};
use toml::Value as TomlValue;

use crate::security::approval_coordinator::ApprovalCoordinator;
use crate::session::{GatewaySessionManager, SessionStore};

mod credential_manager;
mod invocation;

/// Shared agent execution, provider credentials and channel-delivery state used
/// by the gateway's authenticated handlers.
///
/// ## Lock ordering convention
///
/// When acquiring multiple locks, always follow this order to prevent deadlock:
///
/// 1. `runtime_channel_secrets` (RwLock)
/// 2. `logical_session_threads` (Mutex)
/// 3. `approval_coordinator` (Mutex)
/// 4. `GatewaySessionManager::sessions` (RwLock) — accessed via `websocket_manager`
/// 5. `SessionStore::cache` (RwLock) — accessed via `session_store`
///
/// Never acquire a higher-numbered lock while holding a lower-numbered one.
pub(crate) struct GatewayChannel {
    pub(crate) metrics: Arc<crate::otel::GatewayMetrics>,
    auth_manager: Arc<AuthManager>,
    session_manager: Arc<SessionManager>,
    session_store: Arc<SessionStore>,
    config: Arc<Config>,
    cli_overrides: Vec<(String, TomlValue)>,
    cloud_requirements: CloudRequirementsLoader,
    websocket_manager: GatewaySessionManager,
    /// HTTP client for outbound platform API calls.
    http_client: reqwest::Client,
    /// Runtime channel credentials hot-reloaded from config patch/apply.
    runtime_channel_secrets: Arc<RwLock<RuntimeBridgeSecrets>>,
    /// Started channel instances keyed by saved channel config ID.
    channel_registry: crate::channel_runtime::ChannelRegistry,
    /// Per-instance startup/recovery reports keyed by immutable config ID.
    channel_recovery_registry: crate::channel_runtime::recovery::ChannelRecoveryRegistry,
    /// Restart supervisors for persistent channel instances.
    channel_recovery_supervisors: crate::channel_runtime::recovery::ChannelRecoverySupervisors,
    /// Serializes logical-session creation and retirement. Acquire before bindings.
    logical_session_lifecycle: Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>,
    /// Logical gateway session IDs mapped to active core session IDs.
    logical_session_threads: Arc<Mutex<HashMap<String, SessionId>>>,
    /// Active Channel approvals mapped to their exact Core session/turn.
    approval_coordinator: ApprovalCoordinator,
    pub(crate) claude_runtime: crate::claude_code::Runtime,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RuntimeBridgeSecrets {
    pub(crate) discord_bot_token: Option<String>,
    pub(crate) telegram_bot_token: Option<String>,
    pub(crate) slack_bot_token: Option<String>,
    pub(crate) slack_signing_secret: Option<String>,
    pub(crate) webhook_secret: Option<String>,
}

#[cfg(feature = "external-channels")]
pub(crate) struct ResolvedMatrixClient {
    pub(crate) client: matrix_bot_sdk::client::MatrixClient,
    pub(crate) access_token: String,
    pub(crate) user_id: String,
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[derive(Debug, Clone)]
pub(crate) struct AgentInvocationResult {
    pub(crate) reply: String,
    pub(crate) session_id: String,
    pub(crate) thread_id: String,
    pub(crate) rollout_path: Option<PathBuf>,
    pub(crate) last_token_usage: Option<savfox_protocol::protocol::TokenUsage>,
    pub(crate) lifecycle_generation: Option<String>,
}

pub(crate) struct ResolvedAgentSession {
    pub(crate) session_id: SessionId,
    pub(crate) cleanup_after_turn: bool,
}

/// Arguments needed to construct a `GatewayChannel`.
pub(crate) struct GatewayBridgeArgs {
    pub(crate) config: Arc<Config>,
    pub(crate) session_store: Arc<SessionStore>,
    pub(crate) cli_overrides: Vec<(String, TomlValue)>,
    pub(crate) cloud_requirements: CloudRequirementsLoader,
    pub(crate) websocket_manager: GatewaySessionManager,
    pub(crate) channel_registry: crate::channel_runtime::ChannelRegistry,
    pub(crate) channel_recovery_registry: crate::channel_runtime::recovery::ChannelRecoveryRegistry,
    pub(crate) channel_recovery_supervisors:
        crate::channel_runtime::recovery::ChannelRecoverySupervisors,
}

impl GatewayChannel {
    pub(crate) fn new(args: GatewayBridgeArgs) -> Self {
        let auth_manager = AuthManager::shared(
            args.config.savfox_home.clone(),
            false,
            args.config.cli_auth_credentials_store_mode,
        );

        let session_manager = Arc::new(SessionManager::new(
            args.config.savfox_home.clone(),
            auth_manager.clone(),
            savfox_protocol::protocol::SessionSource::VSCode, /* Gateway acts similarly to
                                                               * app-server */
        ));

        let http_client = savfox_http_client::custom_ca::build_reqwest_client_with_custom_ca(
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)),
        )
        .unwrap_or_else(|err| {
            tracing::warn!(%err, "failed to apply the configured custom CA to gateway requests");
            reqwest::Client::default()
        });
        let approval_coordinator = ApprovalCoordinator::new(args.config.savfox_home.clone());
        let claude_runtime = crate::claude_code::Runtime::new(
            args.config.savfox_home.clone(),
            args.websocket_manager.clone(),
        );

        Self {
            metrics: Arc::new(crate::otel::GatewayMetrics::new()),
            auth_manager,
            session_manager,
            session_store: args.session_store,
            config: args.config,
            cli_overrides: args.cli_overrides,
            cloud_requirements: args.cloud_requirements,
            websocket_manager: args.websocket_manager,
            http_client,
            runtime_channel_secrets: Arc::new(RwLock::new(RuntimeBridgeSecrets::default())),
            channel_registry: args.channel_registry,
            channel_recovery_registry: args.channel_recovery_registry,
            channel_recovery_supervisors: args.channel_recovery_supervisors,
            logical_session_threads: Arc::new(Mutex::new(HashMap::new())),
            logical_session_lifecycle: Mutex::new(HashMap::new()),
            approval_coordinator,
            claude_runtime,
        }
    }

    /// List available model IDs for the OpenAI-compatible API.
    pub(crate) async fn list_models(&self) -> Vec<String> {
        self.session_manager
            .list_models(
                &self.config,
                savfox_core::models_manager::manager::RefreshStrategy::OnlineIfUncached,
            )
            .await
            .into_iter()
            .map(|m| m.id)
            .collect()
    }

    /// Get a reference to the thread manager.
    #[must_use]
    pub(crate) fn session_manager(&self) -> &Arc<SessionManager> {
        &self.session_manager
    }

    /// Get a reference to the WebSocket client manager.
    #[must_use]
    pub(crate) fn websocket_manager(&self) -> &GatewaySessionManager {
        &self.websocket_manager
    }

    pub(crate) fn session_store(&self) -> &Arc<SessionStore> {
        &self.session_store
    }

    /// Get a reference to the HTTP client for platform API calls.
    #[must_use]
    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    /// Get a reference to the config.
    #[must_use]
    pub(crate) fn config(&self) -> &Arc<Config> {
        &self.config
    }

    #[must_use]
    pub(crate) fn approval_coordinator(&self) -> &ApprovalCoordinator {
        &self.approval_coordinator
    }

    /// Replace runtime channel credentials from a hot config update.
    pub(crate) async fn set_runtime_channel_secrets(&self, secrets: RuntimeBridgeSecrets) {
        let mut lock = self.runtime_channel_secrets.write().await;
        *lock = secrets;
    }

    /// Snapshot current runtime channel credentials.
    #[must_use]
    pub(crate) async fn runtime_channel_secrets(&self) -> RuntimeBridgeSecrets {
        self.runtime_channel_secrets.read().await.clone()
    }

    #[must_use]
    pub(crate) fn channel_registry(&self) -> crate::channel_runtime::ChannelRegistry {
        Arc::clone(&self.channel_registry)
    }

    #[must_use]
    pub(crate) fn channel_recovery_registry(
        &self,
    ) -> crate::channel_runtime::recovery::ChannelRecoveryRegistry {
        Arc::clone(&self.channel_recovery_registry)
    }

    #[must_use]
    pub(crate) fn channel_recovery_supervisors(
        &self,
    ) -> crate::channel_runtime::recovery::ChannelRecoverySupervisors {
        Arc::clone(&self.channel_recovery_supervisors)
    }

    /// Get a receiver for thread-created events from the SessionManager.
    pub(crate) fn thread_created_receiver(&self) -> broadcast::Receiver<SessionId> {
        self.session_manager.subscribe_session_created()
    }
}

#[cfg(all(test, feature = "external-channels"))]
mod tests {
    use super::GatewayChannel;
    use crate::security::webhook::{
        escape_telegram_html_text, is_slack_timestamp_fresh, verify_discord_signature,
        verify_slack_signature, verify_telegram_webhook_secret, verify_webhook_hmac,
    };

    #[test]
    fn slack_timestamp_freshness_validation() {
        assert!(is_slack_timestamp_fresh("1000", 300, 1200));
        assert!(!is_slack_timestamp_fresh("899", 300, 1200));
        assert!(!is_slack_timestamp_fresh("1201", 300, 1200));
        assert!(!is_slack_timestamp_fresh("not-a-number", 300, 1200));
    }

    #[test]
    fn feishu_receive_id_type_prefers_chat_and_open_id_prefixes() {
        assert_eq!(
            GatewayChannel::infer_feishu_receive_id_type("oc_123", "open_id"),
            "chat_id"
        );
        assert_eq!(
            GatewayChannel::infer_feishu_receive_id_type("ou_123", "chat_id"),
            "open_id"
        );
        assert_eq!(
            GatewayChannel::infer_feishu_receive_id_type("user-123", "user_id"),
            "user_id"
        );
    }

    #[test]
    fn slack_signature_roundtrip() {
        let secret = "top-secret";
        let timestamp = "1700000000";
        let body = br#"{"type":"event_callback","event":{"text":"/savfox hi"}}"#;

        use hmac::{Hmac, KeyInit, Mac};
        use sha2::Sha256;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac init");
        let base = format!("v0:{timestamp}:{}", String::from_utf8_lossy(body));
        mac.update(base.as_bytes());
        let signature = format!("v0={}", hex::encode(mac.finalize().into_bytes()));

        assert!(verify_slack_signature(secret, timestamp, &signature, body));
        assert!(!verify_slack_signature(
            secret,
            timestamp,
            "v0=deadbeef",
            body
        ));
    }

    #[test]
    fn webhook_hmac_roundtrip() {
        let secret = "webhook-secret";
        let body = br#"{"action":"start_thread","prompt":"hello"}"#;

        use hmac::{Hmac, KeyInit, Mac};
        use sha2::Sha256;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac init");
        mac.update(body);
        let digest = hex::encode(mac.finalize().into_bytes());

        assert!(verify_webhook_hmac(secret, &digest, body));
        assert!(verify_webhook_hmac(
            secret,
            &format!("sha256={digest}"),
            body
        ));
        assert!(!verify_webhook_hmac(secret, "sha256=bad", body));
        assert!(!verify_webhook_hmac(
            secret,
            &digest,
            br#"{"action":"different"}"#
        ));
    }

    #[test]
    fn discord_signature_roundtrip() {
        use ed25519_dalek::{Signer, SigningKey};

        let secret = [7u8; 32];
        let signing_key = SigningKey::from_bytes(&secret);
        let public_key_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let timestamp = "1700000000";
        let body = br#"{"type":2,"data":{"name":"savfox"}}"#;

        let mut msg = timestamp.as_bytes().to_vec();
        msg.extend_from_slice(body);
        let sig = signing_key.sign(&msg);
        let signature_hex = hex::encode(sig.to_bytes());

        assert!(verify_discord_signature(
            &public_key_hex,
            &signature_hex,
            timestamp,
            body
        ));
        assert!(!verify_discord_signature(
            &public_key_hex,
            "deadbeef",
            timestamp,
            body
        ));
    }

    #[test]
    fn telegram_secret_verification() {
        assert!(verify_telegram_webhook_secret("abc123", "abc123"));
        assert!(!verify_telegram_webhook_secret("abc123", "wrong"));
    }

    #[test]
    fn telegram_html_escape_handles_reserved_chars() {
        assert_eq!(
            escape_telegram_html_text("x < y && z > 0"),
            "x &lt; y &amp;&amp; z &gt; 0"
        );
    }
}
