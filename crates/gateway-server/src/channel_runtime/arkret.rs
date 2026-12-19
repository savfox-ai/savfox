//! Arkret Agent channel runtime.
//!
//! Owns one async task per (channel, account) pair. Each task:
//!
//! 1. Mints a short-lived `agent_key_proof` session grant bound to DPoP.
//! 2. Pulls its own Agent delivery queue and scans authorized Commit streams.
//! 3. Extracts dispatchable `ak.message.create` events.
//! 4. Dispatches each event to the agent pipeline.
//!
//! Outbound sends go through [`send_to_arkret_account`].
//! Agent presence uses the v1 Agent sender branch: no device id is emitted and
//! the current runtime key supplies both the proof and sequence endpoint.
//! Shared Realm presence requires an explicit current Public interaction mode;
//! the private exception is restricted to an accepted exact controller Direct pair.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use arkret::{
    DeviceId, DeviceMessagesAcknowledgementRequestBody, DidCoreId, EventId,
    KeyPackagesConsumeResponseBody, KeyPackagesUploadRequestBody, MlsKeyPackageRecord, RealmId,
    ServiceOperationId,
};
use garth::{
    ClientEvent, CursorStore, DurableInboxStore, EventCacheStore, OutboundEngine,
    OutboundEngineOutcome, OutboundQueueStore,
};
use savfox_channels::arkret::{
    ArkretAccountConfig, ArkretAgentSessionProvider, ArkretChannelConfig,
    ArkretContentEncryptionFloor, ArkretDecryptDetailedOutcome, ArkretEncryptOutcome,
    ArkretHttpClient, ArkretInboundEvent, ArkretInboundParseResult, ArkretInboundSkipReason,
    ArkretInboundSkippedEvent, ArkretKeyRef, ArkretMlsWelcomeConsumeBinding,
    ArkretRealmCryptoPolicy, FileArkretCryptoStore, MessageCreateRequest, SidecarExchangeAdmission,
    SidecarExchangeContext, SidecarExchangeStore, SidecarReplyRoute, SidecarRequestGate,
    SidecarTerminalAdmission, UnableToDecryptReason, account_allows_event_read,
    build_message_create_event, build_user_facing_response_metadata, encode_sidecar_reply_target,
    gate_inbound_exchange_control, gate_inbound_request_binding, open_account_store,
    parse_event_values_for_account, resolve_arkret_outbound_account_for_binding,
    sidecar_binding_from_metadata_plaintext, structured_mention_account_ids,
    verify_keypackages_consume_request,
};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use super::{ChannelRegistry, runtime};
use crate::session::SessionStore;
use crate::session_bridge::GatewayChannel;

pub(crate) mod governance;
pub mod native_reply;
mod receive;

/// Per-(channel, account) runtime handles. Indexed by `{channel_id}::{account_id}`.
#[derive(Default)]
struct ArkretRuntimeState {
    handles: HashMap<String, tokio::task::JoinHandle<()>>,
    diagnostics: HashMap<String, ArkretListenerDiagnostic>,
}

fn account_runtime_generations() -> &'static StdMutex<HashMap<String, u64>> {
    static GENERATIONS: OnceLock<StdMutex<HashMap<String, u64>>> = OnceLock::new();
    GENERATIONS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn advance_account_runtime_generation(key: &str) {
    let mut generations = account_runtime_generations()
        .lock()
        .expect("Arkret runtime generations");
    let generation = generations.entry(key.to_owned()).or_default();
    *generation = generation
        .checked_add(1)
        .expect("Arkret runtime generation overflow");
}

fn account_runtime_fence(
    channel_id: &str,
    account_id: &str,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let key = task_key(channel_id, account_id);
    let expected = *account_runtime_generations()
        .lock()
        .expect("Arkret runtime generations")
        .entry(key.clone())
        .or_default();
    Arc::new(move || {
        account_runtime_generations()
            .lock()
            .ok()
            .and_then(|generations| generations.get(&key).copied())
            == Some(expected)
    })
}

fn known_revoked_authorizations() -> &'static StdMutex<HashSet<(String, String, String)>> {
    static REVOKED: OnceLock<StdMutex<HashSet<(String, String, String)>>> = OnceLock::new();
    REVOKED.get_or_init(|| StdMutex::new(HashSet::new()))
}

fn authorization_fence_key(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> Option<(String, String, String)> {
    Some((
        channel.id.clone(),
        account.id.clone(),
        account.authorized_event_ref.clone()?,
    ))
}

#[derive(Debug, Clone)]
struct ArkretListenerDiagnostic {
    channel_id: String,
    account_id: String,
    principal_id: String,
    phase: &'static str,
    attempt: u64,
    last_error: Option<String>,
    last_reason_code: Option<String>,
    last_event_id: Option<String>,
    last_realm_id: Option<String>,
    last_local_agent_id: Option<String>,
    last_presence_at: Option<arkret_canonical::Timestamp>,
    last_presence_error: Option<String>,
    presence_heartbeats: u64,
    received_events: u64,
    dispatched_events: u64,
    baselined_events: u64,
    skipped_events: u64,
    updated_at: arkret_canonical::Timestamp,
}

impl ArkretListenerDiagnostic {
    fn new(channel: &ArkretChannelConfig, account: &ArkretAccountConfig) -> Self {
        Self {
            channel_id: channel.id.clone(),
            account_id: account.id.clone(),
            principal_id: account.principal_id.clone(),
            phase: "scheduled",
            attempt: 0,
            last_error: None,
            last_reason_code: None,
            last_event_id: None,
            last_realm_id: None,
            last_local_agent_id: None,
            last_presence_at: None,
            last_presence_error: None,
            presence_heartbeats: 0,
            received_events: 0,
            dispatched_events: 0,
            baselined_events: 0,
            skipped_events: 0,
            updated_at: arkret_canonical::Timestamp::now(),
        }
    }

    fn to_value(&self, running: bool) -> Value {
        json!({
            "channel_id": self.channel_id,
            "account_id": self.account_id,
            "principal_id": self.principal_id,
            "phase": self.phase,
            "running": running,
            "attempt": self.attempt,
            "last_error": self.last_error,
            "last_reason_code": self.last_reason_code,
            "last_event_id": self.last_event_id,
            "last_realm_id": self.last_realm_id,
            "last_local_agent_id": self.last_local_agent_id,
            "last_presence_at": self.last_presence_at,
            "last_presence_error": self.last_presence_error,
            "presence_heartbeats": self.presence_heartbeats,
            "scope_recovery": self.last_reason_code.as_deref().and_then(savfox_gateway_shared::arkret::agent_scope_recovery),
            "received_events": self.received_events,
            "dispatched_events": self.dispatched_events,
            "baselined_events": self.baselined_events,
            "skipped_events": self.skipped_events,
            "updated_at": self.updated_at,
        })
    }
}

const ACCOUNT_EVENT_DEDUPE_MAX: usize = 4096;
const ACCOUNT_SCAN_CATCHUP_LIMIT: u16 = 100;
const ACCOUNT_SCAN_CATCHUP_MAX_PAGES: usize = 64;
const ACCOUNT_AUTH_WARNING_INTERVAL: Duration = Duration::from_secs(30);
/// v1 session Signals expire after 30 seconds. Twenty seconds leaves room for
/// scheduling, network jitter and an in-band session refresh.
const ACCOUNT_PRESENCE_REFRESH: Duration = Duration::from_secs(20);
const DEVICE_MESSAGES_PULL_MAX_PAGES: usize = 16;

const KEYPACKAGES_UPLOAD_SCOPE: &str = ServiceOperationId::SELF_KEYS_KEYPACKAGES_COMMAND_UPLOAD_V1;
const KEYPACKAGES_CONSUME_SCOPE: &str =
    ServiceOperationId::SELF_KEYS_KEYPACKAGES_COMMAND_CONSUME_V1;
const KEYPACKAGE_MIN_AVAILABLE: usize = 8;
const DEVICE_MESSAGES_LIST_SCOPE: &str = ServiceOperationId::SELF_DEVICE_MESSAGES_READ_LIST_V1;
const DEVICE_MESSAGES_ACK_SCOPE: &str = ServiceOperationId::SELF_DEVICE_MESSAGES_COMMAND_ACK_V1;

fn runtime_state() -> &'static StdMutex<ArkretRuntimeState> {
    static STATE: OnceLock<StdMutex<ArkretRuntimeState>> = OnceLock::new();
    STATE.get_or_init(|| StdMutex::new(ArkretRuntimeState::default()))
}

fn task_key(channel_id: &str, account_id: &str) -> String {
    format!("{channel_id}::{account_id}")
}

fn update_listener_diagnostic(
    channel_id: &str,
    account_id: &str,
    update: impl FnOnce(&mut ArkretListenerDiagnostic),
) {
    let key = task_key(channel_id, account_id);
    let Ok(mut state) = runtime_state().lock() else {
        warn!(
            channel_id,
            account_id, "arkret: runtime state mutex poisoned while updating diagnostics"
        );
        return;
    };
    if let Some(diagnostic) = state.diagnostics.get_mut(&key) {
        update(diagnostic);
        diagnostic.updated_at = arkret_canonical::Timestamp::now();
    }
}

/// Emit only bounded, non-identifying observations from the existing listener state.
fn observe_inbound_boundary(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    stage: &'static str,
) {
    let counters = runtime_state().lock().ok().and_then(|state| {
        state
            .diagnostics
            .get(&task_key(&channel.id, &account.id))
            .map(|diagnostic| {
                (
                    diagnostic.received_events,
                    diagnostic.dispatched_events,
                    diagnostic.baselined_events,
                    diagnostic.skipped_events,
                )
            })
    });
    if let Some((received, dispatched, baselined, skipped)) = counters {
        info!(
            stage,
            received_events = received,
            dispatched_events = dispatched,
            baselined_events = baselined,
            skipped_events = skipped,
            "arkret: safe inbound boundary"
        );
    } else {
        info!(
            stage,
            listener_present = false,
            "arkret: safe inbound boundary"
        );
    }
}

fn record_listener_failure(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    phase: &'static str,
    error: impl std::fmt::Display,
) {
    let error = error.to_string();
    update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
        diagnostic.phase = phase;
        diagnostic.last_reason_code = arkret_reason_code(&error);
        diagnostic.last_error = Some(error);
    });
}

fn record_listener_service_failure(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    phase: &'static str,
    error: impl std::fmt::Display,
    reason: Option<&str>,
) {
    update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
        diagnostic.phase = phase;
        diagnostic.last_reason_code = reason.map(str::to_owned);
        diagnostic.last_error = Some(error.to_string());
    });
}

fn transport_service_reason(error: &garth::Error) -> Option<&str> {
    match error {
        garth::Error::Api { error, .. } => error
            .extensions
            .get("reason_code")
            .and_then(Value::as_str)
            .or_else(|| reason_code_from_message(&error.detail)),
        _ => None,
    }
}

fn listener_service_reason(error: &anyhow::Error) -> Option<&str> {
    savfox_channels::arkret::agent_session_exchange_reason(error).or_else(|| {
        error.chain().find_map(|source| {
            source
                .downcast_ref::<garth::Error>()
                .and_then(transport_service_reason)
        })
    })
}

fn record_listener_phase(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    phase: &'static str,
) {
    update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
        diagnostic.phase = phase;
        diagnostic.last_error = None;
        diagnostic.last_reason_code = None;
    });
}

fn arkret_reason_code(error: &str) -> Option<String> {
    reason_code_from_message(error).map(str::to_owned)
}

fn reason_code_from_message(error: &str) -> Option<&str> {
    let marker = "reason_code=";
    let start = error.find(marker)? + marker.len();
    let code = error[start..]
        .split(|ch: char| !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'))
        .next()
        .unwrap_or_default();
    (!code.is_empty()).then_some(code)
}

pub(crate) fn arkret_account_runtime_diagnostics(channel_id: &str) -> Vec<Value> {
    let prefix = format!("{channel_id}::");
    let Ok(state) = runtime_state().lock() else {
        return Vec::new();
    };
    let mut values = state
        .diagnostics
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(key, diagnostic)| {
            let running = state
                .handles
                .get(key)
                .is_some_and(|handle| !handle.is_finished());
            diagnostic.to_value(running)
        })
        .collect::<Vec<_>>();
    values.sort_by(|left, right| {
        left.get("account_id")
            .and_then(Value::as_str)
            .cmp(&right.get("account_id").and_then(Value::as_str))
    });
    values
}

pub(crate) async fn start_arkret_channel(
    config: &savfox_core::config::channel_store::ChannelConfig,
    _registry: &ChannelRegistry,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> anyhow::Result<()> {
    let arkret_config = ArkretChannelConfig::from_strict_agent_config(config)?;
    arkret_config
        .validate()
        .with_context(|| format!("Arkret channel '{}' config validation failed", config.id))?;

    info!(
        "arkret: channel '{}' validated; {} account(s), base_url='{}'",
        arkret_config.id,
        arkret_config.accounts.len(),
        arkret_config.base_url,
    );

    if let Some(owner_home) = std::env::var_os("SAVFOX_ARKRET_NATIVE_OWNER_HOME") {
        let owner = std::path::PathBuf::from(owner_home).canonicalize()?;
        anyhow::ensure!(
            gateway_channel.config().savfox_home.canonicalize()? == owner,
            "native Arkret owner home differs from the UI gateway home"
        );
        // Explicit native deployment leaves the ordinary process UI/onboarding
        // only. It must NOT consume, decrypt or ACK any account listener input.
        return Ok(());
    }
    for account in &arkret_config.accounts {
        if account.listen {
            spawn_account_listener(
                gateway_channel.config().savfox_home.clone(),
                arkret_config.clone(),
                account.clone(),
                Arc::clone(gateway_channel),
                Arc::clone(session_store),
            );
        }
    }

    Ok(())
}

/// Abort and drop all account-subscribe listener tasks belonging to a channel.
///
/// Called when an Arkret channel is disabled/deleted so the long-poll tasks
/// (and their `JoinHandle`s) don't leak and keep dispatching events for a
/// channel the operator already removed. Returns the number of tasks stopped.
pub(crate) fn stop_arkret_account_listeners(channel_id: &str) -> usize {
    let prefix = format!("{channel_id}::");
    let invalidated: Vec<String> = account_runtime_generations()
        .lock()
        .expect("Arkret runtime generations")
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    for key in invalidated {
        advance_account_runtime_generation(&key);
    }
    let Ok(mut state) = runtime_state().lock() else {
        warn!("arkret: runtime state mutex poisoned; cannot stop listeners for '{channel_id}'");
        return 0;
    };
    let keys: Vec<String> = state
        .handles
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    let mut stopped = 0;
    for key in keys {
        if let Some(handle) = state.handles.remove(&key) {
            handle.abort();
            stopped += 1;
        }
        if let Some(diagnostic) = state.diagnostics.get_mut(&key) {
            diagnostic.phase = "stopped";
            diagnostic.updated_at = arkret_canonical::Timestamp::now();
        }
    }
    stopped
}

/// Remove the in-memory runtime record for an account whose binding was
/// explicitly erased. A later replacement pairing uses a different account id;
/// retaining the old terminal diagnostic would make channel-level health look
/// failed even while the replacement listener is healthy.
fn forget_arkret_account_runtime(channel_id: &str, account_id: &str) {
    let key = task_key(channel_id, account_id);
    advance_account_runtime_generation(&key);
    let Ok(mut state) = runtime_state().lock() else {
        warn!(
            channel_id,
            account_id, "arkret: runtime state mutex poisoned while forgetting unbound account"
        );
        return;
    };
    if let Some(handle) = state.handles.remove(&key) {
        handle.abort();
    }
    state.diagnostics.remove(&key);
}

pub(crate) fn arkret_account_listener_count(channel_id: &str) -> usize {
    let prefix = format!("{channel_id}::");
    let Ok(state) = runtime_state().lock() else {
        warn!("arkret: runtime state mutex poisoned; cannot inspect listeners for '{channel_id}'");
        return 0;
    };
    state
        .handles
        .iter()
        .filter(|(key, handle)| {
            key.starts_with(&prefix)
                && !handle.is_finished()
                && state.diagnostics.get(*key).is_some_and(|diagnostic| {
                    matches!(diagnostic.phase, "subscribing" | "dispatching")
                })
        })
        .count()
}

pub(crate) fn arkret_account_listener_task_count(channel_id: &str) -> usize {
    let prefix = format!("{channel_id}::");
    let Ok(state) = runtime_state().lock() else {
        warn!("arkret: runtime state mutex poisoned; cannot inspect tasks for '{channel_id}'");
        return 0;
    };
    state
        .handles
        .iter()
        .filter(|(key, handle)| key.starts_with(&prefix) && !handle.is_finished())
        .count()
}

fn spawn_account_listener(
    savfox_home: PathBuf,
    channel: ArkretChannelConfig,
    account: ArkretAccountConfig,
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
) {
    let key = task_key(&channel.id, &account.id);
    advance_account_runtime_generation(&key);
    if let Ok(mut state) = runtime_state().lock() {
        state.diagnostics.insert(
            key.clone(),
            ArkretListenerDiagnostic::new(&channel, &account),
        );
    }
    let diagnostic_channel_id = channel.id.clone();
    let diagnostic_account_id = account.id.clone();
    let handle = tokio::spawn(async move {
        run_account_listener_retry_loop(diagnostic_channel_id, diagnostic_account_id, move || {
            run_account_listener(
                savfox_home.clone(),
                channel.clone(),
                account.clone(),
                Arc::clone(&gateway_channel),
                Arc::clone(&session_store),
            )
        })
        .await;
    });
    let Ok(mut state) = runtime_state().lock() else {
        warn!("arkret: runtime state mutex poisoned; aborting listener task '{key}'");
        handle.abort();
        return;
    };
    if let Some(prev) = state.handles.insert(key, handle) {
        prev.abort();
    }
}

async fn run_account_listener_retry_loop<F, Fut>(
    diagnostic_channel_id: String,
    diagnostic_account_id: String,
    mut run: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut attempt = 0_u64;
    loop {
        attempt = attempt.saturating_add(1);
        update_listener_diagnostic(
            &diagnostic_channel_id,
            &diagnostic_account_id,
            |diagnostic| {
                diagnostic.phase = "starting";
                diagnostic.attempt = attempt;
            },
        );
        run().await;
        let migration_reason = runtime_state().lock().ok().and_then(|state| {
            state
                .diagnostics
                .get(&task_key(&diagnostic_channel_id, &diagnostic_account_id))
                .and_then(|diagnostic| diagnostic.last_reason_code.clone())
        });
        let recovery = migration_reason.as_deref().and_then(|reason| {
            if reason == "agent_requested_scope_commitment_invalid" {
                Some("restore_verified_birth_commitment")
            } else {
                savfox_gateway_shared::arkret::agent_scope_recovery(reason)
            }
        });
        if let Some(recovery) = recovery {
            update_listener_diagnostic(
                &diagnostic_channel_id,
                &diagnostic_account_id,
                |diagnostic| diagnostic.phase = "migration_required",
            );
            warn!(
                channel_id = %diagnostic_channel_id,
                account_id = %diagnostic_account_id,
                recovery,
                "arkret: Agent scope requires an explicit authorization recovery; listener stopped without expanding scope"
            );
            break;
        }
        let retry_delay = Duration::from_secs(attempt.min(6).pow(2));
        update_listener_diagnostic(
            &diagnostic_channel_id,
            &diagnostic_account_id,
            |diagnostic| diagnostic.phase = "retry_wait",
        );
        warn!(
            channel_id = %diagnostic_channel_id,
            account_id = %diagnostic_account_id,
            attempt,
            retry_delay_ms = retry_delay.as_millis(),
            "arkret: listener attempt ended; retrying instead of leaving a stale connected task"
        );
        tokio::time::sleep(retry_delay).await;
    }
}

async fn run_account_listener(
    savfox_home: PathBuf,
    channel: ArkretChannelConfig,
    account: ArkretAccountConfig,
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
) {
    if !account.has_requested_scope(ServiceOperationId::SELF_COMMITTED_EVENT_STREAM_SUBSCRIBE_V1) {
        record_listener_failure(
            &channel,
            &account,
            "scope_rejected",
            "missing ak.self.committed_event.stream.subscribe.v1",
        );
        warn!(
            "arkret: account '{}' listen=true but missing ak.self.committed_event.stream.subscribe.v1; refusing to open subscribe endpoint",
            account.id
        );
        runtime::record_channel_probe("arkret", "error").await;
        return;
    }

    let account_store = match open_account_store(
        &savfox_home,
        &channel.id,
        &account.id,
        ACCOUNT_EVENT_DEDUPE_MAX,
    ) {
        Ok(store) => store,
        Err(err) => {
            warn!(
                "arkret: account '{}' failed to open durable subscribe state: {err}",
                account.id
            );
            record_listener_failure(&channel, &account, "store_error", &err);
            runtime::record_channel_probe("arkret", "error").await;
            return;
        }
    };
    let crypto_store = FileArkretCryptoStore::for_account(&savfox_home, &channel.id, &account.id);
    if let Err(err) = crypto_store
        .expire_history_requests(arkret_canonical::Timestamp::now())
        .await
    {
        record_listener_failure(&channel, &account, "history_request_expiry_failed", &err);
        return;
    }
    if let Err(err) = crypto_store.ensure_created() {
        warn!(
            "arkret: account '{}' crypto state unavailable at {}: {err:#}",
            account.id,
            crypto_store.path().display()
        );
    }

    let provider = match construct_account_provider(&savfox_home, &channel, &account).await {
        Ok(provider) => provider,
        Err(err) => {
            warn!(
                "arkret: account '{}' on channel '{}' failed to construct session provider: {err:#}",
                account.id, channel.id
            );
            record_listener_failure(
                &channel,
                &account,
                "session_provider_error",
                format!("{err:#}"),
            );
            if let Some(reason) = savfox_channels::arkret::agent_session_exchange_reason(&err) {
                update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
                    diagnostic.last_reason_code = Some(reason.to_owned());
                });
            }
            runtime::record_channel_probe("arkret", "error").await;
            return;
        }
    };
    let client = match ArkretHttpClient::from_provider(&provider, &crypto_store).await {
        Ok(client) => client,
        Err(error) => {
            warn!(
                "arkret: account '{}' failed to build authenticated HTTP client: {error}",
                account.id
            );
            record_listener_service_failure(
                &channel,
                &account,
                "authentication_error",
                &error,
                transport_service_reason(&error),
            );
            runtime::record_channel_probe("arkret", "error").await;
            return;
        }
    };
    record_listener_phase(&channel, &account, "subscribing");
    runtime::record_channel_probe("arkret", "ok").await;
    run_account_key_lifecycle_maintenance(
        &client,
        &channel,
        &account,
        &account_store,
        &crypto_store,
        "startup",
    )
    .await;

    match crate::arkret_delivery::resume_pending_checkpoints(&savfox_home, &channel.id, &account.id)
        .await
    {
        Ok(count) if count > 0 => info!(
            channel_id = %channel.id,
            account_id = %account.id,
            published = count,
            "arkret: resumed durable checkpoint deliveries before subscribing"
        ),
        Ok(_) => {}
        Err(error) => warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: could not inspect pending checkpoint deliveries: {error:#}"
        ),
    }

    runtime::record_channel_probe("arkret", "ok").await;
    match receive::drive(
        &provider,
        &channel,
        &account,
        account_store,
        crypto_store,
        gateway_channel,
        session_store,
    )
    .await
    {
        AccountEngineOutcome::Retry { error } => {
            record_listener_service_failure(
                &channel,
                &account,
                "subscribe_error",
                format!("{error:#}"),
                listener_service_reason(&error),
            );
            warn!(
                "arkret: subscribe engine for '{}/{}' failed: {error:#}",
                channel.id, account.id
            );
            runtime::record_channel_probe("arkret", "error").await;
        }
    }
}

#[derive(Debug)]
enum AccountEngineOutcome {
    Retry { error: anyhow::Error },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccountInboundMode {
    Baseline,
    Hydrate,
    Trigger,
}

impl AccountInboundMode {
    fn suppresses_agent_dispatch(self) -> bool {
        self != Self::Trigger
    }
}

fn account_inbound_mode(events: &[ClientEvent]) -> AccountInboundMode {
    match events.first() {
        Some(ClientEvent::AccountUpdates(updates)) if updates.initial_catchup => {
            AccountInboundMode::Baseline
        }
        _ => AccountInboundMode::Trigger,
    }
}

async fn refresh_account_presence(
    provider: &ArkretAgentSessionProvider,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
) {
    let ready_realms = match crypto_store.presence_ready_realm_ids() {
        Ok(realms) => realms,
        Err(error) => {
            record_presence_failure(
                channel,
                account,
                format!("load MLS presence scopes: {error:#}"),
            );
            return;
        }
    };
    if ready_realms.is_empty() {
        return;
    }
    let Some(key_ref) = account.key_ref.as_ref() else {
        record_presence_failure(channel, account, "missing runtime keyRef");
        return;
    };
    let Some(verification_method) = account.verification_method.as_deref() else {
        record_presence_failure(channel, account, "missing runtime verificationMethod");
        return;
    };
    let client = match ArkretHttpClient::from_provider(provider, crypto_store).await {
        Ok(client) => client,
        Err(error) => {
            record_presence_failure(
                channel,
                account,
                format!("restore authenticated presence client: {error}"),
            );
            return;
        }
    };

    // Presence has no autonomous participation bit. Preserve the real issued
    // session, native key binding and mode/current gates without fabricating
    // the issuer-private selection overlay absent from public opaque issuance.
    let Some(presence_state) = provider.session().current_state().filter(|state| {
        refreshed_grant_matches_account(
            state,
            account,
            ServiceOperationId::SELF_SIGNAL_COMMAND_SEND_V1,
        ) && presence_session_matches_runtime(provider, state, account)
    }) else {
        record_presence_failure(channel, account, "presence runtime session is unavailable");
        return;
    };

    let authorization_ref = match EventId::new(
        account
            .authorized_event_ref
            .as_deref()
            .unwrap_or_default()
            .to_owned(),
    ) {
        Ok(reference) => reference,
        Err(error) => {
            record_presence_failure(
                channel,
                account,
                format!("invalid accepted presence key ref: {error}"),
            );
            return;
        }
    };
    for realm in ready_realms {
        let realm_id = match RealmId::new(realm.clone()) {
            Ok(realm_id) => realm_id,
            Err(error) => {
                record_presence_failure(
                    channel,
                    account,
                    format!("invalid presence Realm id '{realm}': {error}"),
                );
                continue;
            }
        };
        let content = match client.for_realm(&realm_id).await {
            Ok(content) => content,
            Err(error) => {
                record_presence_failure(
                    channel,
                    account,
                    format!("restore presence resource session: {error}"),
                );
                continue;
            }
        };
        let client = &content;
        let eligible_head =
            match verified_realm_presence_head(client, crypto_store, account, &realm_id).await {
                Ok(Some(head)) => head,
                Ok(None) => continue,
                Err(error) => {
                    record_presence_failure(
                        channel,
                        account,
                        format!("verify presence interaction scope: {error}"),
                    );
                    continue;
                }
            };
        let authority_head = match verified_presence_authority_head(client, &realm_id).await {
            Ok(head) => head,
            Err(error) => {
                record_presence_failure(
                    channel,
                    account,
                    format!("verify current Commit head for presence Realm '{realm}': {error}"),
                );
                continue;
            }
        };
        // A mode/pair from an earlier cut cannot authorize a newly observed head.
        // Skip this heartbeat on a moving cut; the next scheduled refresh rereads.
        if authority_head != eligible_head
            || provider.session().current_state().as_ref() != Some(&presence_state)
            || !presence_session_matches_runtime(provider, &presence_state, account)
        {
            continue;
        }
        let envelope = match crypto_store.seal_online_presence_signal(
            realm_id.as_str(),
            &account.actor_account_id,
            verification_method,
            &authorization_ref,
            key_ref,
            &authority_head,
            arkret_canonical::Timestamp::now(),
        ) {
            Ok(envelope) => envelope,
            Err(error) => {
                record_presence_failure(
                    channel,
                    account,
                    format!("seal encrypted presence for Realm '{realm}': {error:#}"),
                );
                continue;
            }
        };
        match client.inner().signal_send(&envelope).await {
            Ok(outcome) if outcome.accepted && outcome.scope_ref == envelope.scope_ref => {
                update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
                    diagnostic.last_presence_at = Some(arkret_canonical::Timestamp::now());
                    diagnostic.last_presence_error = None;
                    diagnostic.presence_heartbeats =
                        diagnostic.presence_heartbeats.saturating_add(1);
                });
                debug!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    realm_id = %realm,
                    "arkret: encrypted Agent presence heartbeat accepted"
                );
            }
            Ok(outcome) => record_presence_failure(
                channel,
                account,
                format!(
                    "presence submit for Realm '{realm}' returned accepted={} scope={:?}",
                    outcome.accepted, outcome.scope_ref
                ),
            ),
            Err(error) => record_presence_failure(
                channel,
                account,
                format!("submit presence for Realm '{realm}': {error}"),
            ),
        }
    }
}

