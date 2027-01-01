use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use crate::response_chunker::chunk_message_for_channel;
use crate::security::approval_coordinator::ApprovalNotification;
use crate::send_policy::{SendMetrics, SendPolicyConfig, ThreadingPolicy};
use crate::session_bridge::GatewayChannel;

const DEDUPE_TTL_MS: u64 = 10 * 60 * 1000;

fn dedupe_cache() -> &'static Mutex<HashMap<String, u64>> {
    static CACHE: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn thread_once_cache() -> &'static Mutex<HashSet<String>> {
    static CACHE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn send_metrics_store() -> &'static Mutex<HashMap<String, SendMetrics>> {
    static STORE: OnceLock<Mutex<HashMap<String, SendMetrics>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) async fn send_metrics_snapshot() -> HashMap<String, SendMetrics> {
    send_metrics_store().lock().await.clone()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ChannelHealthMetrics {
    pub last_message_time_ms: Option<u64>,
    pub last_event_time_ms: Option<u64>,
    pub reconnect_attempt_count: u64,
    pub connected_since_ms: Option<u64>,
    pub last_probe_time_ms: Option<u64>,
    pub probe_status: Option<String>,
}

impl ChannelHealthMetrics {
    fn mark_event(&mut self, timestamp_ms: u64) {
        self.last_event_time_ms = Some(timestamp_ms);
    }

    fn mark_send(&mut self, success: bool, timestamp_ms: u64) {
        if success {
            self.last_message_time_ms = Some(timestamp_ms);
            if self.connected_since_ms.is_none() {
                self.connected_since_ms = Some(timestamp_ms);
            }
        } else {
            self.reconnect_attempt_count = self.reconnect_attempt_count.saturating_add(1);
        }
    }

    fn mark_probe(&mut self, status: &str, timestamp_ms: u64) {
        self.last_probe_time_ms = Some(timestamp_ms);
        self.probe_status = Some(status.to_owned());
    }
}

fn channel_health_store() -> &'static Mutex<HashMap<String, ChannelHealthMetrics>> {
    static STORE: OnceLock<Mutex<HashMap<String, ChannelHealthMetrics>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) async fn channel_health_snapshot() -> HashMap<String, ChannelHealthMetrics> {
    channel_health_store().lock().await.clone()
}

pub(crate) async fn record_channel_probe(platform: &str, status: &str) {
    let platform = platform.trim().to_ascii_lowercase();
    if platform.is_empty() {
        return;
    }
    let now = crate::json_store::now_ms();
    let mut lock = channel_health_store().lock().await;
    lock.entry(platform).or_default().mark_probe(status, now);
}

pub(super) async fn record_channel_event(channel: &str) {
    let now = crate::json_store::now_ms();
    let platform = channel.split_once(':').map(|(p, _)| p).unwrap_or(channel);
    let mut lock = channel_health_store().lock().await;
    for key in [platform.to_owned(), "*".to_owned()] {
        lock.entry(key).or_default().mark_event(now);
    }
}

pub(crate) async fn should_drop_duplicate(event_key: Option<String>) -> bool {
    let Some(key) = event_key else {
        return false;
    };
    let now = crate::json_store::now_ms();
    let mut lock = dedupe_cache().lock().await;
    lock.retain(|_, ts| now.saturating_sub(*ts) <= DEDUPE_TTL_MS);
    if lock.contains_key(&key) {
        return true;
    }
    lock.insert(key, now);
    false
}

fn thread_tracking_key(
    channel: &str,
    thread_id: Option<&str>,
    reply_target: Option<&str>,
) -> Option<String> {
    let thread = thread_id
        .and_then(|v| {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
        .or_else(|| {
            reply_target.and_then(|v| {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            })
        })?;
    Some(format!("{channel}::{thread}"))
}

async fn record_send_metrics(channel: &str, success: bool, latency_ms: u64) {
    let mut lock = send_metrics_store().lock().await;
    let platform = channel.split_once(':').map(|(p, _)| p).unwrap_or(channel);
    for key in [platform.to_owned(), "*".to_owned()] {
        let metric = lock.entry(key).or_default();
        metric.attempts = metric.attempts.saturating_add(1);
        if success {
            metric.success = metric.success.saturating_add(1);
            metric.total_latency_ms = metric.total_latency_ms.saturating_add(latency_ms);
        } else {
            metric.failed = metric.failed.saturating_add(1);
        }
    }
    drop(lock);

    let now = crate::json_store::now_ms();
    let mut health = channel_health_store().lock().await;
    for key in [platform.to_owned(), "*".to_owned()] {
        health.entry(key).or_default().mark_send(success, now);
    }
}

async fn write_dead_letter(
    gateway_channel: &GatewayChannel,
    policy_cfg: &SendPolicyConfig,
    channel_id: &str,
    text: &str,
    error: &str,
    thread_id: Option<&str>,
    reply_target: Option<&str>,
    saved_channel_config_id: Option<&str>,
    attempts: usize,
    delivery_operation_id: &str,
) {
    let dir = policy_cfg.dead_letter_path(&gateway_channel.config().savfox_home);
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        tracing::warn!(%error, delivery_operation_id, "failed to create dead-letter directory");
        return;
    }
    let file_name = format!(
        "{}-{}.json",
        crate::json_store::now_ms(),
        uuid::Uuid::now_v7()
    );
    let payload = json!({
        "timestamp_ms": crate::json_store::now_ms(),
        "channel": channel_id,
        "thread_id": thread_id,
        "reply_target": reply_target,
        "saved_channel_config_id": saved_channel_config_id,
        "attempts": attempts,
        "operation_id": delivery_operation_id,
        "error": error,
        "text": text,
    });
    if let Err(error) = tokio::fs::write(dir.join(file_name), payload.to_string()).await {
        tracing::warn!(%error, delivery_operation_id, "failed to persist dead letter");
    }
}

enum Attempt {
    Delivered,
    Failed(anyhow::Error),
    Unknown(anyhow::Error),
}

// A deadline can expire after the remote endpoint accepted the POST, before
// the Telegram adapter gets a chance to classify its receipt. An unknown
// result must bypass both the retry loop and the dead-letter replay queue.
fn classify_attempt(
    channel: &str,
    timeout: Duration,
    result: Result<anyhow::Result<()>, tokio::time::error::Elapsed>,
) -> Attempt {
    #[cfg(feature = "external-channels")]
    use savfox_channels::telegram::client::DeliveryUnknown;
    #[cfg(not(any(feature = "arkret", feature = "external-channels")))]
    let _ = channel;
    match result {
        Ok(Ok(())) => Attempt::Delivered,
        #[cfg(feature = "external-channels")]
        Ok(Err(err)) if err.is::<DeliveryUnknown>() => Attempt::Unknown(err),
        #[cfg(feature = "arkret")]
        Ok(Err(err)) if err.is::<crate::channel_runtime::arkret::QueuedReply>() => {
            Attempt::Unknown(err)
        }
        #[cfg(feature = "arkret")]
        Err(_) if channel.starts_with("arkret:") => Attempt::Unknown(anyhow::anyhow!(
            "Arkret delivery timed out with unknown admission; do not author a second Event"
        )),
        Ok(Err(err)) => Attempt::Failed(err),
        #[cfg(feature = "external-channels")]
        Err(_) if channel.starts_with("telegram:") => {
            Attempt::Unknown(DeliveryUnknown::TimedOut.into())
        }
        Err(_) => Attempt::Failed(anyhow::anyhow!(
            "send timeout after {}ms",
            timeout.as_millis()
        )),
    }
}

pub(super) async fn send_approval_with_retry(
    gateway_channel: &GatewayChannel,
    channel_id: &str,
    notification: &ApprovalNotification,
    attempt_override: Option<usize>,
    thread_id: Option<&str>,
    reply_target: Option<&str>,
    saved_channel_config_id: Option<&str>,
) -> anyhow::Result<()> {
    let policy_cfg = SendPolicyConfig::load(&gateway_channel.config().savfox_home).await;
    let policy = policy_cfg.resolve(channel_id);
    let max_attempt_count = attempt_override.unwrap_or(policy.retry_count).max(1);
    let timeout = Duration::from_millis(policy.timeout_ms.max(1));
    let base_backoff = policy.backoff_ms.max(1);
    for attempt in 1..=max_attempt_count {
        let started = Instant::now();
        let result = tokio::time::timeout(
            timeout,
            gateway_channel.send_approval_message_with_context(
                channel_id,
                notification,
                thread_id,
                reply_target,
                saved_channel_config_id,
            ),
        )
        .await;
        let outcome = classify_attempt(channel_id, timeout, result);
        record_send_metrics(
            channel_id,
            matches!(outcome, Attempt::Delivered),
            started.elapsed().as_millis() as u64,
        )
        .await;
        match outcome {
            Attempt::Delivered => return Ok(()),
            Attempt::Unknown(error) => return Err(error),
            Attempt::Failed(error) if attempt >= max_attempt_count => {
                write_dead_letter(
                    gateway_channel,
                    &policy_cfg,
                    channel_id,
                    &notification.text,
                    &error.to_string(),
                    thread_id,
                    reply_target,
                    saved_channel_config_id,
                    attempt,
                    &notification.request_id,
                )
                .await;
                return Err(error);
            }
            Attempt::Failed(_) => {
                tokio::time::sleep(Duration::from_millis(
                    base_backoff.saturating_mul(attempt as u64),
                ))
                .await;
            }
        }
    }
    Err(anyhow::anyhow!("approval send exhausted without result"))
}

#[cfg(feature = "arkret")]
fn sidecar_realm<'a>(channel: &'a str, target: Option<&str>) -> anyhow::Result<Option<&'a str>> {
    let Some(realm) = channel.strip_prefix("arkret:") else {
        return Ok(None);
    };
    let Some(target) = target.filter(|value| value.contains('|')) else {
        return Ok(None);
    };
    let (strand, context) = savfox_channels::arkret::split_sidecar_reply_target(target);
    anyhow::ensure!(
        strand.starts_with("ak:strand:") && context.is_some(),
        "invalid private reply target"
    );
    Ok(Some(realm))
}