fn presence_session_matches_runtime(
    provider: &ArkretAgentSessionProvider,
    state: &garth::SessionGrantState,
    account: &ArkretAccountConfig,
) -> bool {
    let (Some(method), Some(reference)) = (
        account.verification_method.as_deref(),
        account.authorized_event_ref.as_deref(),
    ) else {
        return false;
    };
    provider
        .factory()
        .require_runtime_binding(state, &account.actor_account_id, method, reference)
        .is_ok()
}

#[cfg(test)]
fn presence_observation_matches_runtime(
    observation: &arkret::AgentParticipationObservation,
    account: &ArkretAccountConfig,
) -> bool {
    let now = arkret_canonical::Timestamp::now();
    observation.agent_account == account.actor_account_id
        && observation.controller_account == account.controller_account_id
        && observation.observed_at <= now
        && now < observation.expires_at
        && account.verification_method.as_deref() == Some(observation.verification_method.as_str())
        && account.authorized_event_ref.as_deref()
            == Some(observation.agent_key_authorization_ref.as_str())
}

fn public_presence_mode_matches_account(
    entry: &arkret::CurrentAgentInteraction,
    account: &ArkretAccountConfig,
) -> bool {
    entry.selector.agent_account_id == account.actor_account_id
        && entry.value.controller_account_id == account.controller_account_id
        && entry.value.interaction_mode == arkret::AgentInteractionMode::Public
}

fn owner_direct_main_strand(
    entries: &[arkret::CurrentState],
    account: &ArkretAccountConfig,
) -> anyhow::Result<Option<arkret::StrandId>> {
    let agent = arkret::ActorId::account(account.actor_account_id.clone());
    let controller = arkret::ActorId::account(account.controller_account_id.clone());
    let mut matched = None;
    for entry in entries {
        let arkret::CurrentState::Value {
            selector: arkret::CurrentSelector::DirectConversationBinding { pair_key },
            value,
            ..
        } = entry
        else {
            continue;
        };
        let binding: arkret::DirectConversationBindingCurrentValue =
            serde_json::from_value(value.clone())?;
        binding.validate_shape()?;
        anyhow::ensure!(
            binding.binding.pair_key == *pair_key,
            "Direct presence binding differs from its selector"
        );
        let owner_pair = binding.binding.authorization_basis.kind
            == arkret::DirectConversationAuthorizationKind::AgentController
            && binding.binding.unordered_participant_ids.contains(&agent)
            && binding
                .binding
                .unordered_participant_ids
                .contains(&controller);
        anyhow::ensure!(
            matched.is_none() || !owner_pair,
            "Direct presence snapshot repeats the owner pair"
        );
        if owner_pair {
            matched = Some(binding.binding.main_strand_id);
        }
    }
    Ok(matched)
}

fn direct_presence_head_from_verified_cut(
    entries: &[arkret::CurrentState],
    visible_heads: &[arkret::CommitStreamHead],
    realm_id: &RealmId,
    account: &ArkretAccountConfig,
) -> anyhow::Result<Option<arkret::CommitStreamHead>> {
    if owner_direct_main_strand(entries, account)?.is_none() {
        return Ok(None);
    }
    let stream = arkret::StreamRef::Realm {
        realm_id: realm_id.clone(),
    };
    let mut heads = visible_heads
        .iter()
        .filter(|head| head.stream_ref == stream);
    let head = heads
        .next()
        .context("Direct presence snapshot omits the Realm head")?;
    anyhow::ensure!(
        heads.next().is_none(),
        "Direct presence snapshot repeats the Realm head"
    );
    Ok(Some(head.clone()))
}

async fn verified_realm_presence_head(
    http: &ArkretHttpClient,
    crypto_store: &FileArkretCryptoStore,
    account: &ArkretAccountConfig,
    realm_id: &RealmId,
) -> anyhow::Result<Option<arkret::CommitStreamHead>> {
    if crypto_store.realm_is_direct_conversation(realm_id.as_str())? {
        let (snapshot, _) = governance::verified_scope_snapshot(http, realm_id).await?;
        return direct_presence_head_from_verified_cut(
            &snapshot.current_state_entries,
            &snapshot.visible_stream_heads,
            realm_id,
            account,
        );
    }
    let outcome = garth::own_station_results::read_own_station_agent_interaction(
        http.own_station()?,
        realm_id,
        &account.actor_account_id,
    )
    .await
    .and_then(|response| response.into_value().map_err(garth::Error::from));
    public_presence_head_from_verified_read(outcome, account)
}

fn public_presence_head_from_verified_read(
    outcome: garth::Result<arkret::exact_current_state::ExactCurrentStateReadResponseBody>,
    account: &ArkretAccountConfig,
) -> anyhow::Result<Option<arkret::CommitStreamHead>> {
    Ok(match outcome? {
        arkret::exact_current_state::ExactCurrentStateReadResponseBody::Present {
            effective_stream_head,
            current_state: arkret::exact_current_state::ExactCurrentState::AgentInteraction(entry),
            ..
        } if public_presence_mode_matches_account(&entry, account) => Some(effective_stream_head),
        // Both private and authoritative never-written suppress shared presence.
        // Unknown reads propagate their diagnostic; they never imply Public.
        _ => None,
    })
}

async fn verified_presence_authority_head(
    http: &ArkretHttpClient,
    realm_id: &RealmId,
) -> anyhow::Result<arkret::CommitStreamHead> {
    let response = http
        .own_station()?
        .snapshot_head(&arkret::StreamRef::Realm {
            realm_id: realm_id.clone(),
        })
        .await?;
    let mut replica = garth::own_station_results::OwnStationReplica::new(realm_id.clone());
    replica.install_bound_snapshot(&response)?;
    let stream = arkret::StreamRef::Realm {
        realm_id: realm_id.clone(),
    };
    let mut heads = response
        .value()?
        .visible_stream_heads
        .iter()
        .filter(|head| head.stream_ref == stream);
    let head = heads
        .next()
        .context("presence current snapshot omits Realm head")?
        .clone();
    anyhow::ensure!(
        heads.next().is_none(),
        "presence snapshot duplicates Realm head"
    );
    http.own_station()?.check_session()?;
    Ok(head)
}

fn record_presence_failure(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    error: impl Into<String>,
) {
    let error = error.into();
    update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
        diagnostic.last_presence_error = Some(error.clone());
    });
    warn!(
        channel_id = %channel.id,
        account_id = %account.id,
        "arkret: presence heartbeat unavailable: {error}"
    );
}

#[allow(clippy::too_many_arguments)]
async fn process_durable_account_work(
    provider: &ArkretAgentSessionProvider,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
    last_auth_warning: &mut Option<tokio::time::Instant>,
) {
    let now_ms = arkret_canonical::Timestamp::now().as_millisecond();
    let inbox_due = match account_store.ready_inbox_heads(now_ms, &BTreeSet::new(), 1) {
        Ok(deliveries) => !deliveries.is_empty(),
        Err(error) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: failed to preflight durable account inbox: {error}"
            );
            return;
        }
    };
    let outbound_active = match account_store.has_active_outbound() {
        Ok(active) => active,
        Err(error) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: failed to preflight durable account outbound queue: {error}"
            );
            return;
        }
    };
    if !inbox_due && !outbound_active {
        return;
    }

    let client = match ArkretHttpClient::from_provider(provider, crypto_store).await {
        Ok(client) => {
            *last_auth_warning = None;
            client
        }
        Err(error) => {
            let now = tokio::time::Instant::now();
            let warning_due = last_auth_warning
                .is_none_or(|last| now.duration_since(last) >= ACCOUNT_AUTH_WARNING_INTERVAL);
            if warning_due {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    inbox_due,
                    outbound_active,
                    "arkret: cannot drain durable account work without an authenticated client: {error}"
                );
                *last_auth_warning = Some(now);
            }
            return;
        }
    };
    // Welcome recovery remains independent of a blocked account inbox head.
    // The retrying Commit must not prevent installing its missing local base.
    run_account_key_lifecycle_maintenance(
        &client,
        channel,
        account,
        account_store,
        crypto_store,
        "durable_retry",
    )
    .await;
    process_durable_account_inbox(
        provider,
        &client,
        channel,
        account,
        account_store,
        crypto_store,
        gateway_channel,
        session_store,
    )
    .await;
    drain_pending_account_outbound(provider, account_store, channel, account, crypto_store).await;
}

/// Revalidate locally queued producer bytes against the configured runtime
/// key and current encryption policy. Acceptance remains the Station's decision.
fn queued_message_matches_runtime(
    event: &arkret::Event,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
) -> anyhow::Result<bool> {
    crypto_store.require_creator_ready(&event.scope_ref)?;
    if event.actor_id != arkret::ActorId::account(account.actor_account_id.clone()) {
        return Ok(false);
    }
    let Some(proof) = event.producer_proof.as_ref() else {
        return Ok(false);
    };
    if account.verification_method.as_deref() != Some(proof.verification_method.as_str()) {
        return Ok(false);
    }
    let evidence = account
        .current_signer_evidence
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("runtime signer evidence is unavailable"))?;
    let reference = account
        .signer_resolution_evidence_ref
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("runtime signer evidence reference is unavailable"))?;
    evidence.validate_against(reference)?;
    let root = &evidence.authenticated_signer_evidence;
    root.validate()?;
    if root.signer_kind != arkret::AuthenticatedSignerKind::Agent
        || root.subject_id.as_str() != account.principal_id
        || root.verification_method != proof.verification_method
    {
        return Ok(false);
    }
    let public_key = arkret::signatures::PublicKeyMaterial::Jwk {
        value: serde_json::to_value(&evidence.authenticated_signer_evidence.public_key_jwk)?,
    };
    let bytes = arkret::canonical::canonical_json_bytes(&event.digest_payload()?)?;
    if arkret::signatures::verify_ed25519_detached_jws_proof_with_digest_suite(
        proof,
        &bytes,
        event.actual_signer(),
        &public_key,
        event.event_id.digest_suite_code().digest_suite(),
    )
    .is_err()
    {
        return Ok(false);
    }
    if event.kind == "ak.message.create"
        && !crypto_store.has_sidecar_strategy(&event.scope_ref)?
        && crypto_store.realm_requires_e2ee(event.scope_ref.effective_scope_key()?)?
        && !event.payload.contains_key("encrypted_content")
    {
        return Ok(false);
    }
    Ok(true)
}

fn verify_runtime_publication(
    request: arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody,
    account: &ArkretAccountConfig,
) -> anyhow::Result<
    arkret::VerifiedSubmission<
        arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody,
    >,
> {
    let evidence = account
        .current_signer_evidence
        .as_ref()
        .context("runtime signer evidence is unavailable")?;
    let reference = account
        .signer_resolution_evidence_ref
        .as_ref()
        .context("runtime signer evidence reference is unavailable")?;
    evidence.validate_against(reference)?;
    let root = &evidence.authenticated_signer_evidence;
    root.validate()?;
    let method = account
        .verification_method
        .as_ref()
        .context("runtime method is unavailable")?;
    anyhow::ensure!(
        root.signer_kind == arkret::AuthenticatedSignerKind::Agent
            && root.subject_id.as_str() == account.principal_id
            && root.verification_method.as_str() == method,
        "outbound runtime evidence differs from its configured identity"
    );
    let context = arkret::ProducerVerificationContext {
        actor: arkret::ActorId::account(account.actor_account_id.clone()),
        verification_method: root.verification_method.clone(),
        public_key: arkret::signatures::PublicKeyMaterial::Jwk {
            value: serde_json::to_value(&root.public_key_jwk)?,
        },
        digest_suite: arkret::DigestSuite::Sha256,
    };
    Ok(arkret::VerifiedSubmission::verify(request, |_| {
        Ok(context.clone())
    })?)
}

fn observed_message_selection(
    account: &ArkretAccountConfig,
    observation: &arkret::AgentParticipationObservation,
    realm: &RealmId,
    scope: &arkret::ScopeRef,
    strand: &arkret::StrandId,
) -> Option<bool> {
    let now = arkret_canonical::Timestamp::now();
    if scope.realm_id() != Some(realm)
        || observation.agent_account != account.actor_account_id
        || observation.controller_account != account.controller_account_id
        || observation.expires_at <= now
        || observation.observed_at > now
        || Some(observation.verification_method.as_str()) != account.verification_method.as_deref()
        || Some(observation.agent_key_authorization_ref.as_str())
            != account.authorized_event_ref.as_deref()
    {
        return None;
    }
    use arkret::ParticipationScope;
    let mut scopes = vec![ParticipationScope::Realm {
        realm_id: realm.clone(),
    }];

    scopes.push(ParticipationScope::Strand {
        realm_id: realm.clone(),
        strand_id: strand.clone(),
    });
    observation
        .observed_selection_for_scopes(&scopes)
        .map(|bits| bits.message_creation_allowed)
}

fn message_strand(event: &arkret::Event) -> anyhow::Result<arkret::StrandId> {
    let value = event
        .payload
        .get("strand_id")
        .and_then(serde_json::Value::as_str)
        .context("queued message lacks a Strand")?;
    Ok(arkret::StrandId::new(value)?)
}

async fn check_message_route(
    client: &ArkretHttpClient,
    store: &FileArkretCryptoStore,
    account: &ArkretAccountConfig,
    scope: &arkret::ScopeRef,
    realm: &RealmId,
    strand: &arkret::StrandId,
) -> anyhow::Result<()> {
    client.require_message_session(realm, account)?;
    if scope.realm_id() != Some(realm) {
        client.require_reply_strand(strand)?;
        let (owner, creation) = client
            .sidecar_creation(&arkret::StreamRef::from_scope(scope, None)?)
            .await?;
        anyhow::ensure!(
            owner == account.controller_account_id && creation.source_realm_id == *realm,
            "private route authority mismatch"
        );
    }
    if let Some(observation) = client.participation_observation()? {
        anyhow::ensure!(
            observed_message_selection(
                account,
                &observation,
                realm,
                &arkret::ScopeRef::Realm {
                    realm_id: realm.clone()
                },
                strand
            ) == Some(true),
            "Agent observation does not cover this reply"
        );
        return Ok(());
    }
    if scope.realm_id() != Some(realm) {
        // Fresh replies come from a verified, addressed exchange. Queued originals
        // retain the verified request's protection and signed carriers.
        // Coland checks current participation and effective membership on submit.
        client.require_reply_strand(strand)?;
        return Ok(());
    }
    // Opaque issuance supplies no private overlay. Owner Direct has its own
    // authenticated pair and main Strand. Final admission still checks current.
    anyhow::ensure!(
        matches!(scope, arkret::ScopeRef::Realm { realm_id } if realm_id == realm)
            && store.realm_is_direct_conversation(realm.as_str())?,
        "Agent route requires verified execution authority"
    );
    let (snapshot, _) = governance::verified_scope_snapshot(client, realm).await?;
    let entries = &snapshot.current_state_entries;
    let main = owner_direct_main_strand(entries, account)?
        .context("Direct reply has no accepted owner pair")?;
    // verified_scope_snapshot binds every current selector to this Realm.
    anyhow::ensure!(
        &main == strand || entries.iter().any(|entry| matches!(entry,
            arkret::CurrentState::Value { selector: arkret::CurrentSelector::Strand { strand_id }, .. }
                if strand_id == strand)),
        "Direct reply Chat is outside its accepted Realm"
    );
    Ok(())
}

fn queued_message_target(
    service: &ArkretHttpClient,
    event: &arkret::Event,
) -> anyhow::Result<(RealmId, arkret::StrandId)> {
    if let Some(route) = service.open_response_route(event)? {
        return Ok((route.realm_id, route.strand_id));
    }
    Ok((event.require_realm_id()?, message_strand(event)?))
}

async fn check_queued_publication(
    request: arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody,
    account: &ArkretAccountConfig,
    store: &FileArkretCryptoStore,
    service: &ArkretHttpClient,
) -> Result<
    arkret::VerifiedSubmission<
        arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody,
    >,
    String,
> {
    let mut stage = "verify_original";
    let result = async {
        let verified = verify_runtime_publication(request, account)?;
        let arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody::Event(
            submission,
        ) = verified.wire()
        else {
            anyhow::bail!("Agent reply queue requires a MessageCreate");
        };
        let event = &submission.event;
        stage = "runtime_binding";
        anyhow::ensure!(
            event.kind == "ak.message.create"
                && queued_message_matches_runtime(event, account, store)?,
            "queued message differs from current runtime or encryption policy"
        );
        let (realm, strand) = queued_message_target(service, event)?;
        if event.scope_ref.realm_id() != Some(&realm) {
            anyhow::ensure!(
                (event.payload.contains_key("encrypted_metadata")
                    && event.payload.contains_key("encrypted_content"))
                    || (event.payload.contains_key("content")
                        && event
                            .payload
                            .get("metadata")
                            .and_then(sidecar_binding_from_metadata_plaintext)
                            .is_some_and(|binding| binding.role
                                == arkret::SidecarExchangeRole::UserFacingResponse)),
                "signed Sidecar reply lacks private exchange metadata"
            );
        }
        stage = "route_session";
        let client = service
            .for_message_route(&event.scope_ref, &realm, &strand)
            .await?;
        stage = "route_authority";
        check_message_route(&client, store, account, &event.scope_ref, &realm, &strand).await?;
        if event.scope_ref.realm_id() != Some(&realm) {
            anyhow::ensure!(
                client.private_reply_is_plaintext(event).await?
                    == event.payload.contains_key("content"),
                "queued private reply protection changed"
            );
        }
        anyhow::Ok(verified)
    }
    .await;
    result.map_err(|error| {
        // Diagnose retained work using only static stages and registered
        // problem codes. Never expose the signed request or private body.
        let problem = error.chain().find_map(|cause| {
            match cause.downcast_ref::<arkret::http_client::Error>() {
                Some(arkret::http_client::Error::Api { status, error, .. }) => {
                    Some((*status, error))
                }
                _ => None,
            }
        });
        let http_status = problem.as_ref().map_or(0, |(status, _)| *status);
        let wire_code = problem
            .as_ref()
            .and_then(|(_, problem)| problem.error_code())
            .map(|code| code.as_str())
            .unwrap_or("none");
        let reason_code = problem
            .as_ref()
            .and_then(|(_, problem)| problem.extensions.get("reason_code"))
            .and_then(serde_json::Value::as_str)
            .filter(|code| arkret::ReasonCode::is_registered(code))
            .unwrap_or("none");
        warn!(
            stage,
            http_status, wire_code, reason_code, "arkret: queued reply publication deferred"
        );
        error.to_string()
    })
}