#[cfg(feature = "arkret")]
use crate::channel_runtime::arkret::SidecarReplyAttempt;

#[cfg(feature = "arkret")]
trait SidecarSender {
    async fn send(&mut self, state: &mut SidecarReplyAttempt) -> anyhow::Result<()>;
}

#[cfg(feature = "arkret")]
struct SidecarChunk<'a> {
    gateway: &'a GatewayChannel,
    realm: &'a str,
    body: &'a str,
    thread_id: Option<&'a str>,
    reply_target: Option<&'a str>,
    saved_channel_config_id: Option<&'a str>,
}

#[cfg(feature = "arkret")]
impl SidecarSender for SidecarChunk<'_> {
    async fn send(&mut self, state: &mut SidecarReplyAttempt) -> anyhow::Result<()> {
        self.gateway
            .send_arkret_reply(
                self.realm,
                self.body,
                self.thread_id,
                self.reply_target,
                self.saved_channel_config_id,
                Some(state),
            )
            .await
    }
}

#[cfg(all(test, feature = "arkret"))]
impl<F> SidecarSender for F
where
    F: AsyncFnMut(&mut SidecarReplyAttempt) -> anyhow::Result<()>,
{
    async fn send(&mut self, state: &mut SidecarReplyAttempt) -> anyhow::Result<()> {
        self(state).await
    }
}

#[cfg(feature = "arkret")]
async fn send_sidecar_chunk(
    channel: &str,
    attempts: usize,
    timeout: Duration,
    base_backoff: u64,
    mut sender: impl SidecarSender,
) -> anyhow::Result<()> {
    let mut state = SidecarReplyAttempt::default();
    for attempt in 1..=attempts {
        let started = Instant::now();
        // The timeout drops the borrowed future before the phase is inspected.
        // Only preparation can run again; the original model output stays in memory.
        let result = tokio::time::timeout(timeout, sender.send(&mut state)).await;
        let delivered = matches!(result, Ok(Ok(())));
        record_send_metrics(channel, delivered, started.elapsed().as_millis() as u64).await;
        if delivered {
            return Ok(());
        }
        if !state.may_retry()
            || matches!(&result, Ok(Err(error)) if error.is::<crate::channel_runtime::arkret::QueuedReply>())
        {
            anyhow::bail!("private reply authoring already started; delivery unconfirmed");
        }
        if attempt < attempts {
            let multiplier = 1u64 << (attempt - 1).min(63);
            tokio::time::sleep(Duration::from_millis(
                base_backoff.saturating_mul(multiplier).min(5_000),
            ))
            .await;
        }
    }
    // No raw errors, reply text, or private routing context in dead letters.
    anyhow::bail!("private reply preparation exhausted")
}