async fn refresh_queued_replies(
    outbound: &OutboundEngine<garth::FileStore, garth::SystemClock>,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
    service: &ArkretHttpClient,
) -> anyhow::Result<()> {
    let observation = service.participation_observation()?;
    for item in outbound.snapshot().await?.items {
        let event = item.submission.primary_event();
        match item.status {
            garth::SendQueueStatus::AwaitingConfirmation => {
                // A withheld or unavailable read leaves the original unknown.
                // Each other Chat can still advance independently.
                let result = async {
                    let client = service.for_stream(&event.stream_ref()?).await?;
                    let proof = garth::own_station_results::read_window_dependency_by_event_id(
                        client.own_station()?,
                        &event.event_id,
                    )
                    .await?;
                    outbound
                        .store()
                        .mutate_outbound(move |queue| {
                            queue.confirm_existing_event(&proof, arkret_canonical::Timestamp::now())
                        })
                        .await?;
                    anyhow::Ok(())
                }
                .await;
                if let Err(error) = result {
                    debug!("arkret: previous reply acceptance remains unknown: {error}");
                }
            }
            garth::SendQueueStatus::Queued | garth::SendQueueStatus::Forwarding => {
                let denied = observation.as_ref().and_then(|obs| {
                    let (realm, strand) = queued_message_target(service, event).ok()?;
                    observed_message_selection(
                        account,
                        obs,
                        &realm,
                        &arkret::ScopeRef::Realm {
                            realm_id: realm.clone(),
                        },
                        &strand,
                    )
                }) == Some(false);
                if denied
                    || matches!(
                        queued_message_matches_runtime(event, account, crypto_store),
                        Ok(false)
                    )
                {
                    let id = item.event_id().clone();
                    outbound
                        .store()
                        .mutate_outbound(move |queue| {
                            queue.stop_revoked(&id, arkret_canonical::Timestamp::now());
                            Ok(())
                        })
                        .await?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

async fn drain_pending_account_outbound(
    provider: &ArkretAgentSessionProvider,
    account_store: &garth::FileStore,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
) {
    let outbound = OutboundEngine::new(account_store.clone(), garth::SystemClock)
        .with_readback_on_uncertainty();
    let options = arkret::http_client::ClientRequestOptions::default();
    loop {
        let current = async {
            let client = ArkretHttpClient::from_provider(provider, crypto_store).await?;
            refresh_queued_replies(&outbound, account, crypto_store, &client).await?;
            anyhow::Ok(client)
        }
        .await;
        let client = match current {
            Ok(client) => client,
            Err(error) => {
                warn!(channel_id = %channel.id, account_id = %account.id,
                "arkret: durable outbound observation unavailable: {error}");
                return;
            }
        };
        let authority = garth::AuthorityClient::new(client.clone());
        match outbound
            .submit_next(&authority, &options, |request| {
                check_queued_publication(request, account, crypto_store, &client)
            })
            .await
        {
            Ok(OutboundEngineOutcome::Committed { .. }) => {
                debug!(channel_id = %channel.id, account_id = %account.id,
                    "arkret: durable producer submission committed");
            }
            Ok(OutboundEngineOutcome::Rejected { .. } | OutboundEngineOutcome::Failed { .. }) => {
                warn!(channel_id = %channel.id, account_id = %account.id,
                    "arkret: durable producer submission reached a refusal");
            }
            Ok(OutboundEngineOutcome::Idle | OutboundEngineOutcome::Retry { .. }) => return,
            Err(error) => {
                warn!(channel_id = %channel.id, account_id = %account.id,
                    "arkret: durable outbound worker deferred: {error}");
                return;
            }
        }
    }
}

/// Drain crash-safe deliveries committed atomically with the account cursor.
/// A process exit before `ack` leaves the batch pending for the next listener.
#[allow(clippy::too_many_arguments)]
async fn process_durable_account_inbox(
    provider: &ArkretAgentSessionProvider,
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) {
    let mut blocked_scopes = BTreeSet::new();
    loop {
        let deliveries = match account_store.ready_inbox_heads(
            arkret_canonical::Timestamp::now().as_millisecond(),
            &blocked_scopes,
            32,
        ) {
            Ok(deliveries) => deliveries,
            Err(error) => {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    "arkret: failed to read durable account inbox: {error}"
                );
                return;
            }
        };
        if deliveries.is_empty() {
            return;
        }
        for delivery in deliveries {
            let inbound_mode = account_inbound_mode(&delivery.payload);
            if inbound_mode == AccountInboundMode::Baseline {
                info!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    delivery_id = delivery.id.get(),
                    events = delivery.payload.len(),
                    "arkret: processing initial account catch-up as a history baseline"
                );
            }
            let mut processing_error = None;
            for event in delivery.payload {
                if let Err(error) = handle_account_client_event(
                    provider,
                    client,
                    event,
                    inbound_mode,
                    channel,
                    account,
                    account_store,
                    crypto_store,
                    gateway_channel,
                    session_store,
                )
                .await
                {
                    processing_error = Some(error);
                    break;
                }
            }
            let processing = processing_error.map_or(Ok(()), Err);
            match settle_account_delivery(account_store, delivery.id, delivery.attempts, processing)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    blocked_scopes.insert(delivery.scope.clone());
                }
                Err(error) => {
                    warn!(channel_id = %channel.id, account_id = %account.id,
                        "arkret: failed to persist durable account delivery outcome: {error:#}");
                    return;
                }
            }
        }
    }
}

/// A failed dependency retains original delivery bytes and cursor over restart.
/// Only complete successful processing crosses the durable acknowledgement.
async fn settle_account_delivery(
    store: &garth::FileStore,
    id: garth::DeliveryId,
    attempts: u32,
    processing: anyhow::Result<()>,
) -> anyhow::Result<bool> {
    if let Err(error) = processing {
        let delay_secs = 1_u64.checked_shl(attempts.min(6)).unwrap_or(60).min(60);
        let next_at =
            arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_secs(delay_secs as i64);
        anyhow::ensure!(
            store
                .retry(
                    id,
                    Some(next_at.as_millisecond()),
                    garth::DeliveryErrorClass::Processing,
                    format!("{error:#}")
                )
                .await?,
            "failed delivery disappeared before retry persistence"
        );
        return Ok(false);
    }
    anyhow::ensure!(
        store.ack(id).await?,
        "successful delivery disappeared before acknowledgement"
    );
    Ok(true)
}

async fn handle_account_client_event(
    provider: &ArkretAgentSessionProvider,
    client: &ArkretHttpClient,
    event: ClientEvent,
    inbound_mode: AccountInboundMode,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> anyhow::Result<()> {
    match event {
        ClientEvent::AccountUpdates(updates) => {
            handle_sync_updates_for_account(
                client,
                updates,
                channel,
                account,
                account_store,
                crypto_store,
            )
            .await?;
        }
        ClientEvent::RealmProjection {
            realm_id, value, ..
        } => {
            if let Err(error) = crypto_store.record_station_mls_currents(&value) {
                warn!(channel_id = %channel.id, realm_id = %realm_id,
                    "arkret: Station MLS current result was not retained: {error:#}");
            }
        }
        ClientEvent::Committed(delta) => {
            let Some(event) = delta.event().cloned() else {
                return Ok(());
            };
            let content = client.for_stream(delta.stream_ref()).await?;
            let client = &content;
            if event_declares_direct_conversation_realm(&event) {
                crypto_store.upsert_realm_policy(ArkretRealmCryptoPolicy {
                    realm_id: delta.stream_ref().require_realm_id()?.to_string(),
                    content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                    encryption_profile: Some("mls_rfc9420".to_owned()),
                    mls_group_id: None,
                    source: "accepted_realm_create_direct_conversation".to_owned(),
                    updated_at: arkret_canonical::Timestamp::now(),
                })?;
            }
            crypto_store.record_committed_direct_conversation_binding(&delta)?;
            let accepted_ref = delta.committed_ref();
            let accepted_view = arkret::CommittedEventFullView {
                event: event.clone(),
                commit: delta.commit().clone(),
            };
            // Keep the Garth-verified Event and signed StreamCommit together.
            // A missing historical dependency must retry this durable delivery.
            apply_account_accepted_mls_commit(client, crypto_store, &accepted_view, account)
                .await?;
            if delta.stream_ref().realm_id() != Some(client.content_project()?)
                && matches!(
                    event.kind,
                    arkret::EventKind::SidecarAudienceConfirm | arkret::EventKind::MlsGenesis
                )
                && event.actor_id.as_account_id() == Some(&account.controller_account_id)
            {
                SidecarExchangeStore::for_account(
                    &gateway_channel.config().savfox_home,
                    &channel.id,
                    &account.id,
                )
                .supersede_requests_before(&account.controller_account_id, &accepted_ref)?;
            }
            let causal_after_event_ids = event
                .semantic_refs
                .iter()
                .filter(|reference| reference.role == "after" && reference.critical)
                .filter_map(|reference| arkret::EventId::new(reference.id.clone()).ok())
                .collect::<Vec<_>>();
            let mut parsed = parse_committed_event_for_account(&delta, account);
            if delta.stream_ref().realm_id() != Some(client.content_project()?) {
                // Unbound private plaintext never enters shared dispatch.
                parsed.events.clear();
            }
            // This port receives Garth's verified continuous Commit delivery.
            // Retain its exact coordinates for both shared and private AEAD;
            // raw Event backfill never reaches this assignment.
            for skipped in &mut parsed.skipped {
                if skipped.encrypted_payload.is_none()
                    && skipped.encrypted_metadata_payload.is_none()
                    && !matches!(
                        skipped.reason,
                        ArkretInboundSkipReason::PlaintextSidecar
                            | ArkretInboundSkipReason::SidecarExchangeControl
                    )
                {
                    continue;
                }
                anyhow::ensure!(
                    skipped.event_id.as_deref() == Some(accepted_ref.event_id.as_str()),
                    "native parser changed the accepted Event identity"
                );
                skipped.accepted_ref = Some(accepted_ref.clone());
                skipped.accepted_view = Some(accepted_view.clone());
                skipped.causal_after_event_ids = causal_after_event_ids.clone();
            }
            if let Some(realm) = delta.stream_ref().realm_id()
                && (crypto_store
                    .direct_conversation_binding_event_ref(realm.as_str())?
                    .is_some()
                    || crypto_store
                        .load()?
                        .realm_policies
                        .get(realm.as_str())
                        .is_some_and(|policy| {
                            policy.source == "accepted_realm_create_direct_conversation"
                        }))
            {
                for event in &mut parsed.events {
                    event.chat_type = Some("dm".to_owned());
                }
            }
            observe_inbound_boundary(channel, account, "verified_receive");
            handle_parsed_account_events(
                provider,
                client,
                parsed,
                inbound_mode,
                channel,
                account,
                account_store,
                crypto_store,
                gateway_channel,
                session_store,
            )
            .await?;
        }
        ClientEvent::Message(_) => {}
        ClientEvent::ToDevice(_) => {}
        other => {
            debug!(
                "arkret: account '{}/{}' ignored non-account subscription event: {:?}",
                channel.id, account.id, other
            );
        }
    }
    Ok(())
}

fn account_cursor_service_id(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> Option<String> {
    channel
        .service_id
        .clone()
        .or_else(|| Some(account.actor_account_id.station_id.to_string()))
}

fn account_subscription_service_id(
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> anyhow::Result<Option<DidCoreId>> {
    account_cursor_service_id(channel, account)
        .map(|value| {
            DidCoreId::new(value.clone())
                .map_err(|err| anyhow::anyhow!("invalid Arkret service DID '{value}': {err}"))
        })
        .transpose()
}

async fn run_account_key_lifecycle_maintenance(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    reason: &'static str,
) {
    if let Err(error) = crypto_store
        .expire_history_requests(arkret_canonical::Timestamp::now())
        .await
    {
        warn!(channel_id = %channel.id, account_id = %account.id, "arkret: history request expiry deferred: {error}");
        return;
    }
    publish_account_mls_key_packages(client, channel, account, crypto_store).await;
    drain_account_device_messages(
        client,
        channel,
        account,
        account_store,
        crypto_store,
        reason,
    )
    .await;
    consume_pending_mls_welcomes(client, channel, account, crypto_store).await;
}

async fn consume_pending_mls_welcomes(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
) {
    let pending = match crypto_store.pending_mls_welcome_consume_bindings() {
        Ok(pending) => pending,
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: failed to load pending MLS Welcome consume bindings: {err:#}"
            );
            return;
        }
    };
    consume_account_mls_key_packages(client, channel, account, crypto_store, &pending).await;
}

async fn publish_account_mls_key_packages(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
) {
    if !account.has_requested_scope(KEYPACKAGES_UPLOAD_SCOPE) {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            scope = KEYPACKAGES_UPLOAD_SCOPE,
            "arkret: cannot publish MLS KeyPackages without requested standard scope"
        );
        return;
    }
    let principal = match DidCoreId::new(account.principal_id.clone()) {
        Ok(principal) => principal,
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: invalid principal id for MLS KeyPackage upload: {err}"
            );
            return;
        }
    };
    let mut records = Vec::with_capacity(1);
    let Some(key_ref) = account.key_ref.as_ref() else {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: Agent MLS KeyPackage upload requires the authorized runtime key"
        );
        return;
    };
    let Some(verification_method) = account.verification_method.as_deref() else {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: Agent MLS KeyPackage upload requires the authorized verification method"
        );
        return;
    };
    let Some(authorized_event_ref) = account.authorized_event_ref.as_deref() else {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: Agent MLS KeyPackage upload requires the current authorize Event"
        );
        return;
    };
    let checked = async {
        let home = crypto_store.home();
        let station = verify_agent_target(home, channel, account, false).await?;
        let (target, approved) = account.runtime_deliveries(&channel.base_url)?;
        let key = savfox_channels::arkret::runtime_verifying_key_bytes(key_ref)?;
        let pins = savfox_channels::arkret::runtime_owner_pins(home, &target.controller_account_id)
            .await?;
        let view = client
            .inner()
            .verified_agent_runtime_self(
                &station,
                &target,
                &approved,
                &key,
                &account.requested_scope,
                &pins,
            )
            .await?;
        savfox_channels::arkret::advance_runtime_owner_pins(
            home,
            &target.controller_account_id,
            pins,
            view.clone(),
        )
        .await?;
        Ok::<_, anyhow::Error>(
            crypto_store.with_runtime_endpoint(view.endpoint_auth_bundles[0].clone()),
        )
    }
    .await;
    let bound = match checked {
        Ok(store) => store,
        Err(error) => {
            warn!(account_id=%account.id,"arkret: KeyPackage authorization unavailable: {error:#}");
            return;
        }
    };
    let crypto_store = &bound;
    match crypto_store.ensure_agent_mls_key_package(
        &account.actor_account_id,
        key_ref,
        verification_method,
        authorized_event_ref,
    ) {
        Ok(record) => records.push(record),
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: failed to ensure local MLS KeyPackage: {err:#}"
            );
            return;
        }
    }

    let deficit = match crypto_store
        .mls_key_package_maintenance_deficit(&records[0].endpoint, KEYPACKAGE_MIN_AVAILABLE)
    {
        Ok(deficit) => deficit,
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: failed to inspect local MLS KeyPackage inventory: {err:#}"
            );
            return;
        }
    };
    if deficit > 0 {
        match crypto_store.create_fresh_agent_mls_key_packages(
            &account.actor_account_id,
            deficit,
            key_ref,
            verification_method,
            authorized_event_ref,
        ) {
            Ok(fresh) => records.extend(fresh),
            Err(err) => {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    deficit,
                    "arkret: failed to replenish local MLS KeyPackage pool: {err:#}"
                );
                return;
            }
        }
    }
    let records = match crypto_store.pending_key_package_uploads(&records[0].endpoint) {
        Ok(records) if records.is_empty() => return,
        Ok(records) => records,
        Err(error) => {
            warn!(channel_id = %channel.id, account_id = %account.id, "arkret: pending KeyPackage uploads unavailable: {error:#}");
            return;
        }
    };
    upload_account_mls_key_packages(
        client,
        channel,
        account,
        principal,
        &records,
        crypto_store,
        key_ref,
        verification_method,
        authorized_event_ref,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn upload_account_mls_key_packages(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    principal: DidCoreId,
    records: &[MlsKeyPackageRecord],
    crypto_store: &FileArkretCryptoStore,
    key_ref: &ArkretKeyRef,
    verification_method: &str,
    authorized_event_ref: &str,
) {
    let Ok(entry) = crypto_store.runtime_endpoint() else {
        warn!("arkret: missing authenticated runtime bundle for MLS upload");
        return;
    };
    let request = match build_signed_keypackage_upload_request(
        entry,
        arkret::ActorId::account(account.actor_account_id.clone()),
        principal,
        records,
        key_ref,
        verification_method,
        authorized_event_ref,
    ) {
        Ok(request) => request,
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: failed to build canonical MLS KeyPackage upload request: {err:#}"
            );
            return;
        }
    };

    match client.inner().keypackages_upload(&request).await {
        Ok(outcome) => {
            let accepted_refs = outcome
                .keypackage_refs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            if let Err(error) = crypto_store.confirm_key_package_uploads(&accepted_refs) {
                warn!(channel_id = %channel.id, account_id = %account.id, "arkret: upload receipt persistence failed: {error:#}");
                return;
            }
            if !outcome.rejections.is_empty() {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    accepted_count = outcome.accepted_count,
                    rejected = ?outcome.rejections,
                    "arkret: MLS KeyPackage upload returned rejected entries"
                );
            } else {
                debug!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    accepted_count = outcome.accepted_count,
                    refs = outcome.keypackage_refs.len(),
                    "arkret: published MLS KeyPackages"
                );
            }
        }
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                "arkret: MLS KeyPackage upload failed: {err}"
            );
        }
    }
}

fn consume_outcome_acknowledges_binding(
    outcome: &KeyPackagesConsumeResponseBody,
    request: &arkret::RecipientMlsDurableReceipt,
) -> bool {
    let Ok(receipt) = outcome.consume_receipt.reconstruct(request.clone()) else {
        return false;
    };
    let key = &outcome.consume_signing_key;
    if key.verification_method.as_str() != receipt.signature.kid.as_str() {
        return false;
    }
    let Ok(did) = arkret::verification_method_did(key.verification_method.as_str()) else {
        return false;
    };
    let Ok(bytes) = arkret::canonical::base64url_decode(key.public_key_base64url.as_str()) else {
        return false;
    };
    let Ok(transcript) = receipt.canonical_signing_bytes() else {
        return false;
    };
    bytes.len() == 32
        && arkret::project_did_to_core_id(&did).is_ok_and(|station| station == request.recipient_id)
        && arkret::signatures::verify_detached_ed25519_signature(
            &arkret::signatures::PublicKeyMaterial::Ed25519Raw { bytes },
            &transcript,
            receipt.signature.signature.as_str(),
        )
}

/// Outcome of an explicit Agent runtime unbind, surfaced to the RPC caller.
pub(crate) struct ArkretUnbindReport {
    pub principal_id: String,
    pub device_id: String,
    pub listeners_stopped: usize,
}

/// Explicitly unbind the Agent currently bound to this channel/account.
///
/// Stop the listener and purge local Agent key, MLS and subscribe state. The
/// controller's accepted key replacement fences the old remote KeyPackage
/// pool; the revoke endpoint is device-only and cannot carry an Agent signer.
/// The caller clears the persisted channel binding afterward.
pub(crate) async fn unbind_arkret_account(
    savfox_home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> anyhow::Result<ArkretUnbindReport> {
    let listeners_stopped = stop_arkret_account_listeners(&channel.id);

    let crypto_store = FileArkretCryptoStore::for_account(savfox_home, &channel.id, &account.id);

    let key_ref = account
        .key_ref
        .as_ref()
        .context("Agent unbind requires the authorized runtime key reference")?;
    FileArkretCryptoStore::recovery_key_store(savfox_home, key_ref)?
        .delete_recovery_recipient()
        .context("delete retired Agent recovery recipient from the platform credential vault")?;
    savfox_channels::arkret::delete_ed25519_key_ref_from_keyring(key_ref)
        .context("delete retired Agent runtime key from the platform credential vault")?;

    if let Err(err) = crypto_store.delete_persisted() {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: unbind failed to delete Agent crypto state: {err}"
        );
    }
    if let Err(err) =
        savfox_channels::arkret::delete_account_store(savfox_home, &channel.id, &account.id)
    {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: unbind failed to delete Agent account state: {err}"
        );
    }
    if let Err(err) = savfox_channels::arkret::delete_verified_runtime_scope(
        savfox_home,
        &channel.id,
        &account.id,
    )
    .await
    {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: unbind failed to delete verified runtime scope: {err:#}"
        );
    }

    forget_arkret_account_runtime(&channel.id, &account.id);

    info!(
        channel_id = %channel.id,
        account_id = %account.id,
        principal_id = %account.principal_id,
        listeners_stopped,
        "arkret: unbound Agent runtime; local state purged"
    );

    Ok(ArkretUnbindReport {
        principal_id: account.principal_id.clone(),
        device_id: account.device_id.clone(),
        listeners_stopped,
    })
}

fn build_signed_keypackage_upload_request(
    entry: &arkret_wire::EndpointAuthBundleEntry,
    actor_id: arkret::ActorId,
    principal_id: DidCoreId,
    records: &[MlsKeyPackageRecord],
    key_ref: &ArkretKeyRef,
    verification_method: &str,
    authorized_event_ref: &str,
) -> anyhow::Result<KeyPackagesUploadRequestBody> {
    let first = records
        .first()
        .context("KeyPackage upload batch is empty")?;
    anyhow::ensure!(
        first.actor_id == actor_id
            && actor_id.signing_principal_id() == Some(&principal_id)
            && records
                .iter()
                .all(|record| { record.actor_id == actor_id && record.endpoint == first.endpoint }),
        "KeyPackage upload batch mixes ActorIds or endpoints"
    );
    anyhow::ensure!(
        matches!(&first.endpoint, arkret::MlsEndpointIdentity::AgentRuntime {
            agent_id, verification_method: method, agent_key_authorize_event_id
        } if agent_id == &principal_id
            && method.as_str() == verification_method
            && agent_key_authorize_event_id.as_str() == authorized_event_ref),
        "KeyPackage upload batch differs from the authorized Agent endpoint"
    );
    let key_packages = records
        .iter()
        .map(arkret::mls_key_package_record_upload_entry)
        .collect::<Result<Vec<_>, _>>()
        .map_err(anyhow::Error::msg)
        .context("project canonical MLS KeyPackage upload entries")?;
    for record in records {
        let bytes = arkret::base64url_decode(&record.keypackage)?;
        let leaf = arkret::mls::author_leaf_from_key_package_bytes(&bytes, 0)?;
        let key = savfox_channels::arkret::runtime_verifying_key_bytes(key_ref)?;
        anyhow::ensure!(
            leaf.signature_key.as_slice() == key.as_slice()
                && arkret::mls::endpoint_auth_bundle_id_from_key_package_bytes(&bytes)?.as_ref()
                    == Some(&entry.endpoint_auth_bundle_id),
            "KeyPackage does not belong to the verified runtime key and user chain"
        );
    }
    let upload = KeyPackagesUploadRequestBody {
        endpoint_auth_bundles: vec![entry.clone()],
        actor_id,
        device_id: None,
        agent_verification_method: Some(
            arkret::DidUrl::new(verification_method.to_owned()).map_err(anyhow::Error::msg)?,
        ),
        agent_key_authorize_event_id: Some(EventId::new(authorized_event_ref.to_owned())?),
        keypackages: key_packages,
        expires_at: None,
        strand_id: None,
        mls_group_id: None,
    };
    upload.validate_shape().map_err(anyhow::Error::msg)?;
    Ok(upload)
}

async fn recipient_page_with_content_session(
    service: &ArkretHttpClient,
    cursor: Option<&str>,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
) -> anyhow::Result<(ArkretHttpClient, arkret::DeviceMessagesGetResponseBody)> {
    let current = service.current().await?;
    let service = &current;
    // The queue and ACK are cumulative, while a content grant names one
    // resource. Never read a mixed-resource page or skip a blocked queue head.
    let refusal = match service
        .inner()
        .receive_device_messages(cursor, Some(1))
        .await
    {
        Ok(page) => return Ok((service.clone(), page)),
        Err(error) => error,
    };
    if !matches!(&refusal, arkret::http_client::Error::Api { status: 403, error, .. } if error.code() == "capability_denied")
    {
        return Err(refusal.into());
    }
    let mut cached = service
        .cached_content_realms()?
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    for realm in crypto_store.presence_ready_realm_ids()? {
        cached.insert(RealmId::new(realm)?);
    }
    let cached = cached.into_iter().collect::<Vec<_>>();
    for realm in &cached {
        let Ok(content) = service.for_realm(realm).await else {
            continue;
        };
        if let Ok(page) = content
            .inner()
            .receive_device_messages(cursor, Some(1))
            .await
        {
            return Ok((content, page));
        }
    }
    for realm in service
        .content_realm_candidates(&account.controller_account_id)
        .await?
        .into_iter()
        .filter(|realm| !cached.contains(realm))
    {
        let Ok(content) = service.for_realm(&realm).await else {
            continue;
        };
        if let Ok(page) = content
            .inner()
            .receive_device_messages(cursor, Some(1))
            .await
        {
            return Ok((content, page));
        }
    }
    Err(refusal.into())
}

async fn drain_account_device_messages_from_cursor(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    initial_cursor: Option<String>,
    reason: &'static str,
) {
    if !account.has_requested_scope(DEVICE_MESSAGES_LIST_SCOPE) {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            scope = DEVICE_MESSAGES_LIST_SCOPE,
            reason,
            "arkret: cannot pull standard device messages without requested scope"
        );
        return;
    }
    let mut cursor = if let Some(cursor) = initial_cursor {
        Some(cursor)
    } else {
        let scope = receive::delivery_scope(channel, account);
        match scope {
            Ok(scope) => match account_store.load(scope).await {
                Ok(cursor) => cursor,
                Err(err) => {
                    warn!(
                        channel_id = %channel.id,
                        account_id = %account.id,
                        reason,
                        "arkret: failed to load device-message cursor: {err}"
                    );
                    None
                }
            },
            Err(err) => {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    reason,
                    "arkret: invalid device-message cursor scope: {err}"
                );
                None
            }
        }
    };

    // The ACK is cumulative. Once a delivery is pending, later deliveries
    // may be processed but neither their ACK nor scan cursor can cross it.
    let mut contiguous_complete = true;
    for page in 0..DEVICE_MESSAGES_PULL_MAX_PAGES {
        let (page_client, outcome) = match recipient_page_with_content_session(
            client,
            cursor.as_deref(),
            account,
            crypto_store,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    reason,
                    "arkret: standard device_messages pull failed: {err}"
                );
                return;
            }
        };
        let client = &page_client;

        for delivery in &outcome.deliveries {
            match delivery {
                arkret::RecipientDelivery::DeviceMessage { .. } => {
                    warn!(channel_id = %channel.id, account_id = %account.id,
                        "arkret: Agent DeviceMessage handler is unavailable; retaining the recipient queue without ACK");
                    contiguous_complete = false;
                }
                arkret::RecipientDelivery::MlsWelcome { mls_welcome } => {
                    match governance::admit_owned_agent_welcome_delivery(
                        client,
                        crypto_store,
                        mls_welcome,
                        account,
                    )
                    .await
                    {
                        Ok((admitted, accepted)) => {
                            if let Err(error) = receive::seed_welcome_checkpoint(
                                client,
                                channel,
                                account,
                                account_store,
                                mls_welcome,
                                &accepted,
                            )
                            .await
                            {
                                warn!(channel_id = %channel.id, account_id = %account.id,
                                    "arkret: Welcome stream checkpoint pending; retaining queue: {error:#}");
                                contiguous_complete = false;
                                continue;
                            }
                            debug!(
                            channel_id = %channel.id,
                            account_id = %account.id,
                            welcome_id = %mls_welcome.welcome_id,
                            admitted,
                            "arkret: accepted MLS Welcome delivery is durable"
                            );
                        }
                        Err(error) => {
                            warn!(
                                channel_id = %channel.id,
                                account_id = %account.id,
                                reason,
                                welcome_id = %mls_welcome.welcome_id,
                                "arkret: MLS Welcome admission pending; preserving the queue: {error:#}"
                            );
                            contiguous_complete = false;
                        }
                    }
                }
            }
        }
        if outcome.lost == Some(true) {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                reason,
                page,
                "arkret: device_messages reported cursor loss; clearing local cursor without ack"
            );
            let clear = receive::delivery_scope(channel, account);
            if let Err(err) = match clear {
                Ok(scope) => account_store
                    .clear(scope)
                    .await
                    .map_err(anyhow::Error::from),
                Err(err) => Err(err),
            } {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    "arkret: failed to clear lost device-message cursor: {err}"
                );
            }
            return;
        }
        if !outcome.deliveries.is_empty() && outcome.acknowledgement_token.is_none() {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                reason,
                "arkret: device_messages returned messages without acknowledgement_token; leaving cursor unchanged"
            );
            return;
        }
        if contiguous_complete
            && let Some(acknowledgement_token) = outcome.acknowledgement_token.as_deref()
            && !ack_account_device_messages(client, channel, account, acknowledgement_token, reason)
                .await
        {
            return;
        }
        if outcome.has_more
            && outcome
                .next_cursor
                .as_ref()
                .is_none_or(|next| next.is_empty() || Some(next) == cursor.as_ref())
        {
            warn!(channel_id = %channel.id, account_id = %account.id, reason, page,
                "arkret: device message page has no advancing cursor");
            return;
        }
        if let Some(next_cursor) = outcome.next_cursor {
            if contiguous_complete {
                let save = receive::delivery_scope(channel, account);
                if let Err(err) = match save {
                    Ok(scope) => account_store
                        .save(scope, next_cursor.clone())
                        .await
                        .map_err(anyhow::Error::from),
                    Err(err) => Err(err),
                } {
                    warn!(
                        channel_id = %channel.id,
                        account_id = %account.id,
                        reason,
                        "arkret: failed to persist device-message cursor: {err}"
                    );
                    return;
                }
            }
            cursor = Some(next_cursor);
        }
        if !outcome.has_more {
            return;
        }
    }
    warn!(
        channel_id = %channel.id,
        account_id = %account.id,
        reason,
        max_pages = DEVICE_MESSAGES_PULL_MAX_PAGES,
        "arkret: stopped device_messages pull after page cap"
    );
}

async fn ack_account_device_messages(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    acknowledgement_token: &str,
    reason: &'static str,
) -> bool {
    if !account.has_requested_scope(DEVICE_MESSAGES_ACK_SCOPE) {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            scope = DEVICE_MESSAGES_ACK_SCOPE,
            reason,
            "arkret: cannot ack standard device messages without requested scope"
        );
        return false;
    }
    let request = DeviceMessagesAcknowledgementRequestBody {
        acknowledgement_token: acknowledgement_token.to_owned(),
    };
    match client.inner().ack_device_messages(&request).await {
        Ok(outcome) => {
            debug!(
                channel_id = %channel.id,
                account_id = %account.id,
                reason,
                pruned_count = outcome.pruned_count,
                "arkret: acknowledged standard device messages"
            );
            true
        }
        Err(err) => {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                reason,
                "arkret: device_messages ack failed: {err}"
            );
            false
        }
    }
}

async fn consume_account_mls_key_packages(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    crypto_store: &FileArkretCryptoStore,
    bindings: &[ArkretMlsWelcomeConsumeBinding],
) {
    if bindings.is_empty() {
        return;
    }
    if !account.has_requested_scope(KEYPACKAGES_CONSUME_SCOPE) {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            scope = KEYPACKAGES_CONSUME_SCOPE,
            count = bindings.len(),
            "arkret: cannot consume MLS KeyPackages without requested standard scope"
        );
        return;
    }
    let Some(key_ref) = account.key_ref.as_ref() else {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: Agent MLS KeyPackage consume requires the authorized runtime key"
        );
        return;
    };
    let Some(verification_method) = account.verification_method.as_deref() else {
        warn!(
            channel_id = %channel.id,
            account_id = %account.id,
            "arkret: Agent MLS KeyPackage consume requires the authorized verification method"
        );
        return;
    };

    let mut consumed_any = false;
    for binding in bindings {
        // The signed receipt follows durable Welcome processing. Consuming it
        // completes the founding phase; waiting for a binding here deadlocks
        // because the Station requires this consumption before accepting one.
        let Some(recipient_durable_receipt) = binding.recipient_durable_receipt.clone() else {
            warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                keypackage_ref = %binding.keypackage_ref,
                "arkret: deferring MLS KeyPackage consume until recipient durable receipt is available"
            );
            continue;
        };
        let request = recipient_durable_receipt;
        if request.recipient_id != account.actor_account_id.station_id
            || request.claim_id.as_str() != binding.claim_id
            || request.keypackage_ref.as_str() != binding.keypackage_ref
            || verify_keypackages_consume_request(key_ref, verification_method, &request).is_err()
        {
            warn!(channel_id = %channel.id, account_id = %account.id, "arkret: invalid or mismatched durable MLS receipt");
            continue;
        }
        match client.inner().keypackages_consume(&request).await {
            Ok(outcome) if consume_outcome_acknowledges_binding(&outcome, &request) => {
                consumed_any = true;
                if let Err(err) =
                    crypto_store.mark_mls_key_package_consumed(&binding.keypackage_ref)
                {
                    warn!(
                        channel_id = %channel.id,
                        account_id = %account.id,
                        keypackage_ref = %binding.keypackage_ref,
                        "arkret: failed to mark local MLS KeyPackage consumed after server ack: {err:#}"
                    );
                }
                // Keep the exact durable receipt for replay. The confirmed
                // single-use consumed state removes it from pending work.
                debug!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    keypackage_ref = %binding.keypackage_ref,
                    "arkret: consumed MLS KeyPackage after Welcome decrypt"
                );
            }
            Ok(outcome) => {
                warn!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    keypackage_ref = %binding.keypackage_ref,
                    receipt = ?outcome.consume_receipt,
                    "arkret: MLS KeyPackage consume receipt does not match the pending binding"
                );
            }
            Err(err) => warn!(
                channel_id = %channel.id,
                account_id = %account.id,
                keypackage_ref = %binding.keypackage_ref,
                "arkret: MLS KeyPackage consume failed: {err}"
            ),
        }
    }
    if consumed_any {
        // A successful Welcome consume necessarily reduced the ordinary
        // single-use pool. Replenish during this device-maintenance cycle;
        // the endpoint's private inventory supplies the observed deficit.
        publish_account_mls_key_packages(client, channel, account, crypto_store).await;
    }
}

async fn account_event_seen(
    account_store: &garth::FileStore,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    event_id: &str,
) -> anyhow::Result<bool> {
    let event_id = match arkret::EventId::new(event_id.to_owned()) {
        Ok(event_id) => event_id,
        Err(err) => {
            warn!(
                "arkret: account '{}/{}' rejected invalid event id '{}': {err}",
                channel.id, account.id, event_id
            );
            return Ok(true);
        }
    };
    match account_store.seen(event_id.clone()).await {
        Ok(seen) => Ok(seen),
        Err(err) => Err(anyhow::anyhow!(
            "arkret account '{}/{}' durable event cache read for '{}': {err}",
            channel.id,
            account.id,
            event_id
        )),
    }
}

async fn remember_account_event(
    account_store: &garth::FileStore,
    event_id: &str,
) -> anyhow::Result<()> {
    let event_id = arkret::EventId::new(event_id.to_owned())?;
    account_store.remember(event_id).await?;
    Ok(())
}