pub(super) async fn send_with_retry(
    gateway_channel: &GatewayChannel,
    channel_id: &str,
    text: &str,
    attempt_override: Option<usize>,
    thread_id: Option<&str>,
    reply_target: Option<&str>,
    saved_channel_config_id: Option<&str>,
) -> anyhow::Result<()> {
    let policy_cfg = SendPolicyConfig::load(&gateway_channel.config().savfox_home).await;
    let policy = policy_cfg.resolve(channel_id);
    let max_attempt_count = attempt_override.unwrap_or(policy.retry_count).max(1);
    let timeout = Duration::from_millis(policy.timeout_ms.max(1));
    let base_backoff = policy.backoff_ms.max(1);
    let chunk_max_override = (policy.chunk_max_chars > 0).then_some(policy.chunk_max_chars);
    let chunk_texts: Vec<String> = if policy.auto_chunk {
        chunk_message_for_channel(
            text,
            channel_id,
            chunk_max_override,
            policy.chunk_overlap_chars,
        )
        .into_iter()
        .map(|chunk| chunk.text)
        .collect()
    } else {
        vec![text.to_owned()]
    };

    // A private target is an authorization binding for every chunk. Optional
    // thread metadata policy must never strip it or turn it into a public send.
    #[cfg(feature = "arkret")]
    if let Some(realm) = sidecar_realm(channel_id, reply_target)? {
        for chunk in &chunk_texts {
            send_sidecar_chunk(
                channel_id,
                max_attempt_count,
                timeout,
                base_backoff,
                SidecarChunk {
                    gateway: gateway_channel,
                    realm,
                    body: chunk,
                    thread_id,
                    reply_target,
                    saved_channel_config_id,
                },
            )
            .await?;
        }
        gateway_channel.metrics.inc_channel_messages_out();
        return Ok(());
    }

    let thread_key = thread_tracking_key(channel_id, thread_id, reply_target);
    let include_first_threading = match policy.threading {
        ThreadingPolicy::Off => false,
        ThreadingPolicy::All => true,
        ThreadingPolicy::First => {
            if let Some(key) = thread_key.as_ref() {
                !thread_once_cache().lock().await.contains(key)
            } else {
                false
            }
        }
    };
    for (chunk_index, chunk_text) in chunk_texts.iter().enumerate() {
        let include_threading = match policy.threading {
            ThreadingPolicy::Off => false,
            ThreadingPolicy::All => true,
            ThreadingPolicy::First => include_first_threading && chunk_index == 0,
        };
        let scoped_thread_id = if include_threading { thread_id } else { None };
        let scoped_reply_target = if include_threading {
            reply_target
        } else {
            None
        };

        // This identifies the delivery, not its content. The Arkret Applet freezes
        // it durably before its first HTTP request and retains it across retries.
        let delivery_operation_id = uuid::Uuid::now_v7().to_string();
        for attempt in 1..=max_attempt_count {
            let started = Instant::now();
            let send_result = tokio::time::timeout(
                timeout,
                gateway_channel.send_platform_message_with_context(
                    channel_id,
                    chunk_text,
                    None,
                    None,
                    None,
                    scoped_thread_id,
                    scoped_reply_target,
                    saved_channel_config_id,
                    Some(&delivery_operation_id),
                ),
            )
            .await;

            let outcome = classify_attempt(channel_id, timeout, send_result);
            record_send_metrics(
                channel_id,
                matches!(outcome, Attempt::Delivered),
                started.elapsed().as_millis() as u64,
            )
            .await;
            match outcome {
                Attempt::Delivered => {
                    if policy.threading == ThreadingPolicy::First
                        && include_threading
                        && let Some(key) = thread_key.as_ref()
                    {
                        thread_once_cache().lock().await.insert(key.clone());
                    }
                    break;
                }
                Attempt::Unknown(err) => return Err(err),
                Attempt::Failed(err) => {
                    if attempt >= max_attempt_count {
                        let chunk_error = if chunk_texts.len() > 1 {
                            format!(
                                "chunk {}/{} failed: {err}",
                                chunk_index + 1,
                                chunk_texts.len()
                            )
                        } else {
                            err.to_string()
                        };
                        write_dead_letter(
                            gateway_channel,
                            &policy_cfg,
                            channel_id,
                            chunk_text,
                            &chunk_error,
                            scoped_thread_id,
                            scoped_reply_target,
                            saved_channel_config_id,
                            attempt,
                            &delivery_operation_id,
                        )
                        .await;
                        return Err(err);
                    }
                }
            }

            let backoff_ms =
                base_backoff.saturating_mul(1u64 << (attempt.saturating_sub(1) as u32));
            tokio::time::sleep(Duration::from_millis(backoff_ms.min(5_000))).await;
        }
    }

    gateway_channel.metrics.inc_channel_messages_out();
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "external-channels")]
    use savfox_channels::telegram::client::DeliveryUnknown;

    use super::{Attempt, Duration, classify_attempt};

    #[cfg(feature = "arkret")]
    #[test]
    fn sidecar_reply_retry_requires_an_intact_private_route() {
        let target = "ak:strand:source|sidecar_exchange=exchange|request_event=request";
        assert_eq!(
            super::sidecar_realm("arkret:realm", Some(target)).unwrap(),
            Some("realm")
        );
        assert!(
            super::sidecar_realm("arkret:realm", Some("ak:strand:x|sidecar_exchange=broken"))
                .is_err()
        );
        assert_eq!(
            super::sidecar_realm("arkret:realm", Some("ak:strand:x")).unwrap(),
            None
        );
        assert_eq!(
            super::sidecar_realm("telegram:room", Some(target)).unwrap(),
            None
        );
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn sidecar_reply_retry_only_repeats_preparation_after_timeout() {
        let mut checks = 0;
        let mut authored = 0;
        super::send_sidecar_chunk(
            "arkret:realm",
            3,
            Duration::from_millis(10),
            1,
            async |state: &mut super::SidecarReplyAttempt| {
                checks += 1;
                if checks == 1 {
                    std::future::pending::<()>().await;
                }
                state.begin_authoring()?;
                authored += 1;
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!((checks, authored), (2, 1));
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn sidecar_reply_retry_preserves_the_limit_and_redacts_exhausted_errors() {
        let mut checks = 0;
        let result = super::send_sidecar_chunk(
            "arkret:realm",
            3,
            Duration::from_millis(10),
            1,
            async |_: &mut super::SidecarReplyAttempt| {
                checks += 1;
                if checks == 1 {
                    std::future::pending::<()>().await;
                }
                anyhow::bail!("private binding unavailable")
            },
        )
        .await;
        assert_eq!(checks, 3);
        assert_eq!(
            result.unwrap_err().to_string(),
            "private reply preparation exhausted"
        );
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn sidecar_reply_retry_exhaustion_never_writes_a_generic_dead_letter() {
        use std::sync::Arc;

        use savfox_core::config::ConfigBuilder;

        use crate::session::{GatewaySessionManager, SessionStore};
        use crate::session_bridge::{GatewayBridgeArgs, GatewayChannel};

        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("registry/github.com/savhub-ai/registry"))
            .unwrap();
        let config = ConfigBuilder::default()
            .savfox_home(home.path().to_path_buf())
            .build()
            .await
            .unwrap();
        let gateway = GatewayChannel::new(GatewayBridgeArgs {
            config: Arc::new(config),
            session_store: Arc::new(SessionStore::from_home(home.path())),
            cli_overrides: vec![],
            cloud_requirements: Default::default(),
            websocket_manager: GatewaySessionManager::new(),
            channel_registry: crate::channel_runtime::create_channel_registry(),
            channel_recovery_registry:
                crate::channel_runtime::recovery::create_channel_recovery_registry(),
            channel_recovery_supervisors:
                crate::channel_runtime::recovery::create_channel_recovery_supervisors(),
        });
        let mut policy = super::SendPolicyConfig::default();
        policy.default.threading = super::ThreadingPolicy::Off;
        std::fs::write(
            home.path().join("send-policy.json"),
            serde_json::to_vec(&policy).unwrap(),
        )
        .unwrap();
        // No saved channel configuration. Fail locally before session setup.
        let error = super::send_with_retry(
            &gateway,
            "arkret:realm",
            "private output",
            Some(1),
            None,
            Some("ak:strand:source|sidecar_exchange=exchange|request_event=request"),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(format!("{error:#}"), "private reply preparation exhausted");
        assert!(!policy.dead_letter_path(home.path()).exists());
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn sidecar_reply_retry_does_not_replay_a_queued_reply() {
        let mut checks = 0;
        let result = super::send_sidecar_chunk(
            "arkret:realm",
            3,
            Duration::from_secs(1),
            1,
            async |_: &mut super::SidecarReplyAttempt| {
                checks += 1;
                Err(anyhow::anyhow!("private cause")
                    .context(crate::channel_runtime::arkret::QueuedReply))
            },
        )
        .await;
        assert_eq!(checks, 1);
        assert_eq!(
            result.unwrap_err().to_string(),
            "private reply authoring already started; delivery unconfirmed"
        );
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn sidecar_reply_retry_stops_at_encryption_even_before_queue_admission() {
        for cancel in [true, false] {
            let mut checks = 0;
            let result = super::send_sidecar_chunk(
                "arkret:realm",
                3,
                Duration::from_millis(10),
                1,
                async |state: &mut super::SidecarReplyAttempt| {
                    checks += 1;
                    state.begin_authoring()?;
                    if cancel {
                        std::future::pending::<()>().await;
                    }
                    anyhow::bail!("private signing failure")
                },
            )
            .await;
            assert_eq!(checks, 1);
            assert_eq!(
                result.unwrap_err().to_string(),
                "private reply authoring already started; delivery unconfirmed"
            );
        }
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn personal_reply_never_reauthors_an_uncertain_or_queued_event() {
        let timeout = Duration::from_millis(1);
        let queued =
            anyhow::anyhow!("pending").context(crate::channel_runtime::arkret::QueuedReply);
        assert!(matches!(
            classify_attempt("arkret:realm", timeout, Ok(Err(queued))),
            Attempt::Unknown(_)
        ));
        let expired = tokio::time::timeout(timeout, std::future::pending()).await;
        assert!(matches!(
            classify_attempt("arkret:realm", timeout, expired),
            Attempt::Unknown(_)
        ));
        assert!(matches!(
            classify_attempt(
                "arkret:realm",
                timeout,
                Ok(Err(anyhow::anyhow!("before signing")))
            ),
            Attempt::Failed(_)
        ));
    }

    #[tokio::test]
    #[cfg(feature = "external-channels")]
    async fn telegram_deadline_and_interrupted_receipts_bypass_retries_and_replay() {
        let timeout = Duration::from_millis(1);
        let expired = || tokio::time::timeout(timeout, std::future::pending());
        for (result, expected) in [
            (expired().await, DeliveryUnknown::TimedOut),
            (
                Ok(Err(DeliveryUnknown::Interrupted.into())),
                DeliveryUnknown::Interrupted,
            ),
        ] {
            let Attempt::Unknown(error) = classify_attempt("telegram:1234", timeout, result) else {
                panic!("unconfirmed Telegram sends must not be queued or replayed");
            };
            assert_eq!(error.downcast_ref::<DeliveryUnknown>(), Some(&expected));
        }
        assert!(matches!(
            classify_attempt("slack:1234", timeout, expired().await),
            Attempt::Failed(_)
        ));
        let rejection = Ok(Err(anyhow::anyhow!("explicit rejection")));
        assert!(matches!(
            classify_attempt("telegram:1234", timeout, rejection),
            Attempt::Failed(_)
        ));
        assert!(matches!(
            classify_attempt("telegram:1234", timeout, Ok(Ok(()))),
            Attempt::Delivered
        ));
    }
}