async fn handle_sync_updates_for_account(
    client: &ArkretHttpClient,
    updates: garth::AccountUpdateContext,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
) -> anyhow::Result<()> {
    let to_device_lost = updates.to_device_lost;
    let saw_to_device_messages = updates.to_device_ack_token.is_some();
    let to_device_ack_token = updates.to_device_ack_token.clone();
    let to_device_limited = updates.to_device_limited;
    let to_device_next_cursor = updates.to_device_next_cursor.clone();
    // Typed account notifications carry Agent runtime-approval state. They are
    // not Realm events and must not wake the channel's chat agent.
    match account_to_device_ack_plan(
        saw_to_device_messages,
        to_device_lost,
        to_device_ack_token.as_deref(),
        to_device_limited,
        to_device_next_cursor.as_deref(),
    ) {
        AccountToDeviceAckPlan::None => {}
        AccountToDeviceAckPlan::Pull(pull) => {
            if pull.reason == "to_device_lost" {
                warn!(
                    account_id = %account.id,
                    "arkret: account sync reported lost to-device messages; pulling standard device_messages queue"
                );
            }
            drain_account_device_messages_from_cursor(
                client,
                channel,
                account,
                account_store,
                crypto_store,
                pull.initial_cursor,
                pull.reason,
            )
            .await;
        }
        AccountToDeviceAckPlan::Ack {
            acknowledgement_token,
            followup,
        } => {
            if !ack_account_device_messages(
                client,
                channel,
                account,
                acknowledgement_token.as_str(),
                "to_device_sync",
            )
            .await
            {
                drain_account_device_messages(
                    client,
                    channel,
                    account,
                    account_store,
                    crypto_store,
                    "to_device_sync_ack_fallback",
                )
                .await;
                return Ok(());
            }
            if let Some(pull) = followup {
                if pull.initial_cursor.is_none() {
                    warn!(
                        channel_id = %channel.id,
                        account_id = %account.id,
                        "arkret: account subscribe to-device batch was limited without next_cursor; falling back to stored device_messages cursor"
                    );
                }
                drain_account_device_messages_from_cursor(
                    client,
                    channel,
                    account,
                    account_store,
                    crypto_store,
                    pull.initial_cursor,
                    pull.reason,
                )
                .await;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AccountDeviceMessagesPull {
    initial_cursor: Option<String>,
    reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AccountToDeviceAckPlan {
    None,
    Pull(AccountDeviceMessagesPull),
    Ack {
        acknowledgement_token: String,
        followup: Option<AccountDeviceMessagesPull>,
    },
}

fn account_to_device_ack_plan(
    saw_to_device_messages: bool,
    to_device_lost: bool,
    to_device_ack_token: Option<&str>,
    to_device_limited: bool,
    to_device_next_cursor: Option<&str>,
) -> AccountToDeviceAckPlan {
    if to_device_lost {
        return AccountToDeviceAckPlan::Pull(AccountDeviceMessagesPull {
            initial_cursor: None,
            reason: "to_device_lost",
        });
    }
    if !saw_to_device_messages {
        return AccountToDeviceAckPlan::None;
    }
    let Some(acknowledgement_token) = to_device_ack_token else {
        return AccountToDeviceAckPlan::Pull(AccountDeviceMessagesPull {
            initial_cursor: None,
            reason: "to_device_sync_missing_ack_token",
        });
    };
    AccountToDeviceAckPlan::Ack {
        acknowledgement_token: acknowledgement_token.to_owned(),
        followup: to_device_limited.then(|| AccountDeviceMessagesPull {
            initial_cursor: to_device_next_cursor.map(str::to_owned),
            reason: "to_device_sync_limited",
        }),
    }
}

async fn drain_account_device_messages(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    reason: &'static str,
) {
    drain_account_device_messages_from_cursor(
        client,
        channel,
        account,
        account_store,
        crypto_store,
        None,
        reason,
    )
    .await;
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AccountScanCatchupRequest {
    realm_id: arkret::RealmId,
    streams: Vec<arkret::StreamRef>,
}

#[derive(Debug)]
struct AccountScanCatchupOutcome {
    events: Vec<arkret::Event>,
    limited: bool,
    pages: usize,
}

async fn collect_account_scan_catchup<F, Fut>(
    request: AccountScanCatchupRequest,
    mut fetch: F,
) -> anyhow::Result<AccountScanCatchupOutcome>
where
    F: FnMut(arkret::RealmId, arkret::StreamRef, Option<u64>, u16) -> Fut,
    Fut: Future<Output = anyhow::Result<arkret::StreamScanResponseBody>>,
{
    let mut events = Vec::new();
    let mut pages = 0;
    let mut limited = false;

    if request.streams.is_empty() {
        anyhow::bail!("account scan has no visible commit streams");
    }

    for stream_ref in request.streams {
        if stream_ref.realm_id() != Some(&request.realm_id) {
            anyhow::bail!("account scan stream belongs to another Realm");
        }
        let mut after_position = None;
        let mut stream_limited = false;
        for _ in 0..ACCOUNT_SCAN_CATCHUP_MAX_PAGES {
            pages += 1;
            let outcome = fetch(
                request.realm_id.clone(),
                stream_ref.clone(),
                after_position,
                ACCOUNT_SCAN_CATCHUP_LIMIT,
            )
            .await?;
            let last_position = outcome
                .committed_events
                .last()
                .map(|item| item.commit().stream_position);
            for item in outcome.committed_events {
                item.validate_shape()?;
                if item.commit().stream_ref != stream_ref {
                    anyhow::bail!("account scan returned an event from another stream");
                }
                if let arkret::CommittedEventView::Full(full) = item {
                    events.push(full.event);
                }
            }
            stream_limited = outcome.truncated;
            match (outcome.truncated, last_position) {
                (true, Some(position)) => after_position = Some(position),
                (true, None) => anyhow::bail!("truncated account scan did not advance"),
                (false, _) => break,
            }
        }
        limited |= stream_limited;
    }

    Ok(AccountScanCatchupOutcome {
        events,
        limited,
        pages,
    })
}

fn parse_committed_event_for_account(
    delta: &garth::CommittedDelta,
    account: &ArkretAccountConfig,
) -> ArkretInboundParseResult {
    let values = delta
        .event()
        .filter(|event| event.stream_ref().as_ref().ok() == Some(delta.stream_ref()))
        .and_then(|event| serde_json::to_value(event).ok())
        .into_iter()
        .collect::<Vec<_>>();
    parse_event_values_for_account(&values, account)
}

fn parse_backfill_events_for_account(
    realm_id: &arkret::RealmId,
    events: Vec<arkret::Event>,
    account: &ArkretAccountConfig,
) -> ArkretInboundParseResult {
    let event_values = events
        .into_iter()
        .filter(|event| event.realm_id().as_ref() == Some(realm_id))
        .filter_map(|event| serde_json::to_value(event).ok())
        .collect::<Vec<_>>();
    parse_event_values_for_account(&event_values, account)
}

fn event_declares_direct_conversation_realm(event: &arkret::Event) -> bool {
    if event.kind.as_str() != "ak.realm.create" {
        return false;
    }
    let object = event.payload.get("object");
    object
        .and_then(|value| value.get("purpose"))
        .and_then(Value::as_str)
        .is_some_and(|purpose| purpose.eq_ignore_ascii_case("direct_conversation"))
        || object
            .and_then(|value| value.get("schema_refs"))
            .and_then(Value::as_array)
            .is_some_and(|refs| {
                refs.iter()
                    .any(|value| value.as_str() == Some("ak.profile.direct_conversation_realm.v1"))
            })
}

async fn apply_account_accepted_mls_commit(
    client: &ArkretHttpClient,
    crypto_store: &FileArkretCryptoStore,
    accepted: &arkret::CommittedEventFullView,
    account: &ArkretAccountConfig,
) -> anyhow::Result<()> {
    if accepted.event.kind != arkret::EventKind::MlsCommit {
        return Ok(());
    }
    let payload: arkret::MlsCommitPayload = serde_json::from_value(serde_json::Value::Object(
        accepted.event.payload.clone().into_iter().collect(),
    ))?;
    payload.validate()?;
    let scope = &accepted.event.scope_ref;
    anyhow::ensure!(
        payload.governance_binding().effective_scope() == scope,
        "accepted MLS scope differs from Event"
    );
    let (epoch, base_ref) = crypto_store.installed_mls_base(scope)?;
    if epoch == payload.next_epoch() {
        anyhow::ensure!(
            base_ref == accepted.event.event_id,
            "same-epoch accepted MLS Event differs from durable checkpoint"
        );
        crypto_store.verify_installed_mls_base(accepted)?;
        return Ok(());
    }
    // This input is a verified continuous Garth delivery. An already installed
    // earlier row can occur after a durable inbox retry, without undoing state.
    if epoch > payload.next_epoch() {
        return Ok(());
    }
    let (mut predecessor, prefix, continuation) = governance::verified_mls_prefix(
        client,
        accepted,
        &base_ref,
        crypto_store.installed_mls_base_candidate(scope)?,
        crypto_store.mls_replay_continuation(scope, accepted)?,
    )
    .await?;
    for transition in prefix {
        client.own_station()?.check_session()?;
        let roster = governance::accepted_commit_roster(client, &transition, account).await?;
        client.own_station()?.check_session()?;
        crypto_store.install_historical_mls_commit_with_roster(
            &transition,
            &predecessor,
            &roster,
        )?;
        predecessor = transition;
    }
    let (installed_epoch, installed_ref) = crypto_store.installed_mls_base(scope)?;
    client.own_station()?.check_session()?;
    crypto_store.save_mls_replay_continuation(scope, accepted, &installed_ref, continuation)?;
    anyhow::ensure!(
        installed_epoch == payload.next_epoch() && installed_ref == accepted.event.event_id,
        "accepted MLS prefix did not install target"
    );
    Ok(())
}

fn collect_typed_mls_commit_events(
    value: &Value,
    remaining_depth: usize,
    commits: &mut Vec<(arkret::EventId, arkret::MlsCommitPayload)>,
) {
    let Value::Object(object) = value else {
        if remaining_depth > 0
            && let Value::Array(items) = value
        {
            for item in items {
                collect_typed_mls_commit_events(item, remaining_depth - 1, commits);
            }
        }
        return;
    };
    let kind = object.get("kind").and_then(Value::as_str);
    let event_ref = object
        .get("event_id")
        .or_else(|| object.get("eventId"))
        .and_then(Value::as_str)
        .and_then(|event_id| arkret::EventId::new(event_id.to_owned()).ok());
    if kind == Some("ak.mls.commit")
        && let Some(event_ref) = event_ref
        && let Some(payload) = find_typed_mls_commit_payload(value, remaining_depth)
    {
        commits.push((event_ref, payload));
        return;
    }
    if remaining_depth == 0 {
        return;
    }
    for item in object.values() {
        collect_typed_mls_commit_events(item, remaining_depth - 1, commits);
    }
}

fn find_typed_mls_commit_payload(
    value: &Value,
    remaining_depth: usize,
) -> Option<arkret::MlsCommitPayload> {
    if let Ok(payload) = serde_json::from_value::<arkret::MlsCommitPayload>(value.clone()) {
        return Some(payload);
    }
    if remaining_depth == 0 {
        return None;
    }
    match value {
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_typed_mls_commit_payload(item, remaining_depth - 1)),
        Value::Object(object) => object
            .values()
            .find_map(|item| find_typed_mls_commit_payload(item, remaining_depth - 1)),
        _ => None,
    }
}

async fn ensure_realm_content_strategy(
    client: &ArkretHttpClient,
    crypto_store: &FileArkretCryptoStore,
    realm: &arkret::RealmId,
) -> anyhow::Result<()> {
    if !crypto_store.has_content_strategy(realm)? {
        let genesis = garth::own_station_results::read_collaboration_realm_genesis(
            client.own_station()?,
            realm,
        )
        .await
        .inspect_err(|error| {
            warn!(%error, "arkret: content strategy original remains pending");
        })?;
        crypto_store.record_verified_content_strategy(&genesis)?;
    }
    Ok(())
}

async fn handle_parsed_account_events(
    provider: &ArkretAgentSessionProvider,
    client: &ArkretHttpClient,
    parsed: ArkretInboundParseResult,
    inbound_mode: AccountInboundMode,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> anyhow::Result<()> {
    for skipped in parsed.skipped {
        update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
            diagnostic.skipped_events = diagnostic.skipped_events.saturating_add(1);
            diagnostic.last_event_id = skipped.event_id.clone();
            diagnostic.last_realm_id = skipped.realm_id.clone();
        });
        match skipped.reason {
            ArkretInboundSkipReason::EncryptedContent
            | ArkretInboundSkipReason::PlaintextSidecar
            | ArkretInboundSkipReason::SidecarExchangeControl => {
                if matches!(
                    skipped.reason,
                    ArkretInboundSkipReason::PlaintextSidecar
                        | ArkretInboundSkipReason::SidecarExchangeControl
                ) && skipped.accepted_view.is_none()
                {
                    continue;
                }
                if (skipped.encrypted_payload.is_some()
                    || skipped.encrypted_metadata_payload.is_some())
                    && skipped.accepted_ref.is_none()
                {
                    // Raw backfill is neither ratchet input nor durable delivery ACK.
                    continue;
                }
                if let Some(event_id) = skipped.event_id.as_deref()
                    && account_event_seen(account_store, channel, account, event_id).await?
                {
                    crypto_store.clear_unable_to_decrypt(event_id)?;
                    continue;
                }
                let decrypted = try_handle_protected_account_event(
                    provider,
                    client,
                    &skipped,
                    inbound_mode,
                    crypto_store,
                    channel,
                    account,
                    account_store,
                    gateway_channel,
                    session_store,
                )
                .await?;
                if decrypted {
                    if let Some(event_id) = skipped.event_id.as_deref() {
                        remember_account_event(account_store, event_id).await?;
                        crypto_store.clear_unable_to_decrypt(event_id)?;
                    }
                    if inbound_mode.suppresses_agent_dispatch() {
                        update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
                            diagnostic.baselined_events =
                                diagnostic.baselined_events.saturating_add(1);
                        });
                    }
                    continue;
                }
                warn!(
                    account_id = %skipped.account_id,
                    event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
                    realm_id = skipped.realm_id.as_deref().unwrap_or("<unknown>"),
                    "arkret: encrypted account message remains pending; local MLS decryption is not ready"
                );
                anyhow::bail!(
                    "Arkret encrypted Event {} is waiting for verified MLS decryption",
                    skipped.event_id.as_deref().unwrap_or("<unknown>")
                );
            }
            reason => {
                debug!(
                    account_id = %skipped.account_id,
                    event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
                    realm_id = skipped.realm_id.as_deref().unwrap_or("<unknown>"),
                    ?reason,
                    "arkret: account event skipped"
                );
            }
        }
    }
    for event in parsed.events {
        update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
            diagnostic.received_events = diagnostic.received_events.saturating_add(1);
            diagnostic.last_event_id = Some(event.event_id.clone());
            diagnostic.last_realm_id = Some(event.realm_id.clone());
        });
        debug!(
            channel_id = %channel.id,
            account_id = %account.id,
            event_id = %event.event_id,
            realm_id = %event.realm_id,
            sender_did = %event.sender_did,
            mentioned_account_ids = ?event.mentioned_account_ids,
            "arkret: parsed dispatchable account event"
        );
        if account_event_seen(account_store, channel, account, &event.event_id).await? {
            debug!(
                channel_id = %channel.id,
                account_id = %account.id,
                event_id = %event.event_id,
                "arkret: event already acknowledged in durable dedupe store"
            );
            continue;
        }
        if inbound_mode == AccountInboundMode::Trigger {
            hydrate_conversation_before_trigger(
                provider,
                client,
                &event,
                channel,
                account,
                account_store,
                crypto_store,
                gateway_channel,
                session_store,
            )
            .await?;
        }
        let event_id = event.event_id.clone();
        let conversation = event.strand_id.as_ref().map(|strand_id| {
            crate::arkret_delivery::RemoteConversationKey {
                private_exchange: false,
                channel_config_id: channel.id.clone(),
                account_id: account.id.clone(),
                realm_id: event.realm_id.clone(),
                strand_id: strand_id.clone(),
                stream_ref: arkret::StreamRef::from_scope(&event.scope_ref, None)
                    .expect("inbound message has an existing scope"),
            }
        });
        if inbound_mode == AccountInboundMode::Hydrate
            && let Some(conversation) = conversation
        {
            crate::arkret_delivery::ArkretExecutionBindingStore::new(
                &gateway_channel.config().savfox_home,
            )
            .hydrate_event(
                conversation,
                crate::arkret_delivery::RemoteContextEvent {
                    event_id: event.event_id.clone(),
                    sender_did: event.sender_did.clone(),
                    sender_kind: if account.is_own_actor(event.sender_actor_id.as_ref()) {
                        "agent".to_owned()
                    } else {
                        "human".to_owned()
                    },
                    body: event.body.clone(),
                    received_at: arkret_canonical::Timestamp::now(),
                },
            )
            .await?;
        }
        if account.is_own_actor(event.sender_actor_id.as_ref()) {
            if inbound_mode == AccountInboundMode::Trigger {
                let _ = crate::arkret_delivery::ArkretExecutionBindingStore::new(
                    &gateway_channel.config().savfox_home,
                )
                .acknowledge_echo(&event_id)
                .await?;
            }
            remember_account_event(account_store, &event_id).await?;
            continue;
        }
        if inbound_mode.suppresses_agent_dispatch() {
            remember_account_event(account_store, &event_id).await?;
            update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
                diagnostic.baselined_events = diagnostic.baselined_events.saturating_add(1);
            });
            debug!(
                channel_id = %channel.id,
                account_id = %account.id,
                event_id = %event_id,
                "arkret: recorded non-triggering history event without agent dispatch"
            );
            continue;
        }
        dispatch_to_agent(
            provider,
            crypto_store,
            event,
            channel,
            account,
            Arc::clone(gateway_channel),
            Arc::clone(session_store),
        )
        .await?;
        remember_account_event(account_store, &event_id).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn hydrate_conversation_before_trigger(
    provider: &ArkretAgentSessionProvider,
    client: &ArkretHttpClient,
    trigger: &ArkretInboundEvent,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> anyhow::Result<()> {
    let Some(strand_id) = trigger.strand_id.as_ref() else {
        return Ok(());
    };
    let conversation = crate::arkret_delivery::RemoteConversationKey {
        private_exchange: false,
        channel_config_id: channel.id.clone(),
        account_id: account.id.clone(),
        realm_id: trigger.realm_id.clone(),
        strand_id: strand_id.clone(),
        stream_ref: arkret::StreamRef::from_scope(&trigger.scope_ref, None)?,
    };
    let delivery_store = crate::arkret_delivery::ArkretExecutionBindingStore::new(
        &gateway_channel.config().savfox_home,
    );
    let snapshot = delivery_store.remote_snapshot(&conversation).await?;
    if !snapshot.events.is_empty() || snapshot.history_unavailable.is_some() {
        return Ok(());
    }
    if !account.has_requested_scope(ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1) {
        delivery_store
            .mark_history_unavailable(
                conversation,
                "history_unavailable: account lacks ak.self.committed_event.read.scan.v1",
            )
            .await?;
        return Ok(());
    }
    let realm_id = RealmId::new(trigger.realm_id.clone())?;
    let outcome = async {
        let content = client.for_realm(&realm_id).await?;
        let client = &content;
        let snapshot = client
            .inner()
            .realm_state_snapshot_head(&arkret::StreamRef::Realm {
                realm_id: realm_id.clone(),
            })
            .await?;
        let request = AccountScanCatchupRequest {
            realm_id: realm_id.clone(),
            streams: snapshot
                .visible_stream_heads
                .into_iter()
                .map(|head| head.stream_ref)
                .filter(|stream| stream == &conversation.stream_ref)
                .collect(),
        };
        collect_account_scan_catchup(request, |_realm_id, stream_ref, after, limit| async move {
            client
                .inner()
                .scan_commit_stream_tail(stream_ref, after, limit)
                .await
                .map_err(anyhow::Error::from)
        })
        .await
    }
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            delivery_store
                .mark_history_unavailable(
                    conversation,
                    &format!("history_unavailable: committed stream scan failed: {error}"),
                )
                .await?;
            return Ok(());
        }
    };
    if matches!(trigger.scope_ref, arkret::ScopeRef::Realm { .. })
        && !crypto_store.realm_is_direct_conversation(&trigger.realm_id)?
    {
        let content = client.for_realm(&realm_id).await?;
        ensure_realm_content_strategy(&content, crypto_store, &realm_id).await?;
        let original = garth::own_station_results::read_window_dependency_by_event_id(
            content.own_station()?,
            &EventId::new(trigger.event_id.clone())?,
        )
        .await?;
        let full = original.full()?;
        let cut = arkret::CommittedEventRef {
            event_id: full.event.event_id.clone(),
            commit_id: full.commit.commit_id.clone(),
            stream_ref: full.commit.stream_ref.clone(),
            stream_position: full.commit.stream_position,
        };
        content
            .recover_ordinary_history(crypto_store, account, &cut, &outcome.events)
            .await?;
        original.session()?;
    }
    let parsed = parse_backfill_events_for_account(&realm_id, outcome.events, account);
    // Boxing is intentional: hydration reuses the exact signature/decryption
    // pipeline while the `Hydrate` mode prevents this recursive pass from
    // triggering an agent turn or another history query.
    Box::pin(handle_parsed_account_events(
        provider,
        client,
        parsed,
        AccountInboundMode::Hydrate,
        channel,
        account,
        account_store,
        crypto_store,
        gateway_channel,
        session_store,
    ))
    .await
}

async fn agent_interaction_trigger_allowed(
    provider: &ArkretAgentSessionProvider,
    crypto: &FileArkretCryptoStore,
    account: &ArkretAccountConfig,
    scope: &arkret::ScopeRef,
    realm_id: &str,
    sender_actor_id: Option<&arkret::ActorId>,
    has_exchange: bool,
) -> anyhow::Result<bool> {
    let owner = sender_actor_id.and_then(arkret::ActorId::as_account_id)
        == Some(&account.controller_account_id);
    if has_exchange && scope.realm_id().is_some_and(|id| id.as_str() != realm_id) {
        // Only a verified owner request or a verified exchange may dispatch;
        // sibling Agent content remains context unless the exchange authorizes it.
        return Ok(owner || has_exchange);
    }
    if crypto.realm_is_direct_conversation(realm_id)? {
        return Ok(owner);
    }
    let http = ArkretHttpClient::from_provider(provider, crypto).await?;
    let realm = RealmId::new(realm_id.to_owned())?;
    let http = http.for_realm(&realm).await?;
    let mode = match garth::own_station_results::read_own_station_agent_interaction(
        http.own_station()?,
        &realm,
        &account.actor_account_id,
    )
    .await
    .and_then(|response| response.into_value().map_err(garth::Error::from))
    {
        Ok(arkret::exact_current_state::ExactCurrentStateReadResponseBody::Present {
            current_state: arkret::exact_current_state::ExactCurrentState::AgentInteraction(entry),
            ..
        }) => entry.value,
        Err(error) => return Err(error.into()),
        _ => return Ok(false),
    };
    if mode.controller_account_id != account.controller_account_id
        || mode.interaction_mode != arkret::AgentInteractionMode::Public
    {
        return Ok(false);
    }
    if owner {
        return Ok(true);
    }
    // The Agent session cannot substitute for the owner-only selection read.
    // Until the runtime has an authorized current selection and complete ceiling
    // observation, a third-party request must not enter the model or local tools.
    Ok(false)
}

fn inbound_agent_is_mentioned(event: &ArkretInboundEvent, account: &ArkretAccountConfig) -> bool {
    event.sidecar_exchange.is_some()
        || event
            .mentioned_account_ids
            .contains(&account.actor_account_id)
}

async fn dispatch_to_agent(
    provider: &ArkretAgentSessionProvider,
    crypto_store: &FileArkretCryptoStore,
    event: ArkretInboundEvent,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
) -> anyhow::Result<()> {
    observe_inbound_boundary(channel, account, "dispatch_interaction_entered");
    match agent_interaction_trigger_allowed(
        provider,
        crypto_store,
        account,
        &event.scope_ref,
        &event.realm_id,
        event.sender_actor_id.as_ref(),
        event.sidecar_exchange.is_some(),
    )
    .await
    {
        Ok(true) => observe_inbound_boundary(channel, account, "dispatch_interaction_allowed"),
        Ok(false) => {
            observe_inbound_boundary(channel, account, "dispatch_interaction_suppressed");
            return Ok(());
        }
        Err(error) => {
            observe_inbound_boundary(channel, account, "dispatch_interaction_unavailable");
            warn!(account_id = %account.id, "arkret: current interaction gate unavailable; request remains pending: {error:#}");
            return Err(error);
        }
    }
    dispatch_authorized_agent_event(event, channel, account, gateway_channel, session_store).await
}

async fn dispatch_authorized_agent_event(
    event: ArkretInboundEvent,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
) -> anyhow::Result<()> {
    let config_id = channel.id.clone();
    let sender = event.sender_did.clone();
    let realm_id = event.realm_id.clone();
    let strand_id = event.strand_id.clone();
    let thread_id = event.thread_root_id.clone();
    let event_id = event.event_id.clone();
    let is_mentioned = inbound_agent_is_mentioned(&event, account);
    let mentioned_account_ids = event.mentioned_account_ids.clone();
    let sidecar_exchange = event.sidecar_exchange.clone();
    let chat_type = event.chat_type;
    let participant_count = event.participant_count;
    let body = event.body;
    // DIDs carry no external-bot localpart convention, but we can at least mark
    // the account's own DID as SelfBot so the runtime never replies to its own
    // echoed messages.
    let sender_kind = if account.is_own_actor(event.sender_actor_id.as_ref()) {
        runtime::SenderKind::SelfBot
    } else {
        runtime::SenderKind::Human
    };

    // A verified Sidecar exchange request addressed to this principal is an
    // explicit call: mark the runtime as mentioned and thread the exchange
    // identity through `reply_target` so the user-visible reply can carry the
    // `role=user_facing_response` binding (zh/models/sidecar.md §8).
    let reply_target = match (&sidecar_exchange, &strand_id) {
        (Some(context), Some(strand)) => Some(encode_sidecar_reply_target(strand, context)),
        _ => strand_id.clone(),
    };
    let mut start_meta = runtime::StartThreadMeta {
        peer_id: Some(sender.clone()),
        routing_channel_id: Some(serde_json::to_string(&(
            config_id.clone(),
            account.actor_account_id.clone(),
            account.controller_account_id.clone(),
            event.scope_ref.clone(),
        ))?),
        routing_group_id: Some(realm_id.clone()),
        routing_thread_id: strand_id.clone(),
        group_id: (!matches!(chat_type.as_deref(), Some("dm"))).then(|| realm_id.clone()),
        thread_id,
        reply_target,
        account_id: Some(account.id.clone()),
        chat_type,
        saved_channel_config_id: Some(config_id.clone()),
        remote_realm_id: Some(realm_id.clone()),
        remote_strand_id: strand_id.clone(),
        remote_stream_ref: Some(arkret::StreamRef::from_scope(&event.scope_ref, None)?),
        remote_event_id: Some(event_id.clone()),
        remote_agent_did: Some(account.principal_id.clone()),
        // Native exchanges deliver their authenticated request/response pair;
        // public task checkpoints are a separate Realm publication flow.
        delivery_mode: Some(if sidecar_exchange.is_some() {
            "interactive_chat".to_owned()
        } else {
            channel.delivery_mode.clone()
        }),
        sender_kind,
        is_mentioned,
        participant_count,
        ..runtime::StartThreadMeta::default()
    };
    let local_agent_id = runtime::resolve_start_thread_agent(
        &gateway_channel,
        &session_store,
        "arkret",
        &realm_id,
        Some(&sender),
        &start_meta,
    )
    .await;
    start_meta.forced_agent_id = Some(local_agent_id.clone());
    update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
        diagnostic.phase = "dispatching";
        diagnostic.last_event_id = Some(event_id.clone());
        diagnostic.last_realm_id = Some(realm_id.clone());
        diagnostic.last_local_agent_id = Some(local_agent_id.clone());
    });
    info!(
        channel_id = %channel.id,
        account_id = %account.id,
        arkret_principal_id = %account.principal_id,
        event_id = %event_id,
        realm_id = %realm_id,
        local_agent_id = %local_agent_id,
        mentioned_account_ids = ?mentioned_account_ids,
        "arkret: dispatching inbound event to resolved Savfox agent"
    );

    observe_inbound_boundary(channel, account, "dispatch_entered");
    let accepted = runtime::spawn_start_thread_pipeline_with_meta_coordinated(
        gateway_channel,
        session_store,
        "arkret",
        realm_id.clone(),
        body,
        Some(sender.clone()),
        Some(start_meta),
    )
    .await;
    observe_inbound_boundary(
        channel,
        account,
        if accepted {
            "dispatch_accepted"
        } else {
            "dispatch_not_accepted"
        },
    );
    anyhow::ensure!(
        accepted,
        "Arkret inbound task was not accepted by the coordinator"
    );
    update_listener_diagnostic(&channel.id, &account.id, |diagnostic| {
        diagnostic.phase = "subscribing";
        diagnostic.dispatched_events = diagnostic.dispatched_events.saturating_add(1);
    });
    Ok(())
}

async fn try_handle_protected_account_event(
    provider: &ArkretAgentSessionProvider,
    client: &ArkretHttpClient,
    skipped: &ArkretInboundSkippedEvent,
    inbound_mode: AccountInboundMode,
    crypto_store: &FileArkretCryptoStore,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> anyhow::Result<bool> {
    let native_sidecar = if let Some(view) = &skipped.accepted_view {
        let stream = view.event.stream_ref()?;
        let project = client.project_for_stream(&stream).await?;
        if stream.realm_id() == Some(&project) {
            false
        } else {
            let (owner, creation) = client
                .for_realm(&project)
                .await?
                .sidecar_creation(&stream)
                .await?;
            anyhow::ensure!(
                owner == account.controller_account_id && creation.source_realm_id == project,
                "private delivery authority mismatch"
            );
            true
        }
    } else {
        false
    };
    let accepted_private = skipped
        .accepted_view
        .as_ref()
        .filter(|_| native_sidecar)
        .map(|view| &view.event);
    if let Some(event) = accepted_private {
        let reference = skipped
            .accepted_ref
            .as_ref()
            .context("private delivery has no verified Commit")?;
        anyhow::ensure!(
            skipped.event_id.as_deref() == Some(reference.event_id.as_str())
                && event.event_id == reference.event_id
                && event.stream_ref()? == reference.stream_ref
                && skipped
                    .encrypted_payload
                    .iter()
                    .chain(skipped.encrypted_metadata_payload.iter())
                    .all(|payload| &payload.original == event),
            "Sidecar content differs from its verified accepted stream identity"
        );
    } else if matches!(
        skipped.reason,
        ArkretInboundSkipReason::PlaintextSidecar | ArkretInboundSkipReason::SidecarExchangeControl
    ) || (skipped.encrypted_payload.is_some() && skipped.accepted_ref.is_none())
    {
        return Ok(false);
    }
    if account.is_own_actor(skipped.sender_actor_id.as_ref())
        && inbound_mode != AccountInboundMode::Hydrate
    {
        if inbound_mode == AccountInboundMode::Trigger
            && let Some(event_id) = skipped.event_id.as_deref()
        {
            let _ = crate::arkret_delivery::ArkretExecutionBindingStore::new(
                &gateway_channel.config().savfox_home,
            )
            .acknowledge_echo(event_id)
            .await?;
        }
        debug!(
            account_id = %account.id,
            event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
            "arkret: ignored the Agent's own encrypted event echo before MLS decrypt"
        );
        return Ok(true);
    }
    if skipped.reason == ArkretInboundSkipReason::SidecarExchangeControl {
        if skipped.encrypted_payload.is_none() {
            let event = accepted_private.context("missing private control")?;
            client
                .require_plaintext_sidecar(
                    &event.stream_ref()?,
                    &account.controller_account_id,
                    skipped.accepted_ref.as_ref(),
                )
                .await?;
        }
        // Controller-authored exchange control never reaches the agent; it only
        // folds durable terminal state (§8).
        fold_sidecar_exchange_control(skipped, crypto_store, channel, account, gateway_channel)
            .await?;
        return Ok(true);
    }
    if skipped.reason == ArkretInboundSkipReason::PlaintextSidecar {
        let event = accepted_private.context("missing private message")?;
        if !account_allows_event_read(account) || inbound_mode != AccountInboundMode::Trigger {
            return Ok(true);
        }
        client
            .require_plaintext_sidecar(
                &event.stream_ref()?,
                &account.controller_account_id,
                skipped.accepted_ref.as_ref(),
            )
            .await?;
        let content = event
            .payload
            .get("content")
            .context("missing private content")?;
        return handle_account_content(
            native_sidecar,
            provider,
            client,
            skipped,
            inbound_mode,
            crypto_store,
            channel,
            account,
            account_store,
            gateway_channel,
            session_store,
            event,
            content,
        )
        .await;
    }
    let Some(payload) = skipped.encrypted_payload.as_ref() else {
        return Ok(false);
    };
    if !account_allows_event_read(account) {
        warn!(
            account_id = %account.id,
            event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
            "arkret: encrypted account event skipped because ak.event.read is not granted"
        );
        return Ok(false);
    }
    if inbound_mode == AccountInboundMode::Trigger
        && !native_sidecar
        && let Some(realm_id) = skipped.realm_id.as_deref()
        && crypto_store.realm_is_direct_conversation(realm_id)?
        && crypto_store
            .direct_conversation_binding_event_ref(realm_id)?
            .is_none()
    {
        anyhow::bail!(
            "Arkret Direct Conversation is waiting for its accepted participant binding before replying"
        );
    }
    // Ordinary MLS decrypt consumes the sender secret. Read transient current
    // authority first so a failed mode read leaves ciphertext retryable.
    observe_inbound_boundary(channel, account, "decrypt_interaction_entered");
    let ordinary_interaction_allowed =
        if inbound_mode == AccountInboundMode::Trigger && !native_sidecar {
            let Some(realm_id) = skipped.realm_id.as_deref() else {
                return Ok(false);
            };
            agent_interaction_trigger_allowed(
                provider,
                crypto_store,
                account,
                &payload.original.scope_ref,
                realm_id,
                skipped.sender_actor_id.as_ref(),
                false,
            )
            .await?
        } else {
            true
        };
    observe_inbound_boundary(
        channel,
        account,
        if ordinary_interaction_allowed {
            "decrypt_interaction_allowed"
        } else {
            "decrypt_interaction_suppressed"
        },
    );
    match crypto_store.plan_bootstrap_for_event_content(
        &account.principal_id,
        &account.device_id,
        payload,
    ) {
        Ok(plan) => debug!(
            account_id = %account.id,
            group_id = %plan.group_id,
            required_epoch = plan.required_epoch,
            local_epoch = ?plan.local_epoch,
            action = ?plan.action,
            "arkret: planned crypto bootstrap for encrypted account event"
        ),
        Err(err) => warn!(
            account_id = %account.id,
            "arkret: failed to plan crypto bootstrap for encrypted account event: {err:#}"
        ),
    }

    if !native_sidecar {
        ensure_realm_content_strategy(client, crypto_store, &payload.original.require_realm_id()?)
            .await?;
    }
    let direct_source = if !native_sidecar {
        let source = garth::own_station_results::read_window_dependency_by_event_id(
            client.own_station()?,
            &payload.original.event_id,
        )
        .await?;
        anyhow::ensure!(
            source.full()?.event == payload.original,
            "shared content differs from its exact accepted original"
        );
        Some(source)
    } else {
        None
    };
    observe_inbound_boundary(channel, account, "mls_decrypt_entered");
    let decrypted = match skipped.accepted_ref.as_ref() {
        Some(reference) if native_sidecar => {
            crypto_store.try_decrypt_accepted_event_content_detailed(reference, payload)
        }
        Some(reference) => crypto_store.try_decrypt_native_shared_event_content(reference, payload),
        None if direct_source.is_some() => {
            let source = direct_source.as_ref().expect("qualified Direct source");
            let full = source.full()?;
            let reference = arkret::CommittedEventRef {
                event_id: full.event.event_id.clone(),
                commit_id: full.commit.commit_id.clone(),
                stream_ref: full.commit.stream_ref.clone(),
                stream_position: full.commit.stream_position,
            };
            let result = crypto_store.try_decrypt_native_shared_event_content(&reference, payload);
            source.session()?;
            result
        }
        None => crypto_store.try_decrypt_event_content_detailed(payload),
    };
    match decrypted {
        Ok(ArkretDecryptDetailedOutcome::Decrypted {
            content,
            consume_bindings,
        }) => {
            observe_inbound_boundary(channel, account, "mls_decrypted");
            consume_account_mls_key_packages(
                client,
                channel,
                account,
                crypto_store,
                &consume_bindings,
            )
            .await;
            if inbound_mode == AccountInboundMode::Baseline || !ordinary_interaction_allowed {
                observe_inbound_boundary(channel, account, "decrypted_non_triggering");
                debug!(
                    channel_id = %channel.id,
                    account_id = %account.id,
                    event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
                    "arkret: decrypted initial catch-up event for MLS progression without agent dispatch"
                );
                return Ok(true);
            }
            handle_account_content(
                native_sidecar,
                provider,
                client,
                skipped,
                inbound_mode,
                crypto_store,
                channel,
                account,
                account_store,
                gateway_channel,
                session_store,
                &payload.original,
                &content,
            )
            .await
        }
        Ok(ArkretDecryptDetailedOutcome::MissingGroupState) => {
            record_account_unable_to_decrypt(
                crypto_store,
                skipped,
                payload.clone(),
                UnableToDecryptReason::NoSession,
            );
            Ok(false)
        }
        Ok(ArkretDecryptDetailedOutcome::UnsupportedScheme(scheme)) => {
            warn!(
                account_id = %account.id,
                event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
                scheme,
                "arkret: encrypted account event uses unsupported encrypted payload scheme"
            );
            record_account_unable_to_decrypt(
                crypto_store,
                skipped,
                payload.clone(),
                UnableToDecryptReason::BadCiphertext,
            );
            Ok(false)
        }
        Err(err) => {
            warn!(
                account_id = %account.id,
                event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
                "arkret: failed to decrypt encrypted account event: {err:#}"
            );
            record_account_unable_to_decrypt(
                crypto_store,
                skipped,
                payload.clone(),
                UnableToDecryptReason::BadCiphertext,
            );
            Err(err)
        }
    }
}

async fn handle_account_content(
    native_sidecar: bool,
    provider: &ArkretAgentSessionProvider,
    client: &ArkretHttpClient,
    skipped: &ArkretInboundSkippedEvent,
    inbound_mode: AccountInboundMode,
    crypto_store: &FileArkretCryptoStore,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
    original: &arkret::Event,
    content: &serde_json::Value,
) -> anyhow::Result<bool> {
    let Some(body) = decrypted_text_body(content) else {
        warn!(
            account_id = %account.id,
            event_id = skipped.event_id.as_deref().unwrap_or("<unknown>"),
            "arkret: account event but content is not displayable text"
        );
        return Ok(native_sidecar);
    };
    let Some(event_id) = skipped.event_id.clone() else {
        return Ok(native_sidecar);
    };
    let Some(realm_id) = skipped.realm_id.clone() else {
        return Ok(native_sidecar);
    };
    let Some(sender_did) = skipped.sender_did.clone() else {
        return Ok(native_sidecar);
    };
    if inbound_mode == AccountInboundMode::Hydrate {
        if let Some(strand_id) = skipped.strand_id.as_ref() {
            crate::arkret_delivery::ArkretExecutionBindingStore::new(
                &gateway_channel.config().savfox_home,
            )
            .hydrate_event(
                crate::arkret_delivery::RemoteConversationKey {
                    private_exchange: false,
                    channel_config_id: channel.id.clone(),
                    account_id: account.id.clone(),
                    realm_id: realm_id.clone(),
                    strand_id: strand_id.clone(),
                    stream_ref: arkret::StreamRef::from_scope(&original.scope_ref, None)?,
                },
                crate::arkret_delivery::RemoteContextEvent {
                    event_id: event_id.clone(),
                    sender_did: sender_did.clone(),
                    sender_kind: if account.is_own_actor(skipped.sender_actor_id.as_ref()) {
                        "agent".to_owned()
                    } else {
                        "human".to_owned()
                    },
                    body,
                    received_at: arkret_canonical::Timestamp::now(),
                },
            )
            .await?;
        }
        return Ok(true);
    }
    let (sidecar_exchange, realm_id, strand_id) = match consume_sidecar_exchange_binding(
        native_sidecar,
        provider,
        skipped,
        crypto_store,
        channel,
        account,
        gateway_channel,
        &event_id,
    )
    .await?
    {
        SidecarConsumeOutcome::NoBinding => (None, realm_id, skipped.strand_id.clone()),
        SidecarConsumeOutcome::DropSilently => return Ok(true),
        SidecarConsumeOutcome::Execute(context, route) => (
            Some(context),
            route.realm_id.to_string(),
            Some(route.strand_id.to_string()),
        ),
    };
    let event = ArkretInboundEvent {
        account_id: skipped.account_id.clone(),
        event_id,
        realm_id: realm_id.clone(),
        scope_ref: original.scope_ref.clone(),
        chat_type: if crypto_store
            .direct_conversation_binding_event_ref(&realm_id)?
            .is_some()
            || crypto_store.realm_is_direct_conversation(&realm_id)?
        {
            Some("dm".to_owned())
        } else {
            skipped.chat_type.clone()
        },
        participant_count: skipped.participant_count,
        strand_id,
        sender_did,
        sender_actor_id: skipped.sender_actor_id.clone(),
        body,
        thread_root_id: skipped.reply_to.clone(),
        mentioned_account_ids: structured_mention_account_ids(content),
        sidecar_exchange,
    };
    if inbound_mode == AccountInboundMode::Trigger && !native_sidecar {
        hydrate_conversation_before_trigger(
            provider,
            client,
            &event,
            channel,
            account,
            account_store,
            crypto_store,
            gateway_channel,
            session_store,
        )
        .await?;
    }
    if native_sidecar {
        dispatch_to_agent(
            provider,
            crypto_store,
            event,
            channel,
            account,
            Arc::clone(gateway_channel),
            Arc::clone(session_store),
        )
        .await?;
    } else {
        dispatch_authorized_agent_event(
            event,
            channel,
            account,
            Arc::clone(gateway_channel),
            Arc::clone(session_store),
        )
        .await?;
    }
    Ok(true)
}

/// Disposition of one decrypted inbound Event with respect to the Agent
/// Sidecar exchange consumption gate (`zh/models/sidecar.md` §8–§5/§8).
enum SidecarConsumeOutcome {
    /// No (valid) exchange binding: handle as an ordinary private message.
    NoBinding,
    /// The request must be treated as nonexistent or already observed: do not
    /// execute, do not surface an error (the Event stays acknowledged).
    DropSilently,
    /// Every §5/§8 gate passed: dispatch the request with this verified
    /// exchange identity so the reply can carry the `user_facing_response`
    /// binding.
    Execute(SidecarExchangeContext, SidecarReplyRoute),
}

fn refreshed_grant_matches_account(
    state: &garth::SessionGrantState,
    account: &ArkretAccountConfig,
    required_operation: &str,
) -> bool {
    state.account_id == account.actor_account_id
        && state.expires_at > arkret_canonical::Timestamp::now()
        && savfox_gateway_shared::arkret::session_scope_matches_request(
            &account.requested_scope,
            &state.granted_scope,
        )
        && savfox_channels::arkret::missing_required_service_operations(
            &state.granted_scope,
            account.listen,
            account.send,
        )
        .is_empty()
        && state.device_id.is_none()
        && state.audience_id == account.actor_account_id.station_id
        && ServiceOperationId::from_wire(required_operation).is_some()
        && state
            .granted_scope
            .iter()
            .any(|scope| scope == required_operation)
}

/// Re-prove this runtime's authorization immediately before a sensitive
/// action. This is an **agent-level** gate and has nothing to do with Sidecar.
///
/// A successful grant refresh is the registered protocol proof of the whole
/// authorization chain, not a convenience: the Auth Server re-fetches the
/// authoritative Agent view and refuses to issue for a `paused` or
/// `deactivated` agent (`zh/models/actor.md` "Lifecycle", which also binds
/// already-issued sessions inside a ≤60 s freshness window), and it revalidates
/// the proof against the current non-revoked runtime key
/// (`zh/identity/key-management.md` §3.6.1, where a replaced key's sessions
/// fail closed inside the revocation freshness window rather than living out
/// their TTL).
///
/// The identity/scope comparison afterwards is what makes the refreshed grant
/// evidence about *this* runtime: a grant that came back bound to another
/// principal, another device, or without the required service operation proves
/// nothing. Resource content authorization remains separate from this ceiling.
async fn ensure_fresh_runtime_authorization(
    home: &std::path::Path,
    channel: &ArkretChannelConfig,
    provider: &ArkretAgentSessionProvider,
    account: &ArkretAccountConfig,
    required_operation: &str,
) -> anyhow::Result<()> {
    provider
        .refresh_for_sensitive_action()
        .await
        .map_err(|error| {
            anyhow::anyhow!("Arkret runtime authorization could not be revalidated: {error}")
        })?;
    let Some(state) = provider.session().current_state() else {
        anyhow::bail!("Arkret runtime authorization refresh produced no session grant");
    };
    anyhow::ensure!(
        refreshed_grant_matches_account(&state, account, required_operation),
        "refreshed Arkret runtime grant lost its identity binding or {required_operation} operation"
    );
    let station = verify_agent_target(home, channel, account, false).await?;
    let (target, approved) = account.runtime_deliveries(&channel.base_url)?;
    provider.factory().require_runtime_binding(
        &state,
        &target.agent_account_id,
        approved.verification_method.as_str(),
        approved.authorized_event_ref.as_str(),
    )?;
    let pins =
        savfox_channels::arkret::runtime_owner_pins(home, &target.controller_account_id).await?;
    let client = garth::TransportProvider::provide(provider).await?;
    let view = client
        .verified_agent_runtime_self(
            &station,
            &target,
            &approved,
            &provider.factory().runtime_verifying_key(),
            &state.granted_scope,
            &pins,
        )
        .await?;
    anyhow::ensure!(
        provider
            .session()
            .current_state()
            .is_some_and(|current| current.grant_ref == state.grant_ref
                && current.expires_at > arkret_canonical::Timestamp::now()),
        "Agent session changed during authorization"
    );
    savfox_channels::arkret::advance_runtime_owner_pins(
        home,
        &target.controller_account_id,
        pins,
        view.clone(),
    )
    .await?;
    Ok(())
}

/// Decrypt and fold one `ak.sidecar.exchange.control` Event.
///
/// The plaintext is readable here because this runtime is an MLS member of the
/// native Sidecar, which is exactly the population §8 addresses.
/// The Event is never dispatched to the agent: its only effect is durable
/// terminal state, which is what stops a later request or a cached reply
/// context from executing.
async fn fold_sidecar_exchange_control(
    skipped: &ArkretInboundSkippedEvent,
    crypto_store: &FileArkretCryptoStore,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    gateway_channel: &Arc<GatewayChannel>,
) -> anyhow::Result<()> {
    if !account_allows_event_read(account) {
        return Ok(());
    }
    let (Some(actor_id), Some(strand_id), Some(event_id), Some(accepted_ref), Some(view)) = (
        skipped.sender_actor_id.as_ref(),
        skipped.strand_id.as_deref(),
        skipped.event_id.as_deref(),
        skipped.accepted_ref.as_ref(),
        skipped.accepted_view.as_ref(),
    ) else {
        return Ok(());
    };
    let plaintext = if let Some(payload) = skipped.encrypted_payload.as_ref() {
        let ArkretDecryptDetailedOutcome::Decrypted { content, .. } =
            crypto_store.try_decrypt_accepted_event_content_detailed(accepted_ref, payload)?
        else {
            anyhow::bail!("Sidecar exchange control is waiting for verified MLS decryption");
        };
        content
    } else {
        view.event
            .payload
            .get("plaintext_control")
            .context("private control representation unavailable")?
            .clone()
    };
    // The outer payload strand and the delivery strand are the same value here
    // because the delivery strand is read from that payload; passing both keeps
    // the §8 check owned by the gate instead of implied by the caller.
    let Some(control) = gate_inbound_exchange_control(
        &plaintext,
        strand_id,
        strand_id,
        actor_id,
        &account.controller_account_id,
    ) else {
        debug!(
            account_id = %account.id,
            event_id,
            "arkret: Sidecar exchange control failed closed consumer validation; not folded"
        );
        return Ok(());
    };
    let store = SidecarExchangeStore::for_account(
        &gateway_channel.config().savfox_home,
        &channel.id,
        &account.id,
    );
    match store.record_terminal_control(
        &account.controller_account_id,
        strand_id,
        &control,
        accepted_ref,
        &skipped.causal_after_event_ids,
    )? {
        SidecarTerminalAdmission::Recorded => {
            info!(
                account_id = %account.id,
                event_id,
                exchange_id = %control.exchange_id.as_str(),
                "arkret: Sidecar exchange closed by controller control Event"
            );
        }
        SidecarTerminalAdmission::AlreadyTerminal { control_event_id } => {
            debug!(
                account_id = %account.id,
                event_id,
                terminal_control_event_id = %control_event_id,
                "arkret: Sidecar exchange already terminal; later control ignored"
            );
        }
        SidecarTerminalAdmission::NotCanonicalRequest => {
            debug!(
                account_id = %account.id,
                event_id,
                "arkret: Sidecar exchange control does not name the canonical request; not folded"
            );
        }
        SidecarTerminalAdmission::Reassigned => {
            debug!(
                account_id = %account.id,
                event_id,
                "arkret: Sidecar coordinator reassignment retained from accepted causal control"
            );
        }
    }
    Ok(())
}

/// Decrypt the `encrypted_metadata` carrier (same MLS group as the content
/// carrier), extract the exchange binding fail-closed, and apply the §5/§8
/// consumption gate. The runtime obtains exchange identity only from this
/// binding — never from `reply_to`, message bodies or arrival order.
///
/// The gate is the conjunction of five locally decidable facts. No
/// Agent-runtime-facing Sidecar read exists (§3.2 scopes get/list to the
/// controller) and none is needed, because §5/§8 asks the runtime to
/// *re-verify*, not to fetch a single combined proof:
///
/// 1. **Controller authorship** — the Event actor is this runtime's controller. §8: a request
///    binding carried by a non-controller actor is wholly invalid, so a sibling Agent in the same
///    native Sidecar cannot drive this runtime even though it can decrypt the Event.
/// 2. **Addressed** — this principal is in `addressed_agent_ids`.
/// 3. **Canonical request identity and local idempotency** — the scoped `(controller, native
///    stream, exchange)` audit admits exactly one request Event and fails closed on any other,
///    retaining the exact verified native Commit reference.
/// 4. **Non-terminal exchange** — no valid terminal control Event has closed it.
/// 5. **Runtime authorization freshness** — see [`ensure_fresh_runtime_authorization`].
///
/// Effective access and target-device MLS readiness are not separate fetches:
/// the request was decrypted with the group's current epoch key, and §7.3
/// requires the server to stop addressing, delivery and new write admission for
/// an Agent the moment revoke/pause/deactivate becomes accepted state. An old
/// key cannot open a newly delivered request, and a reply from a runtime that
/// lost access cannot pass write admission.
async fn consume_sidecar_exchange_binding(
    native_sidecar: bool,
    provider: &ArkretAgentSessionProvider,
    skipped: &ArkretInboundSkippedEvent,
    crypto_store: &FileArkretCryptoStore,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    gateway_channel: &Arc<GatewayChannel>,
    event_id: &str,
) -> anyhow::Result<SidecarConsumeOutcome> {
    let plaintext = skipped.reason == ArkretInboundSkipReason::PlaintextSidecar;
    let non_request = || {
        if native_sidecar {
            SidecarConsumeOutcome::DropSilently
        } else {
            SidecarConsumeOutcome::NoBinding
        }
    };
    let metadata_plaintext = if plaintext {
        let Some(value) = skipped
            .accepted_view
            .as_ref()
            .and_then(|v| v.event.payload.get("metadata"))
        else {
            return Ok(non_request());
        };
        value.clone()
    } else {
        let Some(metadata_payload) = skipped.encrypted_metadata_payload.as_ref() else {
            return Ok(non_request());
        };
        if native_sidecar {
            anyhow::ensure!(
                skipped
                    .encrypted_payload
                    .as_ref()
                    .is_some_and(|payload| payload.original == metadata_payload.original),
                "private metadata and content differ"
            );
        }
        let result = match skipped.accepted_ref.as_ref().filter(|_| native_sidecar) {
            Some(reference) => crypto_store
                .try_decrypt_accepted_event_content_detailed(reference, metadata_payload),
            None => crypto_store.try_decrypt_event_content_detailed(metadata_payload),
        };
        match result {
            Ok(ArkretDecryptDetailedOutcome::Decrypted { content, .. }) => content,
            Err(error) if native_sidecar => {
                return Err(error.context("decrypt verified Sidecar metadata"));
            }
            _ if native_sidecar => {
                anyhow::bail!("verified Sidecar metadata is waiting for MLS decryption")
            }
            _ => return Ok(non_request()),
        }
    };
    let Some(binding) = sidecar_binding_from_metadata_plaintext(&metadata_plaintext) else {
        return Ok(non_request());
    };
    let Some(actor_id) = skipped.sender_actor_id.as_ref() else {
        return Ok(SidecarConsumeOutcome::DropSilently);
    };
    if native_sidecar && binding.role == arkret::SidecarExchangeRole::UserFacingResponse {
        let Some(accepted) = skipped.accepted_view.as_ref() else {
            return Ok(SidecarConsumeOutcome::DropSilently);
        };
        let context = SidecarExchangeContext {
            exchange_id: binding.exchange_id.clone(),
            request_event_id: binding
                .request_event_id
                .as_ref()
                .context("Sidecar response has no request identity")?
                .to_string(),
            coordinator_assignment_event_id: binding
                .coordinator_assignment_event_id
                .as_ref()
                .map(ToString::to_string),
        };
        let store = SidecarExchangeStore::for_account(
            &gateway_channel.config().savfox_home,
            &channel.id,
            &account.id,
        );
        let Some(route) = store.open_response_route(&accepted.event)? else {
            // A late response cannot reopen a superseded or unknown request.
            return Ok(SidecarConsumeOutcome::DropSilently);
        };
        if store
            .response_context(
                &account.controller_account_id,
                route.strand_id.as_str(),
                &context.exchange_id,
                &context.request_event_id,
                &account.principal_id,
            )?
            .is_none()
        {
            return Ok(SidecarConsumeOutcome::DropSilently);
        }
        store.record_response_commit(
            &account.controller_account_id,
            &context,
            &accepted.event,
            &accepted.commit,
        )?;
        return Ok(SidecarConsumeOutcome::DropSilently);
    }
    match gate_inbound_request_binding(
        &binding,
        event_id,
        actor_id,
        &account.controller_account_id,
        &account.principal_id,
    ) {
        SidecarRequestGate::NotARequest => Ok(non_request()),
        SidecarRequestGate::NotController => {
            // §8: a request binding carried by a non-controller actor is
            // wholly invalid. Another Agent of the same native Sidecar can
            // decrypt it, and must still treat it as nonexistent.
            debug!(
                account_id = %account.id,
                event_id,
                "arkret: Sidecar request binding was not authored by this runtime's controller; treating request as nonexistent"
            );
            Ok(SidecarConsumeOutcome::DropSilently)
        }
        SidecarRequestGate::NotAddressed => {
            // §5/§8: a non-addressed member treats the request as
            // nonexistent even though it can decrypt it.
            debug!(
                account_id = %account.id,
                event_id,
                reason = ?ArkretInboundSkipReason::SidecarNotAddressed,
                "arkret: Sidecar request not addressed to this principal; treating request as nonexistent"
            );
            Ok(SidecarConsumeOutcome::DropSilently)
        }
        SidecarRequestGate::Addressed(context) => {
            let Some(accepted_ref) = skipped.accepted_ref.as_ref() else {
                warn!(
                    account_id = %account.id,
                    event_id,
                    "arkret: Sidecar request has no verified accepted Commit; failing closed"
                );
                return Ok(SidecarConsumeOutcome::DropSilently);
            };
            let request_context = binding
                .request_context
                .as_ref()
                .expect("shape-checked request");
            anyhow::ensure!(native_sidecar, "request requires verified private delivery");
            let private_strand = message_strand(
                &skipped
                    .accepted_view
                    .as_ref()
                    .context("missing private message")?
                    .event,
            )?;
            let service = ArkretHttpClient::from_provider(provider, crypto_store).await?;
            let project = service.project_for_stream(&accepted_ref.stream_ref).await?;
            let (route, native_project_id) = match &request_context.source_track_ref {
                Some(track) => {
                    anyhow::ensure!(
                        track.realm_id == project,
                        "Sidecar source differs from verified creation project"
                    );
                    (
                        SidecarReplyRoute {
                            realm_id: track.realm_id.clone(),
                            strand_id: track.strand_id.clone(),
                        },
                        None,
                    )
                }
                None => (
                    SidecarReplyRoute {
                        realm_id: project.clone(),
                        strand_id: private_strand.clone(),
                    },
                    Some(project),
                ),
            };
            ensure_fresh_runtime_authorization(
                &gateway_channel.config().savfox_home,
                channel,
                provider,
                account,
                ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1,
            )
            .await?;
            let store = SidecarExchangeStore::for_account(
                &gateway_channel.config().savfox_home,
                &channel.id,
                &account.id,
            );
            match store.record_request_identity(
                &account.controller_account_id,
                route.strand_id.as_str(),
                &context.exchange_id,
                &context.request_event_id,
                accepted_ref,
                private_strand,
                plaintext,
                request_context,
                native_project_id,
            )? {
                SidecarExchangeAdmission::Recorded => {}
                SidecarExchangeAdmission::AlreadyObserved => {
                    debug!(
                        account_id = %account.id,
                        event_id,
                        exchange_id = %context.exchange_id,
                        "arkret: Sidecar request identity already observed; skipping exact replay"
                    );
                    return Ok(SidecarConsumeOutcome::DropSilently);
                }
                SidecarExchangeAdmission::Conflict {
                    canonical_request_event_id,
                } => {
                    warn!(
                        account_id = %account.id,
                        event_id,
                        exchange_id = %context.exchange_id,
                        canonical_request_event_id = %canonical_request_event_id,
                        "arkret: scoped Sidecar exchange id maps to a different request event; failing closed"
                    );
                    return Ok(SidecarConsumeOutcome::DropSilently);
                }
                SidecarExchangeAdmission::Terminal { control_event_id } => {
                    debug!(
                        account_id = %account.id,
                        event_id,
                        exchange_id = %context.exchange_id,
                        terminal_control_event_id = %control_event_id,
                        "arkret: Sidecar exchange is already terminal; refusing to execute a new request"
                    );
                    return Ok(SidecarConsumeOutcome::DropSilently);
                }
            }

            Ok(SidecarConsumeOutcome::Execute(context, route))
        }
    }
}

fn record_account_unable_to_decrypt(
    crypto_store: &FileArkretCryptoStore,
    skipped: &ArkretInboundSkippedEvent,
    payload: savfox_channels::arkret::ArkretEventContent,
    reason: UnableToDecryptReason,
) {
    let (Some(event_id), Some(realm_id), Some(sender)) = (
        skipped.event_id.as_deref(),
        skipped.realm_id.as_deref(),
        skipped.sender_did.as_deref(),
    ) else {
        return;
    };
    if let Err(err) =
        crypto_store.record_unable_to_decrypt(event_id, realm_id, sender, payload, reason)
    {
        warn!(
            event_id,
            realm_id, "arkret: failed to persist unable-to-decrypt record: {err:#}"
        );
    }
}

fn decrypted_text_body(content: &Value) -> Option<String> {
    let block = content
        .get("content")
        .filter(|inner| inner.get("kind").is_some())
        .unwrap_or(content);
    let kind = block.get("kind").and_then(Value::as_str)?;
    if kind != "ak.content.text" {
        return None;
    }
    block
        .get("body")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .map(str::to_owned)
}

/// Build a shared session-backed transport provider for one agent runtime.
async fn construct_account_provider(
    home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> anyhow::Result<ArkretAgentSessionProvider> {
    let (provider, _) = construct_native_account_provider(home, channel, account).await?;
    Ok(provider)
}

async fn construct_native_account_provider(
    savfox_home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> anyhow::Result<(
    ArkretAgentSessionProvider,
    savfox_channels::arkret::ArkretNativeCredentialSource,
)> {
    account.validate()?;
    let (provider, credentials, _) =
        construct_native_account_provider_inner(savfox_home, channel, account, true).await?;
    Ok((provider, credentials))
}

async fn construct_account_provider_for_onboarding(
    savfox_home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> anyhow::Result<ArkretAgentSessionProvider> {
    Ok(
        construct_native_account_provider_inner(savfox_home, channel, account, false)
            .await?
            .0,
    )
}

/// A cold runtime can read only its own projection here. No account, MLS
/// or business scope is installed by this read-only configuration preview.
pub(crate) async fn verify_arkret_runtime_self(
    home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
) -> anyhow::Result<arkret::AgentRuntimeSelfView> {
    let (_, _, view) =
        construct_native_account_provider_inner(home, channel, account, false).await?;
    Ok(view)
}

/// Bind the independently selected Station and the authority mount before
/// issuing a claim or sending an Agent proof. A preview never rewrites a pin.
pub(crate) async fn verify_agent_target(
    savfox_home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    persist_runtime_binding: bool,
) -> anyhow::Result<arkret::StationConnectionBinding> {
    let audience = channel
        .service_id
        .as_deref()
        .context("missing Agent Station")?;
    // Describe advertises a directory URL. The provision base may omit
    // that one final slash, including on a mounted Station.
    let base = channel
        .base_url
        .strip_suffix('/')
        .unwrap_or(&channel.base_url);
    let selected = url::Url::parse(&format!("{base}/"))?;
    // Only a native conformance build may opt in to its exact run-scoped
    // Station. TLS, the service audience, and the authority pin still apply.
    #[cfg(feature = "arkret-conformance")]
    let local_station = savfox_channels::arkret::conformance_station_port(&selected).is_some();
    #[cfg(not(feature = "arkret-conformance"))]
    let local_station = false;
    let description = arkret::http_client::station_connection::fetch_station_description(
        &selected,
        local_station,
    )
    .await?;
    let candidate =
        arkret::StationConnectionBinding::from_description(&selected, &description, local_station)?;
    anyhow::ensure!(
        candidate.service_id == account.actor_account_id.station_id
            && candidate.service_id.as_str() == audience,
        "configured Agent Station differs from selected Station"
    );
    let crypto = FileArkretCryptoStore::for_account(savfox_home, &channel.id, &account.id);
    let authority = candidate
        .authentication_metadata
        .account_authority
        .as_ref()
        .context("Agent Station omitted the Account Authority")?;
    let auth = url::Url::parse(&account.auth_base_url)?;
    let auth_base = account
        .auth_base_url
        .strip_suffix('/')
        .unwrap_or(&account.auth_base_url);
    let gate = authority
        .gate_account_base_url
        .strip_suffix('/')
        .unwrap_or(&authority.gate_account_base_url);
    anyhow::ensure!(
        selected.scheme() == "https"
            && auth.scheme() == "https"
            && auth.origin().ascii_serialization() == authority.origin.as_str()
            && gate == format!("{auth_base}/_arkret/gate/account")
            && candidate.service_id == account.controller_account_id.station_id,
        "Agent target differs from accepted Account Authority or Station"
    );
    let accepted_binding = if persist_runtime_binding {
        crypto.accept_station_binding(&candidate)?
    } else if crypto.path().exists() {
        let accepted = crypto.accepted_station_binding()?;
        accepted.require_same(&candidate)?;
        accepted
    } else {
        candidate
    };
    Ok(accepted_binding)
}

async fn construct_native_account_provider_inner(
    savfox_home: &std::path::Path,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    persist_runtime_binding: bool,
) -> anyhow::Result<(
    ArkretAgentSessionProvider,
    savfox_channels::arkret::ArkretNativeCredentialSource,
    arkret::AgentRuntimeSelfView,
)> {
    let still_current = account_runtime_fence(&channel.id, &account.id);
    let key_ref = account
        .key_ref
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Arkret agent '{}' missing keyRef", account.id))?;
    let (target, approved) = account.runtime_deliveries(&channel.base_url)?;
    let verification_method = approved.verification_method.as_str();
    let authorization_ref = approved.authorized_event_ref.as_str();
    let audience = target.agent_account_id.station_id.as_str();
    anyhow::ensure!(
        account.actor_account_id.principal_id.as_str() == account.principal_id,
        "Agent config principal differs from its full Account"
    );
    let accepted_binding =
        verify_agent_target(savfox_home, channel, account, persist_runtime_binding).await?;
    let _device_id = DeviceId::new(account.device_id.clone())
        .map_err(|err| anyhow::anyhow!("invalid Arkret device_id: {err}"))?;
    let (provider, session, credentials) =
        match ArkretHttpClient::login_agent_provider_with_native_credentials(
            &accepted_binding.base_url,
            key_ref,
            account.actor_account_id.clone(),
            &accepted_binding,
            Arc::clone(&still_current),
            verification_method,
            authorization_ref,
            account.requested_scope.clone(),
            audience,
            None,
        )
        .await
        {
            Ok(login) => login,
            Err(error) => {
                if persist_runtime_binding && still_current() {
                    match savfox_channels::arkret::reconfirm_offline_runtime(
                        savfox_home,
                        &accepted_binding,
                        account,
                    )
                    .await
                    {
                        Ok(()) => anyhow::bail!(
                            "Agent reconfirmation signed. Waiting for the controller to commit and deliver renewed authority"
                        ),
                        Err(cause) => {
                            tracing::debug!(%cause,"No eligible Arkret survivor exchange completed")
                        }
                    }
                }
                return Err(error.into());
            }
        };
    let granted = provider
        .session()
        .current_state()
        .context("Agent session provider returned no accepted grant")?;
    anyhow::ensure!(
        savfox_gateway_shared::arkret::session_scope_matches_request(
            &account.requested_scope,
            &granted.granted_scope
        ),
        "Agent session grant differs from the exact requested runtime scope"
    );
    let client = garth::TransportProvider::provide(&provider).await?;
    let local_key = provider.factory().runtime_verifying_key();
    provider.factory().require_runtime_binding(
        &granted,
        &target.agent_account_id,
        verification_method,
        authorization_ref,
    )?;
    let pins =
        savfox_channels::arkret::runtime_owner_pins(savfox_home, &target.controller_account_id)
            .await?;
    let view = client
        .verified_agent_runtime_self(
            &accepted_binding,
            &target,
            &approved,
            &local_key,
            &granted.granted_scope,
            &pins,
        )
        .await?;
    let revoked = authorization_fence_key(channel, account).is_none_or(|key| {
        known_revoked_authorizations()
            .lock()
            .map_or(true, |known| known.contains(&key))
    });
    anyhow::ensure!(
        !revoked
            && still_current()
            && provider
                .session()
                .current_state()
                .is_some_and(|state| state.grant_ref == granted.grant_ref
                    && state.account_id == account.actor_account_id
                    && state.audience_id == account.actor_account_id.station_id
                    && state.expires_at > arkret_canonical::Timestamp::now()),
        "Agent authorization or session changed during runtime_self"
    );
    provider.factory().bind_runtime_ceiling(&view)?;
    if persist_runtime_binding {
        savfox_channels::arkret::advance_runtime_owner_pins(
            savfox_home,
            &target.controller_account_id,
            pins,
            view.clone(),
        )
        .await?;
        savfox_channels::arkret::save_verified_runtime_scope(
            savfox_home,
            &channel.id,
            account,
            arkret::canonical::sha256_digest(local_key),
            &granted.granted_scope,
        )
        .await?;
    }
    info!(
        "arkret: agent '{}' obtained DPoP-bound session; audience='{}' expires_at='{}'",
        account.id, audience, session.expires_at
    );
    Ok((provider, credentials, view))
}

/// Send a `ak.message.create` event as one of the channel's configured
/// outbound accounts.
///
/// `realm_id` selects the outbound Arkret realm. `strand_id` must come from the
/// inbound Arkret context that triggered the reply; it is not configured on the
/// channel.
pub(crate) async fn send_to_arkret_account(
    savfox_home: &std::path::PathBuf,
    realm_id: &str,
    strand_id: Option<&str>,
    body: &str,
    sidecar_exchange: Option<&SidecarExchangeContext>,
    saved_channel_config_id: Option<&str>,
    expected_account_id: Option<&str>,
    delivery: Option<&crate::arkret_delivery::DeliveryCorrelation>,
) -> anyhow::Result<String> {
    let Some((channel, account)) = resolve_arkret_outbound_account_for_binding(
        savfox_home,
        realm_id,
        saved_channel_config_id,
        expected_account_id,
    )
    .await?
    else {
        anyhow::bail!(
            "no Arkret channel configured for realm {realm_id} and routed config {saved_channel_config_id:?}"
        );
    };
    let realm_id_typed = RealmId::new(realm_id.to_owned())?;
    let strand_id = strand_id.map(str::to_owned).ok_or_else(|| {
        anyhow::anyhow!(
            "Arkret account '{}' cannot send without an inbound Arkret strand id",
            account.id
        )
    })?;
    if authorization_fence_key(&channel, &account).is_some_and(|key| {
        known_revoked_authorizations()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&key)
    }) {
        anyhow::bail!("Arkret runtime authorization is known revoked");
    }

    // One-shot send restores the same keyring-backed session grant as the
    // listener and participates in the shared refresh/client rebuild path.
    let private_route = if let Some(context) = sidecar_exchange {
        let store = SidecarExchangeStore::for_account(savfox_home, &channel.id, &account.id);
        Some(
            store
                .response_context(
                    &account.controller_account_id,
                    &strand_id,
                    &context.exchange_id,
                    &context.request_event_id,
                    &account.principal_id,
                )?
                .context(
                    "Arkret Sidecar exchange no longer accepts a response from this runtime",
                )?,
        )
    } else {
        None
    };
    let scope_ref = private_route
        .as_ref()
        .map(|(scope, ..)| scope.clone())
        .unwrap_or_else(|| arkret::ScopeRef::Realm {
            realm_id: realm_id_typed.clone(),
        });
    anyhow::ensure!(
        private_route.as_ref().map_or_else(
            || scope_ref.realm_id() == Some(&realm_id_typed),
            |(_, track, ..)| track.realm_id == realm_id_typed
                && track.strand_id.as_str() == strand_id
        ),
        "Sidecar reply was routed to another Realm"
    );
    let mut reply_exchange = sidecar_exchange.cloned();
    if let (Some(context), Some((_, _, assignment, _))) = (&mut reply_exchange, &private_route) {
        context.coordinator_assignment_event_id = assignment.clone();
    }
    let sidecar_exchange = reply_exchange.as_ref();
    anyhow::ensure!(
        account.authorized_event_ref.is_some(),
        "Arkret runtime has no locally verified active key authorization"
    );
    let provider = construct_account_provider(savfox_home, &channel, &account).await?;
    let crypto_store = FileArkretCryptoStore::for_account(savfox_home, &channel.id, &account.id);
    let service = ArkretHttpClient::from_provider(&provider, &crypto_store).await?;
    let strand = arkret::StrandId::new(strand_id.clone())?;
    let client = service
        .for_message_route(&scope_ref, &realm_id_typed, &strand)
        .await?;
    check_message_route(
        &client,
        &crypto_store,
        &account,
        &scope_ref,
        &realm_id_typed,
        &strand,
    )
    .await?;
    let outbound_store = open_account_store(
        savfox_home,
        &channel.id,
        &account.id,
        ACCOUNT_EVENT_DEDUPE_MAX,
    )?;
    if private_route.is_none() && !crypto_store.realm_is_direct_conversation(realm_id)? {
        let current = garth::own_station_results::read_own_station_agent_interaction(
            client.own_station()?,
            &realm_id_typed,
            &account.actor_account_id,
        )
        .await?
        .into_value()?;
        if !matches!(current, arkret::exact_current_state::ExactCurrentStateReadResponseBody::Present { current_state: arkret::exact_current_state::ExactCurrentState::AgentInteraction(entry), .. } if entry.value.controller_account_id == account.controller_account_id && entry.value.interaction_mode == arkret::AgentInteractionMode::Public)
        {
            anyhow::bail!("shared Agent execution authority is unavailable");
        }
    }
    let conversation = crate::arkret_delivery::RemoteConversationKey {
        private_exchange: private_route.is_some(),
        channel_config_id: channel.id.clone(),
        account_id: account.id.clone(),
        realm_id: realm_id.to_owned(),
        strand_id: strand_id.clone(),
        stream_ref: arkret::StreamRef::from_scope(&scope_ref, None)?,
    };
    let delivery_store = crate::arkret_delivery::ArkretExecutionBindingStore::new(savfox_home);
    let retained = match delivery {
        Some(delivery) => {
            delivery_store
                .checkpoint_submission(delivery.checkpoint_id, &conversation, body)
                .await?
        }
        None => None,
    };
    let frozen = if let Some(retained) = retained {
        retained
    } else {
        let request = MessageCreateRequest {
            project_realm: realm_id_typed.clone(),
            scope_ref,
            strand_id: private_route
                .as_ref()
                .map(|route| route.3.to_string())
                .unwrap_or(strand_id),
            track_name: "discussion".to_owned(),
            body: body.to_owned(),
            actor_account_id: account.actor_account_id.clone(),
            thread_root_id: None,
            sidecar_exchange: sidecar_exchange.cloned(),
        };
        let mut event = build_message_create_event(&request)?;
        apply_direct_reply_authority(&crypto_store, realm_id, &mut event)?;
        let plaintext =
            private_route.is_some() && client.private_reply_is_plaintext(&event).await?;
        if !plaintext && private_route.is_some() {
            crypto_store
                .ensure_sidecar_content_root(&event, &account, client.own_station()?)
                .await?;
        }
        apply_account_outbound_encryption(
            &crypto_store,
            plaintext,
            &mut event,
            sidecar_exchange,
            delivery,
        )?;
        let authored = savfox_channels::arkret::finalize_outbound_event(event)?;
        let key_ref = account
            .key_ref
            .as_ref()
            .context("runtime key is unavailable")?;
        let verification_method = account
            .verification_method
            .as_deref()
            .context("runtime verification method is unavailable")?;
        let frozen =
            garth::MessageAuthoringSession::from_authored_event(authored)?.sign_with(|event| {
                savfox_channels::arkret::sign_outbound_event_with_key(
                    event,
                    key_ref,
                    verification_method,
                )
                .map_err(|error| garth::Error::Protocol(error.to_string()))
            })?;
        match delivery {
            Some(delivery) => {
                delivery_store
                    .retain_checkpoint_submission(
                        delivery.checkpoint_id,
                        &conversation,
                        body,
                        frozen,
                    )
                    .await?
            }
            None => frozen,
        }
    };
    anyhow::ensure!(
        queued_message_matches_runtime(
            &frozen.request().submission.event,
            &account,
            &crypto_store,
        )?,
        "frozen producer submission no longer matches the configured runtime or encryption policy"
    );
    let queued = frozen.into_queued_submission();
    let event_id = queued.event_id.clone();
    let outbound =
        OutboundEngine::new(outbound_store, garth::SystemClock).with_readback_on_uncertainty();
    outbound
        .store()
        .mutate_outbound(move |queue| {
            if let Some(retained) = queue.get(&queued.event_id) {
                if retained.request() != &queued.request {
                    return Err(garth::Error::Protocol(
                        "checkpoint differs from retained signed reply".into(),
                    ));
                }
                // Preserve its original outcome, including withdrawn or read-only.
                Ok(())
            } else {
                queue.enqueue(queued, arkret_canonical::Timestamp::now())
            }
        })
        .await?;
    let options = arkret::http_client::ClientRequestOptions::default();
    loop {
        let client = service.current().await?;
        refresh_queued_replies(&outbound, &account, &crypto_store, &client).await?;
        let authority = garth::AuthorityClient::new(client.clone());
        match outbound
            .submit_next(&authority, &options, |request| {
                check_queued_publication(request, &account, &crypto_store, &client)
            })
            .await?
        {
            OutboundEngineOutcome::Committed { item, .. } if item.event_id() == &event_id => {
                if let Some(context) = sidecar_exchange {
                    SidecarExchangeStore::for_account(savfox_home, &channel.id, &account.id)
                        .record_response_commit(
                            &account.controller_account_id,
                            context,
                            item.submission.primary_event(),
                            item.commit().context("committed response has no Commit")?,
                        )?;
                }
                return Ok(event_id.to_string());
            }
            OutboundEngineOutcome::Rejected { item, reason_code }
                if item.event_id() == &event_id =>
            {
                anyhow::bail!("producer submission rejected: {reason_code}");
            }
            OutboundEngineOutcome::Failed { item, error, .. } if item.event_id() == &event_id => {
                anyhow::bail!("producer submission failed: {error}");
            }
            OutboundEngineOutcome::Retry { item, .. }
                if item.event_id() == &event_id
                    && item.status == garth::SendQueueStatus::AwaitingConfirmation =>
            {
                anyhow::bail!(
                    "previous Agent reply has an unknown outcome; awaiting an authenticated read of its original Event"
                );
            }
            OutboundEngineOutcome::Retry { item, delay } if item.event_id() == &event_id => {
                anyhow::bail!(
                    "producer submission remains durably queued for retry in {} ms",
                    delay.as_millis()
                );
            }
            OutboundEngineOutcome::Idle => {
                let snapshot = outbound.snapshot().await?;
                let item = snapshot
                    .items
                    .iter()
                    .find(|item| item.event_id() == &event_id)
                    .context("durable queue lost the producer submission")?;
                if item.status == garth::SendQueueStatus::Committed && item.commit().is_some() {
                    if let Some(context) = sidecar_exchange {
                        SidecarExchangeStore::for_account(savfox_home, &channel.id, &account.id)
                            .record_response_commit(
                                &account.controller_account_id,
                                context,
                                item.submission.primary_event(),
                                item.commit().expect("Commit checked"),
                            )?;
                    }
                    return Ok(event_id.to_string());
                }
                anyhow::bail!(
                    "producer submission is not committed; durable state is {:?}; attempts={}; transport_started={:?}",
                    item.status,
                    item.attempts,
                    item.transport_started
                );
            }
            _ => {}
        }
    }
}

fn apply_direct_reply_authority(
    crypto_store: &FileArkretCryptoStore,
    realm_id: &str,
    event: &mut arkret::Event,
) -> anyhow::Result<()> {
    if event.scope_ref.effective_scope_key()? != realm_id
        || !crypto_store.realm_is_direct_conversation(realm_id)?
    {
        return Ok(());
    }
    anyhow::ensure!(
        event.kind == arkret::EventKind::MessageCreate
            && event.scope_ref.effective_scope_key()? == realm_id
            && matches!(&event.scope_ref, arkret::ScopeRef::Realm { realm_id: scope } if scope.as_str() == realm_id),
        "Arkret direct reply must target its exact Realm message scope"
    );
    let binding = crypto_store
        .direct_conversation_binding_event_ref(realm_id)?
        .context("Arkret Direct Conversation is waiting for its accepted participant binding")?;
    anyhow::ensure!(
        event.authorization_ref.is_none()
            && !event
                .semantic_refs
                .iter()
                .any(|reference| reference.role == "direct_conversation_binding"),
        "Arkret reply already carries a participant authority"
    );
    event.authorization_ref = Some(
        arkret::AuthorizationRef::new(
            arkret_wire::AuthoritySourceId::DIRECT_CONVERSATION_PARTICIPANT_V1,
        )
        .map_err(anyhow::Error::msg)?,
    );
    event.semantic_refs.push(arkret::SemanticRef::new(
        binding.to_string(),
        "direct_conversation_binding",
    ));
    Ok(())
}

fn apply_account_outbound_encryption(
    crypto_store: &FileArkretCryptoStore,
    plaintext_sidecar: bool,
    event: &mut arkret::Event,
    sidecar_exchange: Option<&SidecarExchangeContext>,
    delivery: Option<&crate::arkret_delivery::DeliveryCorrelation>,
) -> anyhow::Result<()> {
    if plaintext_sidecar {
        anyhow::ensure!(
            sidecar_exchange.is_some() && event.payload.contains_key("content"),
            "expected private message"
        );
        let group = event.scope_ref.canonical_mls_group_id()?;
        let state = crypto_store.load()?;
        anyhow::ensure!(
            !state.mls_group_states.contains_key(group.as_str())
                && !state.mls_station_currents.contains_key(group.as_str()),
            "local private MLS activation conflicts with plaintext"
        );
        let metadata = build_user_facing_response_metadata(
            sidecar_exchange.context("missing private response")?,
        )?;
        event
            .payload
            .insert("metadata".into(), serde_json::to_value(metadata)?);
        return Ok(());
    }
    if sidecar_exchange.is_some() {
        anyhow::ensure!(
            crypto_store.has_sidecar_strategy(&event.scope_ref)?,
            "no local MLS group state with verified Sidecar protection for this private reply"
        );
    }
    if let Some(content_block) = event.payload.get("content").cloned() {
        match crypto_store.encrypt_content_block_for_scope(
            &event.scope_ref,
            &content_block,
            event,
        )? {
            ArkretEncryptOutcome::PlaintextAllowed => {}
            ArkretEncryptOutcome::Encrypted(encrypted_content) => {
                event.payload.remove("content");
                event.payload.insert(
                    "encrypted_content".to_owned(),
                    serde_json::to_value(encrypted_content.into_envelope())?,
                );
            }
            ArkretEncryptOutcome::MissingRequiredGroupState { realm_id, group_id } => {
                anyhow::bail!(
                    "Arkret realm '{realm_id}' requires E2EE but no local MLS group state exists for group '{group_id}'"
                );
            }
        }
    }
    let mut metadata_plaintext = arkret::MessageMetadata::default();
    if let Some(delivery) = delivery {
        metadata_plaintext.extra.insert(
            "delivery".to_owned(),
            json!({
                "checkpoint_id": delivery.checkpoint_id,
                "sequence": delivery.sequence,
                "source_event_id": delivery.source_event_id,
                "initiated_by": delivery.initiated_by.as_str(),
            }),
        );
    }
    if let Some(context) = sidecar_exchange {
        let sidecar = build_user_facing_response_metadata(context)?;
        metadata_plaintext.sidecar_exchange_binding = sidecar.sidecar_exchange_binding;
        metadata_plaintext.fields.extend(sidecar.fields);
        metadata_plaintext.extra.extend(sidecar.extra);
    }
    if metadata_plaintext.sidecar_exchange_binding.is_none()
        && metadata_plaintext.fields.is_empty()
        && metadata_plaintext.extra.is_empty()
    {
        return Ok(());
    }
    // An MLS exchange always protects both carriers with the same native group.
    match crypto_store.encrypt_message_metadata_for_scope(
        &event.scope_ref,
        &metadata_plaintext,
        event,
    )? {
        ArkretEncryptOutcome::Encrypted(encrypted_metadata) => {
            // Defense in depth: the binding must never surface in plaintext
            // metadata alongside the encrypted carrier.
            event.payload.remove("metadata");
            event.payload.insert(
                "encrypted_metadata".to_owned(),
                serde_json::to_value(encrypted_metadata.into_envelope())?,
            );
            Ok(())
        }
        ArkretEncryptOutcome::PlaintextAllowed if sidecar_exchange.is_some() => {
            anyhow::bail!("private reply cannot use Realm plaintext policy");
        }
        ArkretEncryptOutcome::PlaintextAllowed => {
            event.payload.insert(
                "metadata".to_owned(),
                serde_json::to_value(metadata_plaintext)?,
            );
            Ok(())
        }
        ArkretEncryptOutcome::MissingRequiredGroupState { realm_id, group_id } => {
            anyhow::bail!(
                "Arkret realm '{realm_id}' requires E2EE but no local MLS group state exists for group '{group_id}' (Sidecar exchange reply)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};

    use super::*;

    #[test]
    fn public_group_mention_triggers_only_the_complete_agent_account() {
        let account = make_account();
        let (_, source) = queued_message_fixture();
        let other_station = arkret::AccountId::new(
            account.actor_account_id.principal_id.clone(),
            arkret::DidCoreId::new("ak:did_core:web:other-station.example").unwrap(),
        );
        for (target, expected) in [
            (Some(account.actor_account_id.clone()), true),
            (Some(other_station), false),
            (Some(account.controller_account_id.clone()), false),
            (None, false),
        ] {
            let content = arkret::ContentBlock::text("@me/aa hello")
                .with_mentions(target.into_iter().map(arkret::Mention::new).collect())
                .unwrap();
            let event = ArkretInboundEvent {
                account_id: account.id.clone(),
                event_id: "mention-test".into(),
                realm_id: source.require_realm_id().unwrap().to_string(),
                scope_ref: source.scope_ref.clone(),
                chat_type: Some("group".into()),
                participant_count: Some(3),
                strand_id: None,
                sender_did: account.controller_account_id.principal_id.to_string(),
                sender_actor_id: None,
                body: content.body.clone(),
                thread_root_id: None,
                mentioned_account_ids: structured_mention_account_ids(&content),
                sidecar_exchange: None,
            };
            let mentioned = inbound_agent_is_mentioned(&event, &account);
            assert_eq!(mentioned, expected);
        }
    }

    #[test]
    fn own_station_host_runtime_generation_rejects_late_response_across_replace_and_stop() {
        let channel = "native-own-station-runtime-fence";
        let account = "agent-no-listener";
        let first = account_runtime_fence(channel, account);
        assert!(first());
        advance_account_runtime_generation(&task_key(channel, account));
        let replacement = account_runtime_fence(channel, account);
        assert!(!first());
        assert!(replacement());
        assert_eq!(stop_arkret_account_listeners(channel), 0);
        assert!(!replacement());
        let third = account_runtime_fence(channel, account);
        assert!(third());
        forget_arkret_account_runtime(channel, account);
        assert!(!first());
        assert!(!replacement());
        assert!(!third());
    }

    fn make_account() -> ArkretAccountConfig {
        ArkretAccountConfig {
            mode: savfox_channels::arkret::ArkretAccountMode::Agent,
            id: "support".into(),
            principal_id: "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".into(),
            actor_account_id: arkret::AccountId::new(
                arkret::DidCoreId::new(
                    "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                )
                .unwrap(),
                arkret::DidCoreId::new("ak:did_core:webvh:z6mkfixture:station.example").unwrap(),
            ),
            device_id: "ak:device:01904100-0000-7000-8000-000000000001".into(),
            key_ref: None,
            verification_method: None,
            authorized_event_ref: None,
            authority_commit_id: None,
            auth_base_url: "https://account.example/".to_owned(),
            signer_resolution_evidence_ref: None,
            current_signer_evidence: None,
            controller_account_id: arkret::AccountId::new(
                arkret::DidCoreId::new("ak:did_core:webvh:z6mkfixture:controller.example").unwrap(),
                arkret::DidCoreId::new("ak:did_core:webvh:z6mkfixture:controller-station.example")
                    .unwrap(),
            ),
            principal_control_realm_id: RealmId::from_event_id(&arkret::EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [0x11; 32],
            )),
            requested_scope: vec![
                ServiceOperationId::SELF_COMMITTED_EVENT_STREAM_SUBSCRIBE_V1.into(),
                ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1.into(),
                "ak.event.read".into(),
            ],
            listen: true,
            send: true,
        }
    }

    fn queued_message_fixture() -> (ArkretAccountConfig, arkret::Event) {
        let mut account = make_account();
        account.principal_id =
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned();
        account.actor_account_id = arkret::AccountId::new(
            DidCoreId::new(account.principal_id.clone()).unwrap(),
            DidCoreId::new("ak:did_core:web:station.example").unwrap(),
        );
        let method = "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        account.verification_method = Some(method.to_owned());
        account.authorized_event_ref =
            Some(EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [2; 32]).to_string());
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&[73; 32]);
        let jwk = arkret::signatures::JsonWebKey::from_ed25519_verifying_key(
            &signing_key.verifying_key(),
        );
        let root = arkret::build_agent_signer_evidence(
            DidCoreId::new(account.principal_id.clone()).unwrap(),
            arkret::DidUrl::new(method).unwrap(),
            serde_json::from_value(serde_json::to_value(jwk).unwrap()).unwrap(),
            arkret::StreamCommitId::from_digest([74; 32]),
            "2026-09-16T00:00:00.000Z".parse().unwrap(),
        )
        .unwrap();
        let reference = root.signer_evidence_ref().unwrap();
        account.authority_commit_id = Some(root.authority_commit_id.clone());
        account.signer_resolution_evidence_ref = Some(reference);
        account.current_signer_evidence = Some(arkret::KeyStateCurrentSignerEvidence {
            authenticated_signer_evidence: root,
        });
        let request = MessageCreateRequest {
            project_realm: realm_id(),
            scope_ref: arkret::ScopeRef::Realm {
                realm_id: realm_id(),
            },
            strand_id: arkret::StrandId::from_event_id(&EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [75; 32],
            ))
            .to_string(),
            track_name: "discussion".to_owned(),
            body: "frozen producer bytes".to_owned(),
            actor_account_id: account.actor_account_id.clone(),
            thread_root_id: None,
            sidecar_exchange: None,
        };
        let event = build_message_create_event(&request).unwrap();
        let mut authored = savfox_channels::arkret::finalize_outbound_event(event).unwrap();
        let signer = arkret::signatures::Ed25519DetachedJwsSigner::new(signing_key, method);
        savfox_channels::arkret::sign_outbound_event(&mut authored, &signer).unwrap();
        (account, authored.into_event())
    }

    fn presence_head_fixture() -> arkret::CommitStreamHead {
        arkret::CommitStreamHead {
            stream_ref: arkret::StreamRef::Realm {
                realm_id: realm_id(),
            },
            commit_id: arkret::StreamCommitId::from_digest([92; 32]),
            stream_position: 1,
        }
    }

    #[test]
    fn presence_shared_scope_requires_explicit_public_for_exact_accounts() {
        use arkret::exact_current_state::{
            ExactCurrentState, ExactCurrentStateReadResponseBody, NeverWrittenExactCurrentSelector,
        };
        let (account, _) = queued_message_fixture();
        let head = presence_head_fixture();
        let selector =
            arkret::AgentInteractionExactCurrentSelector::new(account.actor_account_id.clone());
        let mut entry = arkret::CurrentAgentInteraction {
            selector: selector.clone(),
            revision: arkret::CurrentRevision {
                commit_id: head.commit_id.clone(),
                stream_position: head.stream_position,
            },
            value: arkret::AgentInteractionCurrentValue {
                controller_account_id: account.controller_account_id.clone(),
                interaction_mode: arkret::AgentInteractionMode::Public,
            },
        };
        let outcome = |entry| ExactCurrentStateReadResponseBody::Present {
            attribution: None,

            governance_generation: 1,
            effective_stream_head: head.clone(),
            current_state: ExactCurrentState::AgentInteraction(entry),
        };
        assert_eq!(
            public_presence_head_from_verified_read(Ok(outcome(entry.clone())), &account).unwrap(),
            Some(head.clone())
        );
        entry.value.interaction_mode = arkret::AgentInteractionMode::Private;
        assert!(
            public_presence_head_from_verified_read(Ok(outcome(entry.clone())), &account)
                .unwrap()
                .is_none()
        );
        entry.value.interaction_mode = arkret::AgentInteractionMode::Public;
        entry.selector.agent_account_id.station_id =
            DidCoreId::new("ak:did_core:web:foreign.example").unwrap();
        assert!(
            public_presence_head_from_verified_read(Ok(outcome(entry.clone())), &account)
                .unwrap()
                .is_none()
        );
        entry.selector = selector.clone();
        entry.value.controller_account_id.station_id =
            DidCoreId::new("ak:did_core:web:foreign.example").unwrap();
        assert!(
            public_presence_head_from_verified_read(Ok(outcome(entry)), &account)
                .unwrap()
                .is_none()
        );
        let absent = ExactCurrentStateReadResponseBody::NeverWritten {
            governance_generation: 1,
            effective_stream_head: head,
            selector: NeverWrittenExactCurrentSelector::AgentInteraction(selector),
        };
        assert!(
            public_presence_head_from_verified_read(Ok(absent), &account)
                .unwrap()
                .is_none()
        );
        let unknown = Err(garth::Error::Protocol(
            "current cut is unavailable".to_owned(),
        ));
        assert!(public_presence_head_from_verified_read(unknown, &account).is_err());
    }

    #[test]
    fn presence_direct_scope_requires_accepted_exact_controller_pair() {
        let (account, _) = queued_message_fixture();
        let head = presence_head_fixture();
        let pair_key = arkret::Hash::new(format!("sha256:{}", "12".repeat(32))).unwrap();
        let event = |byte| EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [byte; 32]);
        let payload = arkret::DirectConversationBoundPayload {
            pair_key: pair_key.clone(),
            unordered_participant_ids: vec![
                arkret::ActorId::account(account.actor_account_id.clone()),
                arkret::ActorId::account(account.controller_account_id.clone()),
            ],
            main_strand_id: arkret::StrandId::from_event_id(&event(90)),
            founding_unit_digest: pair_key.clone(),
            authorization_basis: arkret::DirectConversationAuthorizationBasis {
                kind: arkret::DirectConversationAuthorizationKind::AgentController,
                event_refs: vec![event(91), event(92)],
            },
            initial_exact_pair_group_state_ref: event(93),
        };
        let mut value = arkret::DirectConversationBindingCurrentValue {
            binding_event_ref: event(94),
            binding: payload,
        };
        let row = |value| arkret::CurrentState::Value {
            selector: arkret::CurrentSelector::DirectConversationBinding {
                pair_key: pair_key.clone(),
            },
            revision: arkret::CurrentRevision {
                commit_id: head.commit_id.clone(),
                stream_position: head.stream_position,
            },
            value,
        };
        let public = arkret::CurrentState::Value {
            selector: arkret::CurrentSelector::AgentInteraction {
                agent_account_id: account.actor_account_id.clone(),
            },
            revision: arkret::CurrentRevision {
                commit_id: head.commit_id.clone(),
                stream_position: head.stream_position,
            },
            value: serde_json::json!({
                "controller_account_id":account.controller_account_id,
                "interaction_mode":"public",
            }),
        };
        let direct = |entries: &[arkret::CurrentState]| {
            direct_presence_head_from_verified_cut(
                entries,
                std::slice::from_ref(&head),
                &realm_id(),
                &account,
            )
        };
        assert_eq!(
            direct(&[public.clone(), row(serde_json::to_value(&value).unwrap())]).unwrap(),
            Some(head.clone()),
        );
        assert!(direct(std::slice::from_ref(&public)).unwrap().is_none());
        assert!(direct(&[]).unwrap().is_none());
        let mut foreign = account.controller_account_id.clone();
        foreign.station_id = DidCoreId::new("ak:did_core:web:foreign.example").unwrap();
        value.binding.unordered_participant_ids[1] = arkret::ActorId::account(foreign);
        assert!(
            direct(&[public.clone(), row(serde_json::to_value(&value).unwrap())])
                .unwrap()
                .is_none()
        );
        value.binding.unordered_participant_ids[1] =
            arkret::ActorId::account(account.controller_account_id.clone());
        value.binding.authorization_basis.kind =
            arkret::DirectConversationAuthorizationKind::AcceptedContact;
        assert!(
            direct(&[public.clone(), row(serde_json::to_value(&value).unwrap())])
                .unwrap()
                .is_none()
        );
        value.binding.unordered_participant_ids.clear();
        assert!(direct(&[public, row(serde_json::to_value(&value).unwrap())]).is_err());
    }

    #[test]
    fn presence_runtime_observation_rejects_expiry_other_account_and_replaced_key() {
        // Qualified-overlay predicate unit inputs only; ordinary public issuance supplies none.
        let (mut account, _) = queued_message_fixture();
        let authorization = EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [95; 32]);
        account.authorized_event_ref = Some(authorization.to_string());
        let mut observation = arkret::AgentParticipationObservation {
            agent_account: account.actor_account_id.clone(),
            controller_account: account.controller_account_id.clone(),
            grant_ref: arkret::SessionGrantRef::new(
                account.actor_account_id.station_id.clone(),
                arkret::SessionGrantId::new(
                    "ak:session_grant:01904100-0000-7000-8000-000000000001",
                )
                .unwrap(),
            ),
            agent_key_authorization_ref: authorization,
            verification_method: arkret::DidUrl::new(account.verification_method.clone().unwrap())
                .unwrap(),
            session_id: "presence-observation".to_owned(),
            observed_at: arkret_canonical::Timestamp::now(),
            expires_at: arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(5),
            entries: vec![],
        };
        assert!(presence_observation_matches_runtime(&observation, &account));
        observation.expires_at = arkret_canonical::Timestamp::now();
        assert!(!presence_observation_matches_runtime(
            &observation,
            &account
        ));
        observation.expires_at =
            arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(5);
        observation.observed_at =
            arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(1);
        assert!(!presence_observation_matches_runtime(
            &observation,
            &account
        ));
        observation.observed_at = arkret_canonical::Timestamp::now();
        observation.controller_account.station_id =
            DidCoreId::new("ak:did_core:web:foreign.example").unwrap();
        assert!(!presence_observation_matches_runtime(
            &observation,
            &account
        ));
        observation.controller_account = account.controller_account_id.clone();
        observation.agent_key_authorization_ref =
            EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [96; 32]);
        assert!(!presence_observation_matches_runtime(
            &observation,
            &account
        ));
    }

    #[test]
    fn durable_reply_observation_suppresses_tightened_missing_expired_and_wrong_owner() {
        // Qualified-overlay predicate unit inputs only; this does not prove production supply.
        let (account, event) = queued_message_fixture();
        let mut observation = arkret::AgentParticipationObservation {
            agent_account: account.actor_account_id.clone(),
            controller_account: account.controller_account_id.clone(),
            grant_ref: arkret::SessionGrantRef::new(
                account.actor_account_id.station_id.clone(),
                arkret::SessionGrantId::new(
                    "ak:session_grant:01904100-0000-7000-8000-000000000001",
                )
                .unwrap(),
            ),
            agent_key_authorization_ref: EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [2; 32],
            ),
            verification_method: arkret::DidUrl::new(account.verification_method.clone().unwrap())
                .unwrap(),
            session_id: "runtime-observation".to_owned(),
            observed_at: arkret_canonical::Timestamp::now(),
            expires_at: arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(5),
            entries: vec![arkret::AgentParticipationView {
                target_scope: arkret::ParticipationScope::Realm {
                    realm_id: event.require_realm_id().unwrap().clone(),
                },
                selection: arkret::ParticipationBits::ALL,
                version: 1,
                next_replace_input: Some(arkret::ParticipationNextReplaceInput {
                    expected_version: 1,
                }),
            }],
        };
        let observed_reply_allowed =
            |event: &arkret::Event,
             account: &ArkretAccountConfig,
             obs: &arkret::AgentParticipationObservation| {
                message_strand(event).ok().and_then(|strand| {
                    observed_message_selection(
                        account,
                        obs,
                        &event.require_realm_id().unwrap(),
                        &event.scope_ref,
                        &strand,
                    )
                }) == Some(true)
            };
        assert!(observed_reply_allowed(&event, &account, &observation));
        let mut tightened = observation.clone();
        tightened.entries[0].selection = arkret::ParticipationBits::NONE;
        tightened.entries[0].version = 2;
        tightened.entries[0]
            .next_replace_input
            .as_mut()
            .unwrap()
            .expected_version = 2;
        assert!(!observed_reply_allowed(&event, &account, &tightened));
        // A participation record at the final version remains readable even
        // though the SDK omits the input for a subsequent replacement. Reply
        // permission must still follow its selection, not replace availability.
        let mut exhausted = observation.clone();
        exhausted.entries[0].version = i64::MAX as u64;
        exhausted.entries[0].next_replace_input = None;
        let wire = serde_json::to_value(&exhausted.entries[0]).unwrap();
        assert!(wire.get("next_replace_input").is_none());
        exhausted.entries[0] = serde_json::from_value(wire).unwrap();
        assert!(observed_reply_allowed(&event, &account, &exhausted));
        exhausted.entries[0].selection = arkret::ParticipationBits::NONE;
        assert!(!observed_reply_allowed(&event, &account, &exhausted));
        let mut missing = observation.clone();
        missing.entries.clear();
        assert!(!observed_reply_allowed(&event, &account, &missing));
        let mut expired = observation.clone();
        expired.expires_at = arkret_canonical::Timestamp::now();
        assert!(!observed_reply_allowed(&event, &account, &expired));
        observation.controller_account.station_id =
            DidCoreId::new("ak:did_core:web:other.example").unwrap();
        assert!(!observed_reply_allowed(&event, &account, &observation));
    }

    #[tokio::test]
    async fn accepted_mls_dependency_error_keeps_original_durable_delivery_until_replay_success() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("account-inbox.json");
        let store = garth::FileStore::open(&path).unwrap();
        let (account, event) = queued_message_fixture();
        let scope = garth::CursorScope::Account {
            service_id: Some(account.actor_account_id.station_id.clone()),
            actor_id: event.actor_id.clone(),
            device_id: arkret::DeviceId::new("ak:device:01964139-0000-7000-8000-000000000001")
                .unwrap(),
        };
        // This fixture tests the actual inbox settlement barrier, not Station
        // authority. The separate RFC fixture supplies historical MLS proof.
        let payload = vec![ClientEvent::Event(Box::new(event))];
        let bytes = serde_json::to_value(&payload).unwrap();
        let id = store
            .commit(
                scope.clone(),
                Some("original-account-cursor".to_owned()),
                payload,
            )
            .await
            .unwrap();
        assert!(
            !settle_account_delivery(
                &store,
                id,
                0,
                Err(anyhow::anyhow!(
                    "accepted MLS predecessor dependency unavailable"
                ))
            )
            .await
            .unwrap()
        );
        drop(store);
        let reopened = garth::FileStore::open(&path).unwrap();
        let pending = reopened.pending(1).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, id);
        assert_eq!(pending[0].scope, scope);
        assert_eq!(
            pending[0].cursor.as_deref(),
            Some("original-account-cursor")
        );
        assert_eq!(pending[0].attempts, 1);
        assert_eq!(
            pending[0].error_class,
            Some(garth::DeliveryErrorClass::Processing)
        );
        assert_eq!(serde_json::to_value(&pending[0].payload).unwrap(), bytes);
        assert!(
            settle_account_delivery(&reopened, id, pending[0].attempts, Ok(()))
                .await
                .unwrap()
        );
        assert!(reopened.pending(1).await.unwrap().is_empty());
        drop(reopened);
        assert!(
            garth::FileStore::open(path)
                .unwrap()
                .pending(1)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn queued_submission_verifies_current_key_even_when_method_is_unchanged() {
        let home = tempfile::tempdir().unwrap();
        let crypto = FileArkretCryptoStore::for_account(home.path(), "support", "agent-account")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let (mut account, event) = queued_message_fixture();
        assert!(queued_message_matches_runtime(&event, &account, &crypto).unwrap());
        let other_key = ed25519_dalek::SigningKey::from_bytes(&[76; 32]);
        let jwk =
            arkret::signatures::JsonWebKey::from_ed25519_verifying_key(&other_key.verifying_key());
        let evidence = account.current_signer_evidence.as_mut().unwrap();
        evidence.authenticated_signer_evidence.public_key_jwk =
            serde_json::from_value(serde_json::to_value(jwk).unwrap()).unwrap();
        account.signer_resolution_evidence_ref = Some(
            evidence
                .authenticated_signer_evidence
                .signer_evidence_ref()
                .unwrap(),
        );
        assert!(!queued_message_matches_runtime(&event, &account, &crypto).unwrap());
    }

    #[test]
    fn queued_submission_rejects_another_station_and_an_unsigned_event() {
        let home = tempfile::tempdir().unwrap();
        let crypto = FileArkretCryptoStore::for_account(home.path(), "support", "agent-account")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let (account, mut event) = queued_message_fixture();
        let mut other_account = account.clone();
        other_account.actor_account_id.station_id =
            DidCoreId::new("ak:did_core:web:other-station.example").unwrap();
        assert!(!queued_message_matches_runtime(&event, &other_account, &crypto).unwrap());
        event.producer_proof = None;
        assert!(!queued_message_matches_runtime(&event, &account, &crypto).unwrap());
    }

    /// Signed consume receipt every `KeyPackagesConsumeResponseBody` now carries.
    fn consume_receipt_fixture(
        claim_id: &str,
        keypackage_ref: &str,
    ) -> arkret::KeyPackageConsumeReceipt {
        let device_verification_method = "did:web:station.example#key-1";
        arkret::KeyPackageConsumeReceipt {
            domain: arkret::NonEmptyString::new("ak.keypackage.consume_receipt.v1").unwrap(),
            request_digest: arkret::Hash::new(format!("sha256:{}", "22".repeat(32))).unwrap(),
            recipient_durable_receipt: arkret::RecipientMlsDurableReceipt {
                claim_id: arkret::identifiers::KeypackageClaimId::new(claim_id.to_owned()).unwrap(),
                domain: arkret::NonEmptyString::new("ak.mls.recipient_durable_receipt.v1").unwrap(),
                claim_request_id: arkret::Base64UrlString::new("Y2xhaW0tcmVxdWVzdC1pZC0x").unwrap(),
                keypackage_ref: arkret::NonEmptyString::new(keypackage_ref).unwrap(),
                recipient: arkret::RecipientMlsDurableSigner::Device {
                    recipient_account_id: arkret::AccountId::new(
                        actor_id(),
                        arkret::DidCoreId::new("ak:did_core:web:station.example".to_owned())
                            .unwrap(),
                    ),
                    recipient_device_id: arkret::DeviceId::new(
                        "ak:device:01904100-0000-7000-8000-000000000006".to_owned(),
                    )
                    .unwrap(),
                    device_verification_method: arkret::DidUrl::new(
                        device_verification_method.to_owned(),
                    )
                    .unwrap(),
                },
                recipient_id: arkret::DidCoreId::new("ak:did_core:web:station.example".to_owned())
                    .unwrap(),
                effective_scope: arkret::ScopeRef::Realm {
                    realm_id: realm_id(),
                },
                mls_epoch: 1,
                welcome_ref: arkret::identifiers::MlsWelcomeDeliveryId::new(
                    "ak:mls_welcome_delivery:01904100-0000-7000-8000-000000000007",
                )
                .unwrap(),
                welcome_digest: arkret::Hash::new(format!("sha256:{}", "11".repeat(32))).unwrap(),
                durable_at: arkret_canonical::Timestamp::now(),
                signature: arkret::KeyOperationSignature {
                    kid: arkret::NonEmptyString::new(device_verification_method).unwrap(),
                    signature_algorithm: Some(arkret::NonEmptyString::new("Ed25519").unwrap()),
                    signature: arkret::Base64UrlString::new("c2lnbmF0dXJl").unwrap(),
                },
            },
            consumed_at: arkret_canonical::Timestamp::now(),
            signature: arkret::KeyOperationSignature {
                kid: arkret::NonEmptyString::new(device_verification_method).unwrap(),
                signature_algorithm: Some(arkret::NonEmptyString::new("Ed25519").unwrap()),
                signature: arkret::Base64UrlString::new("c2lnbmF0dXJl").unwrap(),
            },
        }
    }

    #[test]
    fn pending_welcome_consume_accepts_only_its_own_receipt_binding() {
        let claim_id = "ak:keypackage_claim:01904100-0000-7000-8000-000000000008";
        let keypackage_ref = &format!("sha256:{}", "a1".repeat(32));
        let mut consume_receipt = consume_receipt_fixture(claim_id, keypackage_ref);
        let request = consume_receipt.recipient_durable_receipt.clone();
        consume_receipt.request_digest =
            arkret::Hash::new(arkret::canonical::canonical_sha256(&request).unwrap()).unwrap();
        use ed25519_dalek::Signer as _;
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&[53; 32]);
        let signature = signing_key.sign(&consume_receipt.canonical_signing_bytes().unwrap());
        consume_receipt.signature.signature =
            arkret::Base64UrlString::new(arkret::canonical::base64url_encode(signature.to_bytes()))
                .unwrap();
        let mut outcome = KeyPackagesConsumeResponseBody {
            consume_receipt: arkret::KeyPackageConsumeReceiptProjection::from_receipt(
                &consume_receipt,
            ),
            consume_signing_key: arkret::KeyPackageConsumeSigningKey {
                verification_method: arkret::DidUrl::new(consume_receipt.signature.kid.to_string())
                    .unwrap(),
                public_key_base64url: arkret::Base64UrlString::new(
                    arkret::canonical::base64url_encode(signing_key.verifying_key().as_bytes()),
                )
                .unwrap(),
            },
        };
        assert!(consume_outcome_acknowledges_binding(&outcome, &request));
        let mut other = request.clone();
        other.keypackage_ref =
            arkret::NonEmptyString::new(arkret::canonical::sha256_digest(b"another-keypackage"))
                .unwrap();
        assert!(!consume_outcome_acknowledges_binding(&outcome, &other));
        let mut other = request.clone();
        other.claim_id = arkret::identifiers::KeypackageClaimId::new(
            "ak:keypackage_claim:01904100-0000-7000-8000-000000000009",
        )
        .unwrap();
        assert!(!consume_outcome_acknowledges_binding(&outcome, &other));
        let mut other = request.clone();
        other.mls_epoch += 1;
        assert!(!consume_outcome_acknowledges_binding(&outcome, &other));
        outcome.consume_signing_key.public_key_base64url =
            arkret::Base64UrlString::new(arkret::canonical::base64url_encode([7; 32])).unwrap();
        assert!(!consume_outcome_acknowledges_binding(&outcome, &request));
    }

    #[test]
    fn account_sync_extracts_strongly_typed_mls_commit_event() {
        let realm_id = realm_id();
        use arkret_test_kit::pcr_genesis::{HumanPcrFixtureInput, HumanPcrOriginalsFixture};
        let founder = HumanPcrOriginalsFixture::webvh(HumanPcrFixtureInput {
            station_id: &principal_server_id(),
            endpoint: &url::Url::parse("https://principal.example/").unwrap(),
            root_seed: [1; 32],
            next_root_seed: [2; 32],
            device_seed: [7; 32],
            device_hpke_private_key: [8; 32],
            device_id: "ak:device:01904100-0000-7000-8000-000000000006"
                .parse()
                .unwrap(),
            genesis_salt: arkret_wire::GenesisSalt::new(arkret::canonical::base64url_encode(
                [3; 32],
            ))
            .unwrap(),
            created_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        })
        .unwrap();
        let actor = arkret::ActorId::account(founder.account);
        let identity = arkret::mls::ArkretMlsIdentity::new_human_device(
            actor.clone(),
            founder.device_id,
            arkret::mls::ArkretMlsSigner::from_ed25519_signing_key(founder.device_signing_key),
        )
        .unwrap()
        .with_endpoint_auth_bundle(founder.endpoint_auth_bundle)
        .unwrap();
        let mut group = identity
            .create_group(&arkret::ScopeRef::Realm {
                realm_id: realm_id.clone(),
            })
            .unwrap();
        let base_ref =
            arkret::EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [0x01; 32]);
        // Model accepted creator attribution for this payload parsing fixture.
        // Native authorization is tested at its separate admission boundary.
        group
            .install_local_creator_binding(
                actor,
                Some(arkret::EventId::from_digest(
                    arkret::canonical::DigestSuite::Sha256,
                    [0x12; 32],
                )),
            )
            .unwrap();
        let governance_binding = arkret::MlsGovernanceBindingPayload::realm(
            realm_id,
            Some(base_ref.clone()),
            0,
            group.epoch() + 1,
            0,
        )
        .unwrap();
        let commit = group
            .self_update_commit_with_governance_binding(&governance_binding)
            .unwrap();
        let (info, tree) = group
            .pending_public_group_state_bytes(&commit, &governance_binding)
            .unwrap();
        let reference = |bytes: &[u8]| {
            arkret::BlobRef::new(format!(
                "ak:blob:{}",
                arkret::canonical::sha256_digest(bytes)
            ))
            .unwrap()
        };
        let payload = arkret::MlsCommitPayload::new(
            base_ref,
            0,
            &commit,
            governance_binding,
            reference(&info),
            reference(&tree),
        )
        .unwrap();
        let event_ref =
            arkret::EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [0x11; 32]);
        let value = json!({
            "kind": "ak.mls.commit",
            "event_id": event_ref.to_string(),
            "payload": payload,
        });
        let mut commits = Vec::new();
        collect_typed_mls_commit_events(&value, 8, &mut commits);

        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].0, event_ref);
        assert_eq!(commits[0].1.next_epoch(), 1);
        assert_eq!(commits[0].1.commit_base64url(), commit.commit);
    }

    #[test]
    fn forgetting_unbound_account_keeps_replacement_diagnostic() {
        let channel = ArkretChannelConfig {
            id: "diagnostic-replacement-channel".to_owned(),
            base_url: "http://127.0.0.1:1".to_owned(),
            service_id: None,
            delivery_mode: "interactive_chat".to_owned(),
            accounts: Vec::new(),
        };
        let old = make_account();
        let mut replacement = make_account();
        replacement.id = "replacement".to_owned();
        {
            let mut state = runtime_state().lock().expect("runtime state lock");
            state.diagnostics.insert(
                task_key(&channel.id, &old.id),
                ArkretListenerDiagnostic::new(&channel, &old),
            );
            state.diagnostics.insert(
                task_key(&channel.id, &replacement.id),
                ArkretListenerDiagnostic::new(&channel, &replacement),
            );
        }

        forget_arkret_account_runtime(&channel.id, &old.id);

        let diagnostics = arkret_account_runtime_diagnostics(&channel.id);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].get("account_id").and_then(Value::as_str),
            Some("replacement")
        );
        forget_arkret_account_runtime(&channel.id, &replacement.id);
    }

    #[tokio::test]
    async fn controlled_listener_auth_failure_retries_and_recovers() {
        let channel = ArkretChannelConfig {
            id: "fake-recovery-channel".to_owned(),
            base_url: "http://127.0.0.1:1".to_owned(),
            service_id: None,
            delivery_mode: "interactive_chat".to_owned(),
            accounts: Vec::new(),
        };
        let account = make_account();
        let key = task_key(&channel.id, &account.id);
        runtime_state()
            .lock()
            .expect("runtime state lock")
            .diagnostics
            .insert(
                key.clone(),
                ArkretListenerDiagnostic::new(&channel, &account),
            );
        let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let attempts_for_run = Arc::clone(&attempts);
        let channel_for_run = channel.clone();
        let account_for_run = account.clone();
        let task = tokio::spawn(run_account_listener_retry_loop(
            channel.id.clone(),
            account.id.clone(),
            move || {
                let attempt =
                    attempts_for_run.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let channel = channel_for_run.clone();
                let account = account_for_run.clone();
                async move {
                    if attempt == 1 {
                        record_listener_failure(
                            &channel,
                            &account,
                            "authentication_error",
                            "fake service rejected credentials",
                        );
                    } else {
                        record_listener_phase(&channel, &account, "subscribing");
                        std::future::pending::<()>().await;
                    }
                }
            },
        ));

        let retry_observed = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            loop {
                if arkret_account_runtime_diagnostics(&channel.id)
                    .iter()
                    .any(|diagnostic| {
                        diagnostic.get("phase").and_then(Value::as_str) == Some("retry_wait")
                            && diagnostic
                                .get("last_error")
                                .and_then(Value::as_str)
                                .is_some_and(|error| error.contains("fake service"))
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            retry_observed.is_ok(),
            "authentication retry was not reported"
        );

        let recovered = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if arkret_account_runtime_diagnostics(&channel.id)
                    .iter()
                    .any(|diagnostic| {
                        diagnostic.get("phase").and_then(Value::as_str) == Some("subscribing")
                            && diagnostic.get("attempt").and_then(Value::as_u64) == Some(2)
                            && diagnostic.get("last_error").is_some_and(Value::is_null)
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        task.abort();
        runtime_state()
            .lock()
            .expect("runtime state lock")
            .diagnostics
            .remove(&key);

        assert!(
            recovered.is_ok(),
            "listener did not recover on the next attempt"
        );
    }

    #[test]
    fn encrypted_account_self_echo_is_identified_before_mls_decrypt() {
        let account = make_account();

        let own = account.actor_account_id.clone();
        assert!(account.is_own_actor(Some(&arkret::ActorId::account(own.clone()))));
        let mut other = own.clone();
        other.station_id = arkret::DidCoreId::new("ak:did_core:web:other.example").unwrap();
        assert!(!account.is_own_actor(Some(&arkret::ActorId::account(other))));
        let mut changed = own.clone();
        changed.principal_id =
            arkret::DidCoreId::new(own.principal_id.as_str().replace("Uje", "uje")).unwrap();
        assert!(!account.is_own_actor(Some(&arkret::ActorId::account(changed))));
        assert!(!account.is_own_actor(Some(&arkret::ActorId::service(own.principal_id))));
        assert!(!account.is_own_actor(None));
    }

    #[test]
    fn initial_account_catchup_selects_history_baseline_mode() {
        let initial = ClientEvent::AccountUpdates(garth::AccountUpdateContext {
            initial_catchup: true,
            ..Default::default()
        });
        let ClientEvent::AccountUpdates(mut live_context) = initial.clone() else {
            unreachable!();
        };
        live_context.initial_catchup = false;
        let live = ClientEvent::AccountUpdates(live_context);

        let initial_mode = account_inbound_mode(&[initial]);
        assert_eq!(initial_mode, AccountInboundMode::Baseline);
        assert!(initial_mode.suppresses_agent_dispatch());
        assert_eq!(account_inbound_mode(&[live]), AccountInboundMode::Trigger);
    }

    #[test]
    fn agent_scope_typed_refresh_and_bare_stream_reasons_reach_diagnostics() {
        let account = make_account();
        let channel = ArkretChannelConfig {
            id: format!("scope-reasons-{}", uuid::Uuid::now_v7()),
            base_url: "https://arkret.example.org".to_owned(),
            service_id: None,
            delivery_mode: "interactive_chat".to_owned(),
            accounts: vec![account.clone()],
        };
        let key = task_key(&channel.id, &account.id);
        runtime_state().lock().unwrap().diagnostics.insert(
            key.clone(),
            ArkretListenerDiagnostic::new(&channel, &account),
        );
        for reason in [
            "agent_key_scope_reauthorization_required",
            "agent_session_scope_refresh_required",
        ] {
            let api_error = garth::Error::Api {
                status: 412,
                retry_after: None,
                error: Box::new(
                    arkret::Problem::from_code("failed_precondition", "rejected")
                        .with_extension("reason_code", json!(reason)),
                ),
            };
            record_listener_service_failure(
                &channel,
                &account,
                "authentication_error",
                &api_error,
                transport_service_reason(&api_error),
            );
            assert_eq!(
                runtime_state().lock().unwrap().diagnostics[&key]
                    .last_reason_code
                    .as_deref(),
                Some(reason)
            );
            let message_encoded_error = garth::Error::Api {
                status: 412,
                retry_after: None,
                error: Box::new(arkret::Problem::from_code(
                    "failed_precondition",
                    format!("reason_code={reason}; rejected"),
                )),
            };
            record_listener_service_failure(
                &channel,
                &account,
                "authentication_error",
                &message_encoded_error,
                transport_service_reason(&message_encoded_error),
            );
            assert_eq!(
                runtime_state().lock().unwrap().diagnostics[&key]
                    .last_reason_code
                    .as_deref(),
                Some(reason)
            );
            let error = anyhow::Error::new(api_error);
            assert_eq!(listener_service_reason(&error), Some(reason));
            record_listener_service_failure(
                &channel,
                &account,
                "subscribe_error",
                &error,
                listener_service_reason(&error),
            );
            assert_eq!(
                runtime_state().lock().unwrap().diagnostics[&key]
                    .last_reason_code
                    .as_deref(),
                Some(reason)
            );
            let wire_reason: Option<String> = None;
            record_listener_service_failure(
                &channel,
                &account,
                "unauthorized",
                "rejected",
                wire_reason.as_deref(),
            );
            assert_eq!(
                runtime_state().lock().unwrap().diagnostics[&key]
                    .last_reason_code
                    .as_deref(),
                None
            );
        }
        let details_win = garth::Error::Api {
            status: 412,
            retry_after: None,
            error: Box::new(
                arkret::Problem::from_code(
                    "failed_precondition",
                    "reason_code=agent_session_scope_refresh_required; rejected",
                )
                .with_extension(
                    "reason_code",
                    json!("agent_key_scope_reauthorization_required"),
                ),
            ),
        };
        assert_eq!(
            transport_service_reason(&details_win),
            Some("agent_key_scope_reauthorization_required")
        );
        let generic = garth::Error::Protocol(
            "reason_code=agent_key_scope_reauthorization_required; rejected".to_owned(),
        );
        assert_eq!(transport_service_reason(&generic), None);
        runtime_state().lock().unwrap().diagnostics.remove(&key);
    }

    #[test]
    fn agent_scope_refreshed_grant_preserves_exact_runtime_identity_and_scope() {
        let mut account = make_account();
        account.principal_id =
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned();
        account.requested_scope = savfox_channels::arkret::default_agent_runtime_scope().unwrap();
        account.actor_account_id = arkret::AccountId::new(
            DidCoreId::new(account.principal_id.clone()).unwrap(),
            DidCoreId::new("ak:did_core:webvh:z6mkfixture:service.example").unwrap(),
        );
        let fixture_key = ed25519_dalek::SigningKey::from_bytes(&[17; 32]);
        let public = arkret::signatures::JsonWebKey::from_ed25519_verifying_key(
            &fixture_key.verifying_key(),
        );
        let public = arkret::CanonicalSessionPublicJwk::new(
            arkret_canonical::canonical_json_string(&public).unwrap(),
        )
        .unwrap();
        let mut state = garth::SessionGrantState {
            account_id: arkret::AccountId::new(
                DidCoreId::new(account.principal_id.clone()).unwrap(),
                DidCoreId::new("ak:did_core:webvh:z6mkfixture:service.example").unwrap(),
            ),
            device_id: None,
            grant_ref: arkret::SessionGrantRef::new(
                account.actor_account_id.station_id.clone(),
                arkret::SessionGrantId::new(
                    "ak:session_grant:01904100-0000-7000-8000-000000000001",
                )
                .unwrap(),
            ),
            session_grant: arkret::SessionGrantSecret::from_bytes([17; 32]),
            expires_at: arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(5),
            audience_id: DidCoreId::new("ak:did_core:webvh:z6mkfixture:service.example").unwrap(),
            granted_scope: account
                .requested_scope
                .iter()
                .filter(|action| ServiceOperationId::from_wire(action).is_some())
                .cloned()
                .collect(),
            session_public_key: public.as_str().to_owned(),
            dpop_jkt: public.thumbprint_sha256().unwrap(),
            pending_refresh: None,
        };
        let granted_operations = state.granted_scope.clone();
        let read = ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1;
        assert!(
            !state
                .granted_scope
                .iter()
                .any(|action| action == "ak.event.read")
        );
        assert!(
            !state
                .granted_scope
                .iter()
                .any(|action| action == "ak.message.create")
        );
        assert!(refreshed_grant_matches_account(&state, &account, read));
        let unrequested = ServiceOperationId::ALL
            .iter()
            .find(|operation| {
                !account
                    .requested_scope
                    .iter()
                    .any(|action| action == operation.as_str())
            })
            .expect("an unrelated registered operation")
            .as_str();
        // A grant that came back without the scope the action needs proves
        // nothing about that action.
        assert!(!refreshed_grant_matches_account(
            &state,
            &account,
            unrequested
        ));

        state.granted_scope.push(unrequested.to_owned());
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.granted_scope = granted_operations.clone();
        state
            .granted_scope
            .retain(|action| action != ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1);
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.granted_scope = granted_operations.clone();
        state.expires_at = arkret_canonical::Timestamp::now() - jiff::SignedDuration::from_secs(1);
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.expires_at = arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(5);

        state.granted_scope.clear();
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.granted_scope = granted_operations;
        state.device_id =
            Some(DeviceId::new("ak:device:01904100-0000-7000-8000-000000000099").unwrap());
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.device_id = None;
        state.audience_id = DidCoreId::new("ak:did_core:webvh:z6mkfixture:other.example").unwrap();
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.audience_id = account.actor_account_id.station_id.clone();
        state.account_id.station_id =
            DidCoreId::new("ak:did_core:webvh:z6mkfixture:other.example").unwrap();
        assert!(!refreshed_grant_matches_account(&state, &account, read));
        state.account_id.station_id = account.actor_account_id.station_id.clone();
        state.account_id.principal_id =
            DidCoreId::new("ak:did_core:webvh:z6mkfixture:other.example").unwrap();
        assert!(!refreshed_grant_matches_account(&state, &account, read));
    }

    #[tokio::test]
    async fn sidecar_reply_fails_closed_before_any_outbound_side_effect() {
        let home = std::env::temp_dir().join(format!(
            "savfox-arkret-sidecar-runtime-gate-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let context = SidecarExchangeContext {
            exchange_id: "01904100-0000-7000-8000-0000000000aa".to_owned(),
            request_event_id: "ak:event:01904100-0000-8000-8000-000000000031".to_owned(),
            coordinator_assignment_event_id: None,
        };
        let error = send_to_arkret_account(
            &home,
            realm_id().as_str(),
            Some("ak:strand:01904100-0000-8000-8000-000000000011"),
            "must not be sent",
            Some(&context),
            None,
            None,
            None,
        )
        .await
        .expect_err("Sidecar reply must fail closed for an unresolvable runtime");

        assert!(
            error.to_string().contains("saved_channel_config_id"),
            "unexpected error: {error:#}"
        );
        assert!(
            !home.exists(),
            "the outbound path must resolve and gate before any store side effect"
        );
    }

    fn realm_id() -> arkret::RealmId {
        arkret::RealmId::from_event_id(&arkret::EventId::from_digest(
            arkret::canonical::DigestSuite::Sha256,
            [1; 32],
        ))
    }

    #[test]
    fn direct_reply_freezes_exact_participant_binding_before_authoring() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "c1", "agent")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let realm = realm_id();
        store
            .upsert_realm_policy(ArkretRealmCryptoPolicy {
                realm_id: realm.to_string(),
                content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                encryption_profile: Some("mls_rfc9420".to_owned()),
                mls_group_id: None,
                source: "accepted_realm_create_direct_conversation".to_owned(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .unwrap();
        let (_, mut event) = queued_message_fixture();
        event.producer_proof = None;
        let before = event.clone();
        let mut private = event.clone();
        private.scope_ref = arkret::ScopeRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [55; 32],
            )),
        };
        let private_before = private.clone();
        apply_direct_reply_authority(&store, realm.as_str(), &mut private).unwrap();
        assert_eq!(private, private_before);
        assert!(apply_direct_reply_authority(&store, realm.as_str(), &mut event).is_err());
        assert_eq!(event, before);
        let reference = EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [19; 32]);
        let mut state = store.load().unwrap();
        state.direct_conversation_welcome_bindings.insert(realm.to_string(), serde_json::from_value(json!({
            "realm_id": realm, "strand_id": "unused-by-this-test", "binding_event_ref": reference,
        })).unwrap());
        store.save(&mut state).unwrap();
        // Welcome admission updates the encryption policy's source, but the
        // accepted binding still identifies this Realm as Direct Conversation.
        store
            .upsert_realm_policy(ArkretRealmCryptoPolicy {
                realm_id: realm.to_string(),
                content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                encryption_profile: Some("mls_rfc9420".to_owned()),
                mls_group_id: None,
                source: "accepted_mls_welcome".to_owned(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .unwrap();
        apply_direct_reply_authority(&store, realm.as_str(), &mut event).unwrap();
        assert_eq!(
            event.authorization_ref.as_ref().unwrap().as_str(),
            arkret_wire::AuthoritySourceId::DIRECT_CONVERSATION_PARTICIPANT_V1
        );
        assert_eq!(
            event.semantic_refs,
            vec![arkret::SemanticRef::new(
                reference.to_string(),
                "direct_conversation_binding"
            )]
        );
        assert!(event.semantic_refs[0].critical);
        assert!(apply_direct_reply_authority(&store, realm.as_str(), &mut event).is_err());
    }

    /// A Sidecar exchange reply must never mount the binding outside
    /// `encrypted_metadata`: without its exact native MLS group the send
    /// fails closed instead of emitting the binding in plaintext
    /// (zh/models/sidecar.md §8, forbidden-wire-fields).
    #[test]
    fn plaintext_private_reply_round_trips_via_accepted_delivery_path() {
        let home = tempfile::tempdir().unwrap();
        let crypto_store = FileArkretCryptoStore::for_account(home.path(), "c1", "support")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let (context, mut request) = private_response_fixture();
        let (account, _) = queued_message_fixture();
        request.actor_account_id = account.actor_account_id;
        let mut event = build_message_create_event(&request).unwrap();
        apply_account_outbound_encryption(&crypto_store, true, &mut event, Some(&context), None)
            .unwrap();
        let mut authored = savfox_channels::arkret::finalize_outbound_event(event).unwrap();
        let signer = arkret::signatures::Ed25519DetachedJwsSigner::new(
            ed25519_dalek::SigningKey::from_bytes(&[73; 32]),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
        );
        savfox_channels::arkret::sign_outbound_event(&mut authored, &signer).unwrap();
        let event = authored.into_event();
        garth::InboundDecoder::new()
            .try_decode_event(event.clone())
            .unwrap();
        let binding = sidecar_binding_from_metadata_plaintext(&event.payload["metadata"]).unwrap();
        assert_eq!(
            binding.request_event_id.unwrap().as_str(),
            context.request_event_id
        );
        let savfox_channels::arkret::ArkretInboundEventOutcome::Skip(pending) =
            savfox_channels::arkret::classify_message_event(
                &serde_json::to_value(&event).unwrap(),
                "support",
            )
        else {
            panic!("private delivery expected");
        };
        assert_eq!(pending.reason, ArkretInboundSkipReason::PlaintextSidecar);
    }

    fn private_response_fixture() -> (SidecarExchangeContext, MessageCreateRequest) {
        let context = SidecarExchangeContext {
            exchange_id: "01904100-0000-7000-8000-0000000000aa".to_owned(),
            request_event_id: arkret::EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [0x31; 32],
            )
            .to_string(),
            coordinator_assignment_event_id: None,
        };
        let request = MessageCreateRequest {
            project_realm: realm_id(),
            scope_ref: arkret::ScopeRef::Realm {
                realm_id: arkret::RealmId::from_event_id(&arkret::EventId::from_digest(
                    arkret::canonical::DigestSuite::Sha256,
                    [0x51; 32],
                )),
            },
            strand_id: arkret::StrandId::from_event_id(&arkret::EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [0x11; 32],
            ))
            .to_string(),
            track_name: "discussion".to_owned(),
            body: "final user-visible reply".to_owned(),
            actor_account_id: arkret::AccountId::new(
                arkret::DidCoreId::new(
                    "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                )
                .unwrap(),
                arkret::DidCoreId::new("ak:did_core:webvh:z6mkfixture:station.example").unwrap(),
            ),
            thread_root_id: None,
            sidecar_exchange: Some(context.clone()),
        };
        (context, request)
    }

    #[test]
    fn sidecar_reply_fails_closed_without_exact_native_group() {
        let home = std::env::temp_dir().join(format!(
            "savfox-arkret-sidecar-plaintext-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let crypto_store = FileArkretCryptoStore::for_account(&home, "c1", "support")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let (context, request) = private_response_fixture();
        let mut event = build_message_create_event(&request).expect("build");

        // The parent Realm policy cannot downgrade an independent private scope.
        let err = apply_account_outbound_encryption(
            &crypto_store,
            false,
            &mut event,
            Some(&context),
            None,
        )
        .expect_err("missing native group must reject Sidecar exchange replies");
        assert!(
            err.to_string().contains("no local MLS group state"),
            "unexpected error: {err:#}"
        );
        assert!(!event.payload.contains_key("encrypted_metadata"));
        assert!(
            !serde_json::to_string(&event.payload)
                .unwrap()
                .contains("sidecar_exchange_binding"),
            "binding must never appear in plaintext payload"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    fn actor_id() -> DidCoreId {
        DidCoreId::new("ak:did_core:webvh:z6mkfixture:alice.example".to_owned()).unwrap()
    }

    fn principal_server_id() -> DidCoreId {
        DidCoreId::new("ak:did_core:webvh:z6mkfixture:principal-server.example".to_owned()).unwrap()
    }

    fn keypackage_record(
        principal_id: &DidCoreId,
        device_id: &DeviceId,
        marker: u8,
        last_resort: bool,
    ) -> MlsKeyPackageRecord {
        let key_package_bytes = vec![marker; 16];
        MlsKeyPackageRecord {
            keypackage_id: format!("ak:mls:kp:01904100-0000-7000-8000-0000000000{marker:02x}"),
            actor_id: arkret::ActorId::account(arkret::AccountId::new(
                principal_id.clone(),
                principal_server_id(),
            )),
            endpoint: arkret::MlsEndpointIdentity::human_device(
                principal_id.clone(),
                device_id.clone(),
            ),
            keypackage: URL_SAFE_NO_PAD.encode(&key_package_bytes),
            keypackage_ref: arkret::Hash::new(arkret::canonical::sha256_digest(&key_package_bytes))
                .unwrap(),
            cipher_suites: vec!["MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519".to_owned()],
            capabilities: vec!["ak.mls.rfc9420".to_owned()],
            state: arkret::MlsKeyPackageState::Published,
            claim_id: None,
            created_at: arkret_canonical::Timestamp::now(),
            expires_at: None,
            last_resort,
        }
    }

    #[test]
    fn keypackage_upload_uses_sdk_batch_transcript_without_entry_signatures() {
        let principal_id = DidCoreId::new(
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned(),
        )
        .unwrap();
        let verification_method =
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1".to_owned();
        let authorize_event_id = "ak:event:ARELvWOpF6BRrks3DlbQy-9XIE6aAQQumDQp7fA4ApeM";
        let seed = [7_u8; 32];
        let key_ref = ArkretKeyRef::InlineSeedBase64 {
            value: STANDARD_NO_PAD.encode(seed),
        };
        let actor = arkret::ActorId::account(arkret::AccountId::new(
            principal_id.clone(),
            principal_server_id(),
        ));
        let identity = arkret::ArkretMlsIdentity::new_test_agent(
            actor.clone(),
            arkret::DidUrl::new(verification_method.clone()).unwrap(),
            EventId::new(authorize_event_id).unwrap(),
            arkret::ArkretMlsSigner::from_ed25519_signing_key(
                ed25519_dalek::SigningKey::from_bytes(&seed),
            ),
        )
        .unwrap();
        let records = [
            identity.key_package_record().unwrap(),
            identity.key_package_record().unwrap(),
        ];

        let entry = identity.endpoint_auth_bundle().unwrap();
        let request = build_signed_keypackage_upload_request(
            entry,
            actor.clone(),
            principal_id.clone(),
            &records,
            &key_ref,
            &verification_method,
            authorize_event_id,
        )
        .unwrap();

        assert_eq!(request.device_id, None);
        assert_eq!(
            request
                .agent_verification_method
                .as_ref()
                .map(arkret::DidUrl::as_str),
            Some(verification_method.as_str())
        );
        assert_eq!(
            request
                .agent_key_authorize_event_id
                .as_ref()
                .map(arkret::EventId::as_str),
            Some(authorize_event_id)
        );
        assert_eq!(request.keypackages[0].last_resort, None);
        assert_eq!(request.keypackages[1].last_resort, None);
        assert_eq!(
            request.endpoint_auth_bundles.as_slice(),
            std::slice::from_ref(entry)
        );
        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("endpoint_signature")
                .is_none()
        );
        let mut forged = records.clone();
        let mut bytes = arkret::base64url_decode(&forged[0].keypackage).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        forged[0].keypackage = arkret::base64url_encode(&bytes);
        forged[0].keypackage_ref =
            arkret::Hash::new(arkret::canonical::sha256_digest(&bytes)).unwrap();
        assert!(
            build_signed_keypackage_upload_request(
                entry,
                actor.clone(),
                principal_id.clone(),
                &forged,
                &key_ref,
                &verification_method,
                authorize_event_id
            )
            .is_err()
        );

        let wrong_station = arkret::ActorId::account(arkret::AccountId::new(
            principal_id.clone(),
            DidCoreId::new("ak:did_core:web:other-station.example").unwrap(),
        ));
        assert!(
            build_signed_keypackage_upload_request(
                entry,
                wrong_station.clone(),
                principal_id.clone(),
                &records,
                &key_ref,
                &verification_method,
                authorize_event_id,
            )
            .is_err()
        );
        let mut mixed = records.clone();
        mixed[1].actor_id = wrong_station;
        assert!(
            build_signed_keypackage_upload_request(
                entry,
                actor.clone(),
                principal_id.clone(),
                &mixed,
                &key_ref,
                &verification_method,
                authorize_event_id,
            )
            .is_err()
        );
        assert!(
            build_signed_keypackage_upload_request(
                entry,
                actor,
                principal_id,
                &records,
                &key_ref,
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-2",
                authorize_event_id,
            )
            .is_err()
        );
    }

    #[test]
    fn account_to_device_ack_plan_continues_limited_batch_from_next_cursor() {
        assert_eq!(
            account_to_device_ack_plan(
                true,
                false,
                Some("ack-1"),
                true,
                Some("ak:cursor:device-next")
            ),
            AccountToDeviceAckPlan::Ack {
                acknowledgement_token: "ack-1".to_owned(),
                followup: Some(AccountDeviceMessagesPull {
                    initial_cursor: Some("ak:cursor:device-next".to_owned()),
                    reason: "to_device_sync_limited",
                }),
            }
        );
    }

    #[test]
    fn account_to_device_ack_plan_falls_back_without_ack_token() {
        assert_eq!(
            account_to_device_ack_plan(true, false, None, false, None),
            AccountToDeviceAckPlan::Pull(AccountDeviceMessagesPull {
                initial_cursor: None,
                reason: "to_device_sync_missing_ack_token",
            })
        );
    }

    #[test]
    fn account_to_device_ack_plan_prioritizes_loss_recovery() {
        assert_eq!(
            account_to_device_ack_plan(true, true, Some("ack-1"), false, None),
            AccountToDeviceAckPlan::Pull(AccountDeviceMessagesPull {
                initial_cursor: None,
                reason: "to_device_lost",
            })
        );
    }
}
