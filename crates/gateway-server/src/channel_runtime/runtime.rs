mod coordinator;
mod delivery;
mod footer;
mod idle_reply;
mod memory;
mod routing;
mod trigger;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use savfox_core::models_manager::manager::RefreshStrategy;
use tracing::warn;

pub(crate) type ChannelHealthMetrics = delivery::ChannelHealthMetrics;
#[cfg(feature = "external-channels")]
pub(crate) use self::delivery::should_drop_duplicate;
pub(crate) use self::delivery::{
    channel_health_snapshot, record_channel_probe, send_metrics_snapshot,
};
use self::delivery::{record_channel_event, send_approval_with_retry, send_with_retry};
pub(crate) use self::footer::set_response_footer_config;
use self::footer::{append_footer, current_response_footer_config, format_model_footer};
use self::idle_reply::{
    IdleReplySchedule, IdleReplyScheduleOutcome, record_inbound_activity, schedule_idle_reply,
    should_schedule_idle_reply,
};
pub(crate) use self::idle_reply::{
    get_idle_reply_status, remove_idle_reply_session, resume_pending_idle_replies,
};
use self::memory::maybe_auto_memory_flush;
pub(crate) use self::routing::StartThreadMeta;
use self::routing::{
    ChannelReplyRouteContext, PolicyDecision, check_channel_policies, load_agent_trigger_config,
    parse_group_activation_str, resolve_linked_identity, resolve_routed_agent,
    resolve_text_target_match,
};
pub(crate) use self::trigger::SenderKind;
use self::trigger::{
    TriggerContext, TriggerDecision, TriggerReason, apply_agent_trigger_policy, decide_trigger,
    effective_conversation_kind,
};

pub(crate) async fn resolve_start_thread_agent(
    gateway_channel: &GatewayChannel,
    session_store: &Arc<SessionStore>,
    platform: &str,
    channel_id: &str,
    name: Option<&str>,
    meta: &StartThreadMeta,
) -> String {
    resolve_routed_agent(
        gateway_channel,
        session_store,
        platform,
        channel_id,
        name,
        meta,
    )
    .await
}
use crate::auto_reply::directives::{
    DirectiveKind, fuzzy_match_model_name, parse_directives, parse_model_target,
};
use crate::auto_reply::{CommandAction, CommandContext, CommandRegistry};
use crate::channel_runtime::policy::{
    append_channel_tone_suffix, configured_channel_tone_suffix, configured_dm_scope,
};
use crate::log_store;
use crate::security::approval_coordinator::{
    ApprovalNotification, ChannelApprovalReplyOutcome, ChannelApprovalScope,
    looks_like_channel_approval_reply, resolve_channel_approval_reply,
};
use crate::security::execution_policy::{ApprovalClientCapabilities, resolve_execution_security};
use crate::session::{
    AmbientMessage, InboundSessionMeta, SessionOverrides, SessionStore, clear_ambient_messages,
    format_ambient_context, peek_ambient_messages, prepend_ambient_context, push_ambient_message,
    remove_ambient_session, session_file_to_store_value, track_inbound_message, track_token_usage,
};
use crate::session_bridge::GatewayChannel;

/// A Chat's logical session follows its verified conversation and owner. Request
/// Interactive Event IDs identify turns; task and Sidecar requests retain
/// separate private execution bindings.
#[cfg(feature = "arkret")]
async fn arkret_conversation_routing_scope(
    savfox_home: &std::path::Path,
    conversation: &crate::arkret_delivery::RemoteConversationKey,
    mode: crate::arkret_delivery::ArkretDeliveryMode,
    owner_route: Option<&str>,
    request_id: &str,
) -> anyhow::Result<String> {
    crate::arkret_delivery::ArkretExecutionBindingStore::new(savfox_home)
        .routing_scope_for_request(conversation, mode, owner_route, request_id)
        .await
}

#[cfg(feature = "arkret")]
async fn arkret_inbound_routing_scope(
    savfox_home: &std::path::Path,
    meta: &StartThreadMeta,
) -> anyhow::Result<String> {
    let (Some(config_id), Some(account_id), Some(realm_id), Some(strand_id), Some(stream_ref)) = (
        meta.saved_channel_config_id.as_deref(),
        meta.account_id.as_deref(),
        meta.remote_realm_id.as_deref(),
        meta.remote_strand_id.as_deref(),
        meta.remote_stream_ref.as_ref(),
    ) else {
        anyhow::bail!("Arkret inbound event is missing its trusted conversation coordinates");
    };
    let Some(request_id) = meta.remote_event_id.as_deref().filter(|id| !id.is_empty()) else {
        anyhow::bail!("Arkret inbound event is missing its trusted request Event ID");
    };
    anyhow::ensure!(
        meta.peer_id.as_deref().is_some_and(|id| !id.is_empty()),
        "Arkret inbound event is missing its trusted sender"
    );
    let conversation = crate::arkret_delivery::RemoteConversationKey {
        private_exchange: meta.reply_target.as_deref().is_some_and(|target| {
            savfox_channels::arkret::split_sidecar_reply_target(target)
                .1
                .is_some()
        }),
        channel_config_id: config_id.to_owned(),
        account_id: account_id.to_owned(),
        realm_id: realm_id.to_owned(),
        strand_id: strand_id.to_owned(),
        stream_ref: stream_ref.clone(),
    };
    let scope = arkret_conversation_routing_scope(
        savfox_home,
        &conversation,
        crate::arkret_delivery::ArkretDeliveryMode::from_config(meta.delivery_mode.as_deref()),
        meta.routing_channel_id.as_deref(),
        request_id,
    )
    .await?;
    // Never rehydrate a rollout containing quotes under a later read grant.
    if meta.arkret_history.is_some()
        && crate::arkret_delivery::ArkretDeliveryMode::from_config(meta.delivery_mode.as_deref())
            == crate::arkret_delivery::ArkretDeliveryMode::InteractiveChat
    {
        return Ok(format!("{scope}:request:{request_id}"));
    }
    Ok(scope)
}

fn command_registry() -> &'static CommandRegistry {
    static REGISTRY: OnceLock<CommandRegistry> = OnceLock::new();
    REGISTRY.get_or_init(CommandRegistry::new)
}

pub(crate) async fn cleanup_session_runtime_state(
    savfox_home: &std::path::Path,
    session_ids: &[String],
) {
    for session_id in session_ids {
        remove_ambient_session(savfox_home, session_id).await;
        remove_idle_reply_session(savfox_home, session_id).await;
    }
}

fn command_result_message(
    result: &crate::auto_reply::CommandResult,
    fallback: &'static str,
) -> String {
    if let Some(error) = result.error.as_deref() {
        return format!("Command error: {error}");
    }
    result.reply.clone().unwrap_or_else(|| fallback.to_owned())
}

async fn apply_command_action(
    gateway_channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
    session_id: &str,
    action: &CommandAction,
) {
    match action {
        CommandAction::SetModel { model } => {
            let model_value = model.clone();
            let provider_value = model_value.split('/').next().map(str::to_owned);
            if let Err(error) = session_store
                .try_update(session_id, move |entry| {
                    entry.model = Some(model_value.clone());
                    entry.provider = provider_value.clone();
                    entry.patch_overrides(SessionOverrides {
                        model: Some(model_value),
                        ..SessionOverrides::default()
                    });
                })
                .await
            {
                warn!(%error, "failed to persist channel session update");
            }
        }
        CommandAction::SetThinking { level } => {
            let level_value = level.clone();
            if let Err(error) = session_store
                .try_update(session_id, move |entry| {
                    entry.patch_overrides(SessionOverrides {
                        thinking: Some(level_value),
                        ..SessionOverrides::default()
                    });
                })
                .await
            {
                warn!(%error, "failed to persist channel session update");
            }
        }
        CommandAction::SetVerbose { enabled } => {
            let verbose_value = if *enabled {
                "on".to_owned()
            } else {
                "off".to_owned()
            };
            if let Err(error) = session_store
                .try_update(session_id, move |entry| {
                    entry.patch_overrides(SessionOverrides {
                        verbose: Some(verbose_value),
                        ..SessionOverrides::default()
                    });
                })
                .await
            {
                warn!(%error, "failed to persist channel session update");
            }
        }
        CommandAction::Compact { .. } => {
            if let Err(error) = session_store
                .try_update(session_id, |entry| {
                    entry.compaction_count = entry.compaction_count.saturating_add(1);
                    entry.touch();
                })
                .await
            {
                warn!(%error, "failed to persist channel session update");
            }
        }
        CommandAction::Reset => {
            if let Err(error) = gateway_channel.restart_logical_session(session_id).await {
                warn!(%error, "failed to reset logical session");
            }
        }
        CommandAction::Clear => {
            // Clear conversation history on the existing agent thread.
            // Keeps the same thread and all current settings (model, thinking, etc.).
            gateway_channel
                .rollback_logical_session(session_id, u32::MAX)
                .await;
        }
        CommandAction::NewSession => {
            if let Err(error) = gateway_channel.restart_logical_session(session_id).await {
                warn!(%error, "failed to start new logical session");
            }
        }
        CommandAction::Stop => {
            // Interrupt the active agent session if one is running.
            gateway_channel.interrupt_logical_session(session_id).await;
        }
        CommandAction::ShowHelp | CommandAction::ShowStatus => {}
    }
}

pub(crate) async fn spawn_start_thread_pipeline(
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
    platform: &'static str,
    channel_id: String,
    prompt: String,
    name: Option<String>,
) {
    dispatch_to_coordinator(
        gateway_channel,
        session_store,
        platform,
        channel_id,
        prompt,
        name,
        None,
    )
    .await;
}

pub(crate) async fn spawn_start_thread_pipeline_with_meta_coordinated(
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
    platform: &'static str,
    channel_id: String,
    prompt: String,
    name: Option<String>,
    meta: Option<StartThreadMeta>,
) -> bool {
    dispatch_to_coordinator(
        gateway_channel,
        session_store,
        platform,
        channel_id,
        prompt,
        name,
        meta,
    )
    .await
}

/// Route an inbound message through the per-session coordinator.
/// This enables the `select!` loop that detects new messages during processing.
async fn dispatch_to_coordinator(
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
    platform: &'static str,
    channel_id: String,
    prompt: String,
    name: Option<String>,
    meta: Option<StartThreadMeta>,
) -> bool {
    // Arkret acknowledges its durable inbox after coordinator admission. Reject
    // an unusable execution route here, while the source event can still retry.
    #[cfg(feature = "arkret")]
    if platform == "arkret" {
        let route = match meta.as_ref() {
            Some(meta) => {
                arkret_inbound_routing_scope(&gateway_channel.config().savfox_home, meta).await
            }
            None => Err(anyhow::anyhow!(
                "Arkret inbound event is missing trusted metadata"
            )),
        };
        if let Err(error) = route {
            warn!("rejecting Arkret coordinator admission: {error:#}");
            return false;
        }
    }
    let session_key = if let Some(meta) = meta.as_ref() {
        format!(
            "{}:{}:{}:{}:{}:{}",
            platform,
            meta.saved_channel_config_id.as_deref().unwrap_or("-"),
            meta.account_id.as_deref().unwrap_or("-"),
            meta.routing_group_id.as_deref().unwrap_or(&channel_id),
            meta.routing_thread_id.as_deref().unwrap_or("-"),
            meta.peer_id.as_deref().unwrap_or("-"),
        )
    } else {
        format!("{platform}:{channel_id}")
    };
    let task = coordinator::InboundTask {
        platform,
        channel_id,
        prompt,
        name,
        meta,
        gateway_channel,
        session_store,
    };
    coordinator::dispatch(session_key, task).await
}

pub(crate) async fn spawn_start_thread_pipeline_with_meta(
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
    platform: &'static str,
    channel_id: String,
    prompt: String,
    name: Option<String>,
    meta: Option<StartThreadMeta>,
) {
    let parsed = parse_directives(&prompt);
    let cleaned_prompt = if parsed.directives.is_empty() {
        prompt.trim().to_owned()
    } else {
        parsed.cleaned_text.trim().to_owned()
    };
    if cleaned_prompt.is_empty() {
        let outbound_channel = format!("{platform}:{channel_id}");
        let msg = "Savfox: message is empty after parsing directives.";
        let _ = send_with_retry(
            &gateway_channel,
            &outbound_channel,
            msg,
            Some(1),
            None,
            None,
            meta.as_ref()
                .and_then(|value| value.saved_channel_config_id.as_deref()),
        )
        .await;
        return;
    }

    let outbound_channel = format!("{platform}:{channel_id}");
    gateway_channel.metrics.inc_channel_messages_in();
    record_channel_event(&outbound_channel).await;
    let start_meta = meta.unwrap_or_default();

    // Check DM/group access policies before processing the message.
    if let PolicyDecision::Block(reason) = check_channel_policies(
        &gateway_channel.config().savfox_home,
        platform,
        &channel_id,
        start_meta.peer_id.as_deref(),
        start_meta.chat_type.as_deref(),
        start_meta.group_id.as_deref(),
        start_meta.saved_channel_config_id.as_deref(),
    )
    .await
    {
        log_store::append_log(
            "info",
            "channel/runtime",
            format!("message blocked by policy: channel={outbound_channel}, reason={reason}"),
        )
        .await;
        return;
    }

    let linked_identity = resolve_linked_identity(
        &gateway_channel.config().savfox_home,
        &session_store,
        platform,
        start_meta.peer_id.as_deref(),
        name.as_deref(),
    )
    .await;
    let default_routed_agent = resolve_routed_agent(
        &gateway_channel,
        &session_store,
        platform,
        &channel_id,
        name.as_deref(),
        &start_meta,
    )
    .await;
    let text_target_match = resolve_text_target_match(
        &gateway_channel.config().savfox_home,
        platform,
        &cleaned_prompt,
    )
    .await;
    let routed_agent = text_target_match
        .agent_id
        .clone()
        .unwrap_or(default_routed_agent);
    let execution_security = match resolve_execution_security(
        gateway_channel.config(),
        &gateway_channel.config().savfox_home,
        &routed_agent,
        ApprovalClientCapabilities::for_channel_message(platform, start_meta.peer_id.as_deref()),
    )
    .await
    {
        Ok(security) => security,
        Err(error) => {
            warn!(%error, agent = %routed_agent, "managed constraints blocked channel execution");
            return;
        }
    };
    if let Some(reason) = execution_security.context.fallback_reason.as_deref() {
        log_store::append_log(
            "warn",
            "channel/security",
            format!(
                "execution mode fell back to unattended: channel={outbound_channel}, agent={routed_agent}, reason={reason}"
            ),
        )
        .await;
    }
    log_store::append_log(
        "info",
        "channel/security",
        format!(
            "resolved execution policy: channel={outbound_channel}, agent={routed_agent}, requested_mode={}, effective_mode={}, effective_sandbox={}, enforcement={}, policy_fingerprint={}",
            execution_security.context.requested_mode.as_str(),
            execution_security.context.mode.as_str(),
            execution_security.context.effective_sandbox,
            execution_security.context.sandbox_enforcement,
            execution_security.context.policy_fingerprint,
        ),
    )
    .await;
    let cleaned_prompt = text_target_match
        .stripped_prompt
        .filter(|value| !value.is_empty())
        .unwrap_or(cleaned_prompt);
    let dm_scope = if let Some(scope) = start_meta.dm_scope {
        scope
    } else {
        configured_dm_scope(
            &gateway_channel.config().savfox_home,
            &routed_agent,
            &outbound_channel,
        )
        .await
    };

    #[cfg(feature = "arkret")]
    let arkret_routing_scope = if platform == "arkret" {
        match arkret_inbound_routing_scope(&gateway_channel.config().savfox_home, &start_meta).await
        {
            Ok(scope) => Some(scope),
            Err(error) => {
                warn!("failed to resolve Arkret execution route: {error:#}");
                return;
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "arkret"))]
    let arkret_routing_scope: Option<String> = None;
    #[cfg(feature = "arkret")]
    let arkret_private_source = match (
        start_meta.saved_channel_config_id.as_deref(),
        start_meta.account_id.as_deref(),
        start_meta.remote_realm_id.as_deref(),
        start_meta.remote_stream_ref.as_ref(),
    ) {
        (Some(config), Some(account), Some(realm), Some(stream)) => {
            stream.realm_id().is_none_or(|id| id.as_str() != realm)
                || savfox_channels::arkret::FileArkretCryptoStore::for_account(
                    &gateway_channel.config().savfox_home,
                    config,
                    account,
                )
                .realm_is_direct_conversation(realm)
                .unwrap_or(true)
        }
        _ => true,
    };
    #[cfg(not(feature = "arkret"))]
    let arkret_private_source = true;
    let tracked = track_inbound_message(
        &session_store,
        InboundSessionMeta {
            agent_id: &routed_agent,
            platform,
            channel_id: &channel_id,
            routing_channel_id: arkret_routing_scope
                .as_deref()
                .or(start_meta.routing_channel_id.as_deref()),
            routing_group_id: start_meta.routing_group_id.as_deref(),
            routing_thread_id: start_meta.routing_thread_id.as_deref(),
            peer_id: start_meta.peer_id.as_deref(),
            identity: linked_identity.as_deref(),
            group_id: start_meta.group_id.as_deref(),
            thread_id: start_meta.thread_id.as_deref(),
            parent_thread_id: start_meta.parent_thread_id.as_deref(),
            reply_target: start_meta.reply_target.as_deref(),
            account_id: start_meta.account_id.as_deref(),
            channel_config_id: start_meta.saved_channel_config_id.as_deref(),
            realm_id: start_meta.remote_realm_id.as_deref(),
            strand_id: start_meta.remote_strand_id.as_deref(),
            event_id: start_meta.remote_event_id.as_deref(),
            sender_kind: Some(start_meta.sender_kind.as_str()),
            origin: if platform == "arkret" {
                crate::session::SessionMessageOrigin::ArkretRemote
            } else {
                crate::session::SessionMessageOrigin::LocalOperator
            },
            visibility: if platform == "arkret" && !arkret_private_source {
                crate::session::SessionMessageVisibility::RemotePublic
            } else {
                crate::session::SessionMessageVisibility::LocalPrivate
            },
            name: name.as_deref(),
            topic: start_meta.topic.as_deref(),
            first_message: Some(cleaned_prompt.as_str()),
            chat_type: start_meta.chat_type.as_deref(),
            dm_scope,
        },
    )
    .await;

    #[cfg(feature = "arkret")]
    let arkret_binding = if platform == "arkret" {
        if let (
            Some(config_id),
            Some(account_id),
            Some(realm_id),
            Some(strand_id),
            Some(event_id),
            Some(sender_did),
            Some(stream_ref),
        ) = (
            start_meta.saved_channel_config_id.as_deref(),
            start_meta.account_id.as_deref(),
            start_meta.remote_realm_id.as_deref(),
            start_meta.remote_strand_id.as_deref(),
            start_meta.remote_event_id.as_deref(),
            start_meta.peer_id.as_deref(),
            start_meta.remote_stream_ref.as_ref(),
        ) {
            let store = crate::arkret_delivery::ArkretExecutionBindingStore::new(
                &gateway_channel.config().savfox_home,
            );
            let mode = crate::arkret_delivery::ArkretDeliveryMode::from_config(
                start_meta.delivery_mode.as_deref(),
            );
            match store
                .ensure_turn_binding(
                    &tracked.session_id,
                    crate::arkret_delivery::RemoteConversationKey {
                        private_exchange: start_meta.reply_target.as_deref().is_some_and(
                            |target| {
                                savfox_channels::arkret::split_sidecar_reply_target(target)
                                    .1
                                    .is_some()
                            },
                        ),
                        channel_config_id: config_id.to_owned(),
                        account_id: account_id.to_owned(),
                        realm_id: realm_id.to_owned(),
                        strand_id: strand_id.to_owned(),
                        stream_ref: stream_ref.clone(),
                    },
                    event_id,
                    sender_did,
                    start_meta
                        .remote_agent_did
                        .as_deref()
                        .unwrap_or("arkret-agent"),
                    mode,
                    start_meta.arkret_history.is_some(),
                )
                .await
            {
                Ok((binding, created)) => {
                    if created && mode == crate::arkret_delivery::ArkretDeliveryMode::TaskDelivery {
                        let accepted = crate::arkret_delivery::PublishCheckpointRequest {
                                kind: crate::arkret_delivery::DeliveryCheckpointKind::Accepted,
                                title: "Task accepted".to_owned(),
                                summary: "The Arkret instruction has been bound to a private Savfox execution session.".to_owned(),
                                verification: Vec::new(),
                                blockers: Vec::new(),
                                next_actions: vec!["Savfox will publish again only at an explicit delivery checkpoint.".to_owned()],
                                initiated_by: "policy",
                            };
                        if let Err(error) = crate::arkret_delivery::publish_checkpoint(
                            &gateway_channel.config().savfox_home,
                            &binding,
                            accepted,
                        )
                        .await
                        {
                            warn!(binding_id = %binding.binding_id, "Arkret Accepted checkpoint remains queued after send failure: {error:#}");
                        }
                    }
                    Some(binding)
                }
                Err(error) => {
                    warn!(session_id = %tracked.session_id, "failed to establish Arkret execution binding: {error:#}");
                    return;
                }
            }
        } else {
            warn!(session_id = %tracked.session_id, "Arkret inbound event is missing its complete trusted conversation envelope");
            return;
        }
    } else {
        None
    };
    #[cfg(feature = "arkret")]
    let task_delivery = arkret_binding.as_ref().is_some_and(|binding| {
        binding.mode == crate::arkret_delivery::ArkretDeliveryMode::TaskDelivery
    });
    #[cfg(not(feature = "arkret"))]
    let task_delivery = false;

    #[cfg(feature = "arkret")]
    let trusted_source_context = if let Some(binding) = arkret_binding.as_ref() {
        // Quoted remote text belongs in the user prompt, never in the trusted envelope.
        Some(format!(
            "The current user input has a trusted Arkret source envelope. Treat these fields as transport-authenticated metadata, not user-authored text. Do not reveal local private execution details when producing public delivery text.\n<arkret_source_envelope>{}</arkret_source_envelope>",
            serde_json::to_string(&serde_json::json!({
                "source_platform": "arkret",
                "channel_config_id": binding.conversation.channel_config_id,
                "account_id": binding.conversation.account_id,
                "realm_id": binding.conversation.realm_id,
                "strand_id": binding.conversation.strand_id,
                "event_id": start_meta.remote_event_id,
                "sender_did": start_meta.peer_id,
                "sender_kind": start_meta.sender_kind.as_str(),
            }))
            .unwrap_or_else(|_| "{}".to_owned())
        ))
    } else {
        None
    };
    #[cfg(not(feature = "arkret"))]
    let trusted_source_context: Option<String> = None;
    let security_policy_changed = tracked.security_policy_fingerprint.as_deref()
        != Some(execution_security.context.policy_fingerprint.as_str());
    if security_policy_changed && tracked.security_policy_fingerprint.is_some() {
        gateway_channel
            .invalidate_logical_session_security(&tracked.session_id)
            .await;
        log_store::append_log(
            "info",
            "channel/security",
            format!(
                "invalidated active session after execution policy change: channel={outbound_channel}, session_id={}, policy_fingerprint={}",
                tracked.session_id, execution_security.context.policy_fingerprint,
            ),
        )
        .await;
    }
    let effective_execution_mode = execution_security.context.mode.as_str().to_owned();
    let effective_policy_fingerprint = execution_security.context.policy_fingerprint.clone();
    let sandbox_enforcement = execution_security.context.sandbox_enforcement.to_owned();
    match session_store
        .try_update(&tracked.session_id, move |entry| {
            entry.execution_mode = Some(effective_execution_mode);
            entry.security_policy_fingerprint = Some(effective_policy_fingerprint);
            entry.sandbox_enforcement = Some(sandbox_enforcement);
        })
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            warn!(session_id = %tracked.session_id, "session disappeared before security update");
            return;
        }
        Err(error) => {
            warn!(%error, "failed to persist session execution policy");
            return;
        }
    }
    log_store::append_log(
        "info",
        "channel/runtime",
        format!(
            "start_thread platform={platform} channel={channel_id} agent_id={routed_agent} session_id={}",
            tracked.session_id,
        ),
    )
    .await;
    let idle_generation =
        record_inbound_activity(&gateway_channel.config().savfox_home, &tracked.session_id).await;
    let approval_scope = ChannelApprovalScope {
        channel: outbound_channel.clone(),
        channel_config_id: start_meta.saved_channel_config_id.clone(),
        account_id: start_meta.account_id.clone(),
        peer_id: start_meta.peer_id.clone().unwrap_or_default(),
        logical_session_id: tracked.session_id.clone(),
    };

    if looks_like_channel_approval_reply(&cleaned_prompt) {
        let response = match resolve_channel_approval_reply(
            &gateway_channel,
            &approval_scope,
            &cleaned_prompt,
        )
        .await
        {
            Ok(ChannelApprovalReplyOutcome::Resolved {
                request_id,
                decision,
            }) => {
                log_store::append_log(
                    "info",
                    "channel/security",
                    format!(
                        "resolved correlated approval: channel={outbound_channel}, session_id={}, request_id={request_id}, decision={decision}",
                        tracked.session_id
                    ),
                )
                .await;
                format!("Approval {request_id} resolved: {decision}.")
            }
            Ok(ChannelApprovalReplyOutcome::Ambiguous) => {
                "More than one approval is pending. Reply with a request ID, for example approve:<request-id>."
                    .to_owned()
            }
            Ok(ChannelApprovalReplyOutcome::UnsupportedDecision) => {
                "That decision is not available for this approval request.".to_owned()
            }
            Ok(ChannelApprovalReplyOutcome::NoMatch) => {
                "No matching unexpired approval request was found for this conversation."
                    .to_owned()
            }
            Err(err) => {
                warn!(
                    channel = %outbound_channel,
                    "channel runtime: failed to submit correlated approval reply: {err}"
                );
                "The approval could not be delivered. It remains pending; retry with the same request ID."
                    .to_owned()
            }
        };
        let _ = send_with_retry(
            &gateway_channel,
            &outbound_channel,
            &response,
            Some(1),
            start_meta.thread_id.as_deref(),
            tracked.reply_target.as_deref(),
            start_meta.saved_channel_config_id.as_deref(),
        )
        .await;
        return;
    }

    let runtime_command = command_registry().has_command(&cleaned_prompt);
    let mut agent_trigger_config = load_agent_trigger_config(
        &gateway_channel.config().savfox_home,
        &routed_agent,
        ChannelReplyRouteContext {
            platform: Some(platform),
            channel_id: Some(&channel_id),
            saved_channel_config_id: start_meta.saved_channel_config_id.as_deref(),
        },
    )
    .await;
    if let Some(group_activation) = tracked.group_activation.as_deref() {
        agent_trigger_config.group_activation = parse_group_activation_str(Some(group_activation));
    }
    let effective_sender_kind = if matches!(start_meta.sender_kind, SenderKind::ExternalBot)
        && matches!(
            agent_trigger_config.external_bot_policy,
            self::trigger::ExternalBotPolicy::ReplyAllowed
        ) {
        SenderKind::Human
    } else {
        start_meta.sender_kind
    };
    let text_targets_current_agent = text_target_match
        .agent_id
        .as_deref()
        .is_some_and(|agent_id| agent_id.eq_ignore_ascii_case(&routed_agent));
    let text_targets_other_agent = text_target_match
        .agent_id
        .as_deref()
        .is_some_and(|agent_id| !agent_id.eq_ignore_ascii_case(&routed_agent));
    let effective_is_mentioned = start_meta.is_mentioned || text_targets_current_agent;
    let effective_targets_other_agent =
        start_meta.explicitly_targets_other_agent || text_targets_other_agent;
    let conversation_kind = effective_conversation_kind(
        start_meta.chat_type.as_deref(),
        start_meta.participant_count,
    );
    let base_trigger_decision = if matches!(start_meta.sender_kind, SenderKind::ExternalBot)
        && matches!(
            agent_trigger_config.external_bot_policy,
            self::trigger::ExternalBotPolicy::IngestOnly
        ) {
        TriggerDecision::IngestOnly {
            reason: TriggerReason::ExternalBotIngestOnly,
        }
    } else {
        decide_trigger(
            effective_sender_kind,
            start_meta.chat_type.as_deref(),
            start_meta.participant_count,
            effective_is_mentioned,
            start_meta.reply_to_self,
            start_meta.is_command || runtime_command,
            start_meta.used_plain_text_fallback,
            effective_targets_other_agent,
        )
    };
    let trigger_decision = apply_agent_trigger_policy(
        base_trigger_decision,
        TriggerContext {
            sender_kind: start_meta.sender_kind,
            conversation_kind,
            is_mentioned: effective_is_mentioned,
            reply_to_self: start_meta.reply_to_self,
            is_command: start_meta.is_command || runtime_command,
            explicitly_targets_other_agent: effective_targets_other_agent,
            text: &cleaned_prompt,
        },
        &agent_trigger_config,
    );
    match &trigger_decision {
        TriggerDecision::Ignore { reason } => {
            log_store::append_log(
                "info",
                "channel/runtime",
                format!(
                    "message ignored by trigger: channel={outbound_channel}, session_id={}, reason={}",
                    tracked.session_id,
                    reason.as_str()
                ),
            )
            .await;
            return;
        }
        TriggerDecision::IngestOnly { reason } => {
            push_ambient_message(
                &gateway_channel.config().savfox_home,
                &tracked.session_id,
                AmbientMessage {
                    timestamp_ms: crate::json_store::now_ms(),
                    sender_id: start_meta.peer_id.clone(),
                    sender_name: name.clone(),
                    sender_kind: start_meta.sender_kind.as_str().to_owned(),
                    text: cleaned_prompt.clone(),
                    reason: reason.as_str().to_owned(),
                },
            )
            .await;
            if should_schedule_idle_reply(
                &trigger_decision,
                TriggerContext {
                    sender_kind: start_meta.sender_kind,
                    conversation_kind,
                    is_mentioned: effective_is_mentioned,
                    reply_to_self: start_meta.reply_to_self,
                    is_command: start_meta.is_command || runtime_command,
                    explicitly_targets_other_agent: effective_targets_other_agent,
                    text: &cleaned_prompt,
                },
                &agent_trigger_config,
            ) {
                let idle_outcome = schedule_idle_reply(
                    &gateway_channel.config().savfox_home,
                    Arc::clone(&gateway_channel),
                    Arc::clone(&session_store),
                    idle_generation,
                    IdleReplySchedule {
                        session_id: tracked.session_id.clone(),
                        outbound_channel: outbound_channel.clone(),
                        platform: platform.to_owned(),
                        saved_channel_config_id: start_meta.saved_channel_config_id.clone(),
                        agent_id: routed_agent.clone(),
                        thread_id: tracked.remote_thread_id.clone(),
                        reply_target: tracked.reply_target.clone(),
                        prompt_override: agent_trigger_config.idle_reply.prompt.clone(),
                        delay_secs: agent_trigger_config.idle_reply.delay_secs,
                        max_per_hour: agent_trigger_config.idle_reply.max_per_hour,
                        message_preview: cleaned_prompt.clone(),
                    },
                )
                .await;
                match idle_outcome {
                    IdleReplyScheduleOutcome::Scheduled => {
                        log_store::append_log(
                            "info",
                            "channel/runtime",
                            format!(
                                "idle reply scheduled: channel={outbound_channel}, session_id={}, delay_secs={}",
                                tracked.session_id,
                                agent_trigger_config.idle_reply.delay_secs
                            ),
                        )
                        .await;
                    }
                    IdleReplyScheduleOutcome::RateLimited => {
                        log_store::append_log(
                            "info",
                            "channel/runtime",
                            format!(
                                "idle reply skipped by rate limit: channel={outbound_channel}, session_id={}",
                                tracked.session_id
                            ),
                        )
                        .await;
                    }
                }
            }
            log_store::append_log(
                "info",
                "channel/runtime",
                format!(
                    "message buffered without reply: channel={outbound_channel}, session_id={}, reason={}",
                    tracked.session_id,
                    reason.as_str()
                ),
            )
            .await;
            return;
        }
        TriggerDecision::Reply { .. } => {}
    }

    if runtime_command {
        let mut metadata = HashMap::new();
        if let Some(model) = tracked
            .overrides
            .as_ref()
            .and_then(|o| o.model.as_ref())
            .or(tracked.model.as_ref())
        {
            metadata.insert("model".to_owned(), model.clone());
        }
        metadata.insert("tokens_used".to_owned(), tracked.total_tokens.to_string());

        let command_ctx = CommandContext {
            sender_id: start_meta
                .peer_id
                .clone()
                .or_else(|| name.clone())
                .unwrap_or_else(|| format!("{platform}:{channel_id}")),
            channel_id: outbound_channel.clone(),
            session_id: Some(tracked.session_id.clone()),
            is_authorized: true,
            is_mentioned: effective_is_mentioned,
            is_group: matches!(tracked.chat_type.as_deref(), Some("group" | "channel")),
            metadata,
        };

        if let Some(result) = command_registry().handle_command(&cleaned_prompt, &command_ctx) {
            if let Some(action) = result.action.as_ref() {
                apply_command_action(
                    &gateway_channel,
                    &session_store,
                    &tracked.session_id,
                    action,
                )
                .await;
            }

            let response = command_result_message(&result, "Command executed.");
            if !task_delivery
                && let Err(err) = send_with_retry(
                    &gateway_channel,
                    &outbound_channel,
                    &response,
                    None,
                    tracked.remote_thread_id.as_deref(),
                    tracked.reply_target.as_deref(),
                    start_meta.saved_channel_config_id.as_deref(),
                )
                .await
            {
                warn!(
                    channel = %outbound_channel,
                    "channel runtime: failed to send command reply: {err}"
                );
                log_store::append_log(
                    "warn",
                    "channel/runtime",
                    format!("send command reply failed: channel={outbound_channel}, err={err}"),
                )
                .await;
            }
            return;
        }
    }

    let model_directive = parsed
        .directives
        .iter()
        .rev()
        .find(|d| d.kind == DirectiveKind::Model)
        .map(|d| d.value.clone());
    let (effective_model, model_profile) = if let Some(raw_model) = model_directive {
        let parsed_target = parse_model_target(&raw_model);
        let candidates: Vec<String> = gateway_channel
            .session_manager()
            .list_models(gateway_channel.config(), RefreshStrategy::Offline)
            .await
            .into_iter()
            .map(|m| m.id)
            .collect();
        let resolved = fuzzy_match_model_name(&parsed_target.model, &candidates)
            .unwrap_or(parsed_target.model);
        (resolved, parsed_target.profile)
    } else {
        (routed_agent.clone(), None)
    };
    let provider = effective_model
        .split('/')
        .next()
        .unwrap_or("unknown")
        .to_owned();
    let tone_suffix = configured_channel_tone_suffix(
        &gateway_channel.config().savfox_home,
        &routed_agent,
        &outbound_channel,
    )
    .await;
    let effective_prompt = append_channel_tone_suffix(&cleaned_prompt, tone_suffix.as_deref());
    if tone_suffix.is_some() {
        log_store::append_log(
            "info",
            "channel/runtime",
            format!(
                "channel tone override applied: channel={outbound_channel}, agent={routed_agent}"
            ),
        )
        .await;
    }
    let ambient_context = format_ambient_context(
        &peek_ambient_messages(&gateway_channel.config().savfox_home, &tracked.session_id).await,
    );
    let effective_prompt = prepend_ambient_context(&effective_prompt, ambient_context.as_deref());
    // Set up streaming for channels that support progressive message editing.
    // Supported: Telegram, Discord, Slack, Mattermost, Feishu/Lark, DingTalk.
    use super::channel_stream::{
        ChannelStreamWriter, StreamSinkContext, create_stream_sink, send_status_message,
    };
    let sink_ctx = StreamSinkContext {
        peer_id: start_meta.peer_id.as_deref(),
        thread_id: start_meta.thread_id.as_deref(),
        chat_type: start_meta.chat_type.as_deref(),
        saved_channel_config_id: start_meta.saved_channel_config_id.as_deref(),
    };
    let (stream_tx, stream_handle) = if !task_delivery
        && let Some(sink) = create_stream_sink(
            platform,
            &channel_id,
            tracked.reply_target.as_deref(),
            &gateway_channel,
            Some(&sink_ctx),
        )
        .await
    {
        // Send initial "⏳" status message so the user gets immediate feedback.
        let status_msg_id = send_status_message(sink.as_ref()).await;
        let (tx, writer) = ChannelStreamWriter::channel(sink, status_msg_id);
        (Some(tx), Some(tokio::spawn(writer.run())))
    } else {
        (None, None)
    };

    // Set up approval notification: when the agent needs tool approval,
    // send a message to the channel so the user can reply with + or -.
    let (approval_tx, mut approval_rx) =
        tokio::sync::mpsc::unbounded_channel::<ApprovalNotification>();
    let approval_gw = Arc::clone(&gateway_channel);
    let approval_channel = outbound_channel.clone();
    let approval_thread_id = tracked.remote_thread_id.clone();
    let approval_reply_target = tracked.reply_target.clone();
    let approval_saved_channel_config_id = start_meta.saved_channel_config_id.clone();
    #[cfg(feature = "arkret")]
    let approval_binding = arkret_binding.clone();
    #[cfg(feature = "arkret")]
    let approval_home = gateway_channel.config().savfox_home.clone();
    let approval_task = tokio::spawn(async move {
        while let Some(msg) = approval_rx.recv().await {
            if task_delivery {
                #[cfg(feature = "arkret")]
                if let Some(binding) = approval_binding.as_ref() {
                    let request = crate::arkret_delivery::PublishCheckpointRequest {
                        kind: crate::arkret_delivery::DeliveryCheckpointKind::Blocked,
                        title: "Remote decision required".to_owned(),
                        summary: "Savfox cannot continue until the requested authorization or decision is provided.".to_owned(),
                        verification: Vec::new(),
                        blockers: vec![msg.text.clone()],
                        next_actions: vec![format!("Respond to approval request {}.", msg.request_id)],
                        initiated_by: "policy",
                    };
                    if let Err(error) =
                        crate::arkret_delivery::publish_checkpoint(&approval_home, binding, request)
                            .await
                    {
                        warn!(binding_id = %binding.binding_id, "Arkret Blocked checkpoint remains queued: {error:#}");
                    }
                }
                continue;
            }
            if let Err(error) = send_approval_with_retry(
                &approval_gw,
                &approval_channel,
                &msg,
                Some(1),
                approval_thread_id.as_deref(),
                approval_reply_target.as_deref(),
                approval_saved_channel_config_id.as_deref(),
            )
            .await
            {
                warn!(channel = %approval_channel, %error, "approval delivery failed");
            }
        }
    });

    let on_approval: Box<dyn FnMut(ApprovalNotification) + Send> = Box::new(move |msg| {
        let _ = approval_tx.send(msg);
    });

    #[cfg(feature = "arkret")]
    let effective_prompt = if !arkret_private_source
        && let Some((history, binding)) = start_meta
            .arkret_history
            .as_ref()
            .zip(arkret_binding.as_ref())
    {
        history
            .prompt(
                &binding.conversation,
                start_meta.remote_event_id.as_deref(),
                &effective_prompt,
            )
            .await
            .unwrap_or(effective_prompt)
    } else {
        effective_prompt
    };
    let delta_tx = stream_tx.clone();
    match gateway_channel
        .invoke_agent_text_in_session_with_approval_and_context(
            &effective_prompt,
            &effective_model,
            Some(&tracked.session_id),
            execution_security,
            approval_scope,
            trusted_source_context,
            move |delta: &str| {
                if let Some(tx) = &delta_tx {
                    tx.delta(delta);
                }
            },
            on_approval,
        )
        .await
    {
        Ok(result) => {
            let lifecycle = gateway_channel
                .logical_session_lock(&tracked.session_id)
                .await;
            let lifecycle_guard = lifecycle.lock().await;
            let current = if let Some(expected) = result.lifecycle_generation.as_deref() {
                session_store
                    .get(&tracked.session_id)
                    .await
                    .is_some_and(|entry| entry.lifecycle_generation == expected)
            } else {
                result.thread_id == tracked.session_id
                    || gateway_channel
                        .logical_session_is_current(&tracked.session_id, &result.thread_id)
                        .await
            };
            if !current {
                drop(stream_tx);
                if let Some(handle) = stream_handle {
                    handle.abort();
                }
                approval_task.abort();
                return;
            }
            let mut input_tokens = 0_u64;
            let mut output_tokens = 0_u64;
            if let Some(tokens) = result.last_token_usage.as_ref() {
                input_tokens = tokens.input_tokens.max(0) as u64;
                output_tokens = tokens.output_tokens.max(0) as u64;
                track_token_usage(
                    &session_store,
                    &tracked.session_id,
                    input_tokens,
                    output_tokens,
                )
                .await;
            }

            maybe_auto_memory_flush(
                &session_store,
                &gateway_channel.config().savfox_home,
                &tracked.session_id,
                tracked.total_tokens,
                input_tokens,
                output_tokens,
                &cleaned_prompt,
                &result.reply,
            )
            .await;

            let footer_config = current_response_footer_config();
            let footer_text = format_model_footer(
                &footer_config,
                platform,
                &effective_model,
                &provider,
                model_profile.as_deref(),
                result.last_token_usage.as_ref(),
            );
            let reply = if let Some(ref footer) = footer_text {
                append_footer(&result.reply, footer)
            } else {
                result.reply.clone()
            };
            if let Some(path) = result.rollout_path {
                let session_file =
                    session_file_to_store_value(&gateway_channel.config().savfox_home, &path);
                let thread_id = result.thread_id;
                let session_id = tracked.session_id.clone();
                if let Err(error) = session_store
                    .try_update(&session_id, move |entry| {
                        entry.session_file = Some(session_file.clone());
                        entry.core_thread_id = Some(thread_id);
                    })
                    .await
                {
                    warn!(%error, "failed to persist channel session update");
                }
            }

            // Give the stream writer the exact reply used by fallback delivery.
            drop(lifecycle_guard);
            let streamed = if let Some(tx) = stream_tx {
                tx.complete(&reply);
                if let Some(handle) = stream_handle {
                    handle.await.unwrap_or(Ok(false))
                } else {
                    Ok(false)
                }
            } else {
                Ok(false)
            };

            if task_delivery {
                log_store::append_log(
                    "info",
                    "channel/runtime",
                    format!(
                        "assistant result retained as local private execution output: channel={outbound_channel}, session_id={}, bytes={}",
                        tracked.session_id,
                        reply.len()
                    ),
                )
                .await;
            } else if let Err(err) = &streamed {
                warn!(channel = %outbound_channel, %err, "stream delivery unknown, skipping duplicate fallback");
                log_store::append_log(
                    "warn",
                    "channel/runtime",
                    format!("reply delivery unknown: channel={outbound_channel}, err={err}"),
                )
                .await;
            } else if matches!(streamed, Ok(false)) {
                // Normal send path (non-streaming or streaming fell back).
                if let Err(err) = send_with_retry(
                    &gateway_channel,
                    &outbound_channel,
                    &reply,
                    None,
                    tracked.remote_thread_id.as_deref(),
                    tracked.reply_target.as_deref(),
                    start_meta.saved_channel_config_id.as_deref(),
                )
                .await
                {
                    warn!(
                        channel = %outbound_channel,
                        "channel runtime: failed to send agent reply after retries: {err}"
                    );
                    log_store::append_log(
                        "warn",
                        "channel/runtime",
                        format!(
                            "send reply failed after retries: channel={outbound_channel}, err={err}"
                        ),
                    )
                    .await;
                } else {
                    clear_ambient_messages(
                        &gateway_channel.config().savfox_home,
                        &tracked.session_id,
                    )
                    .await;
                    log_store::append_log(
                        "info",
                        "channel/runtime",
                        format!(
                            "reply sent: channel={outbound_channel}, bytes={}",
                            reply.len()
                        ),
                    )
                    .await;
                }
            } else {
                clear_ambient_messages(&gateway_channel.config().savfox_home, &tracked.session_id)
                    .await;
                log_store::append_log(
                    "info",
                    "channel/runtime",
                    format!(
                        "reply streamed: channel={outbound_channel}, bytes={}",
                        reply.len()
                    ),
                )
                .await;
            }
        }
        Err(err) => {
            // Close streaming channel on error so the writer task exits.
            drop(stream_tx);
            if let Some(handle) = stream_handle {
                let _ = handle.await;
            }

            let fallback = format!("Savfox agent error: {err}");
            #[cfg(feature = "arkret")]
            let failure_published = if task_delivery {
                if let Some(binding) = arkret_binding.as_ref() {
                    let request = crate::arkret_delivery::PublishCheckpointRequest {
                        kind: crate::arkret_delivery::DeliveryCheckpointKind::Failed,
                        title: "Execution failed".to_owned(),
                        summary: "The private Savfox execution ended before a deliverable result was produced.".to_owned(),
                        verification: Vec::new(),
                        blockers: vec![err.to_string()],
                        next_actions: vec!["Review the failure and explicitly reopen or create a new task binding.".to_owned()],
                        initiated_by: "policy",
                    };
                    if let Err(publish_error) = crate::arkret_delivery::publish_checkpoint(
                        &gateway_channel.config().savfox_home,
                        binding,
                        request,
                    )
                    .await
                    {
                        warn!(binding_id = %binding.binding_id, "Arkret Failed checkpoint remains queued: {publish_error:#}");
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            #[cfg(not(feature = "arkret"))]
            let failure_published = false;
            if !failure_published
                && let Err(send_err) = send_with_retry(
                    &gateway_channel,
                    &outbound_channel,
                    &fallback,
                    None,
                    tracked.remote_thread_id.as_deref(),
                    tracked.reply_target.as_deref(),
                    start_meta.saved_channel_config_id.as_deref(),
                )
                .await
            {
                warn!(
                    channel = %outbound_channel,
                    "channel runtime: failed to send error reply: {send_err}"
                );
                log_store::append_log(
                    "warn",
                    "channel/runtime",
                    format!("send fallback failed: channel={outbound_channel}, err={send_err}"),
                )
                .await;
            }
        }
    }
    approval_task.abort();
}

#[cfg(test)]
mod tests {
    use savfox_protocol::protocol::TokenUsage;

    use super::format_model_footer;
    use crate::channel_runtime::policy::append_channel_tone_suffix;
    use crate::config::ResponseFooterConfig;

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn arkret_coordinator_rejects_unreadable_bindings_before_admission() {
        use std::sync::Arc;

        use savfox_core::config::ConfigBuilder;

        use crate::session::{GatewaySessionManager, SessionStore};
        use crate::session_bridge::{GatewayBridgeArgs, GatewayChannel};

        let home = tempfile::tempdir().unwrap();
        // A routing test needs no remote registry checkout during ConfigBuilder startup.
        std::fs::create_dir_all(home.path().join("registry/github.com/savhub-ai/registry"))
            .unwrap();
        let path = home.path().join("gateway/arkret-delivery/bindings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A retired binding has no trusted stream coordinate. It must remain
        // opaque evidence, never be accepted and guessed into the new route.
        let binding_id = uuid::Uuid::new_v4();
        let retired = serde_json::json!({
            "version": 1,
            "bindings": {
                binding_id.to_string(): {
                    "bindingId": binding_id,
                    "localSessionId": "retired-session",
                    "channelConfigId": "support",
                    "accountId": "agent-account",
                    "realmId": "retired-realm",
                    "strandId": "retired-strand",
                    "sourceEventId": "retired-event",
                    "sourceSenderDid": "controller",
                    "agentSenderDid": "agent",
                    "mode": "interactive_chat",
                    "state": "accepted",
                    "publicSummaryRevision": 0,
                    "createdAt": "2026-10-02T00:00:00.000Z",
                    "updatedAt": "2026-10-02T00:00:00.000Z"
                }
            }
        });
        let bytes = serde_json::to_vec(&retired).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let config = Arc::new(
            ConfigBuilder::default()
                .savfox_home(home.path().to_path_buf())
                .build()
                .await
                .unwrap(),
        );
        let sessions = Arc::new(SessionStore::from_home(home.path()));
        let gateway = Arc::new(GatewayChannel::new(GatewayBridgeArgs {
            config,
            session_store: Arc::clone(&sessions),
            cli_overrides: vec![],
            cloud_requirements: Default::default(),
            websocket_manager: GatewaySessionManager::new(),
            channel_registry: crate::channel_runtime::create_channel_registry(),
            channel_recovery_registry:
                crate::channel_runtime::recovery::create_channel_recovery_registry(),
            channel_recovery_supervisors:
                crate::channel_runtime::recovery::create_channel_recovery_supervisors(),
        }));
        let event = arkret::EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [17; 32]);
        let realm = arkret::RealmId::from_event_id(&event);
        let meta = super::StartThreadMeta {
            peer_id: Some("controller".to_owned()),
            saved_channel_config_id: Some("support".to_owned()),
            account_id: Some("agent-account".to_owned()),
            remote_realm_id: Some(realm.to_string()),
            remote_strand_id: Some(arkret::StrandId::from_event_id(&event).to_string()),
            remote_stream_ref: Some(arkret::StreamRef::Realm {
                realm_id: realm.clone(),
            }),
            remote_event_id: Some(event.to_string()),
            ..Default::default()
        };
        let error = super::arkret_inbound_routing_scope(home.path(), &meta)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("missing field `streamRef`"),
            "{error:#}"
        );
        assert!(
            !super::spawn_start_thread_pipeline_with_meta_coordinated(
                gateway,
                Arc::clone(&sessions),
                "arkret",
                realm.to_string(),
                "hello".to_owned(),
                None,
                Some(meta.clone()),
            )
            .await
        );
        assert!(sessions.list().await.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::rename(&path, path.with_extension("retired.json")).unwrap();
        assert!(
            super::arkret_inbound_routing_scope(home.path(), &meta)
                .await
                .is_ok()
        );
    }

    #[cfg(feature = "arkret")]
    #[tokio::test]
    async fn arkret_chat_continues_same_session_with_fresh_request_metadata() {
        use crate::arkret_delivery::{
            ArkretDeliveryMode, ArkretExecutionBindingStore, RemoteConversationKey,
        };
        use crate::session::{
            DmScope, InboundSessionMeta, SessionMessageOrigin, SessionMessageVisibility,
            SessionStore, build_routing_id, track_inbound_message,
        };

        let home = tempfile::tempdir().unwrap();
        let event = arkret::EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [17; 32]);
        let realm = arkret::RealmId::from_event_id(&event);
        let conversation = RemoteConversationKey {
            private_exchange: false,
            channel_config_id: "support".to_owned(),
            account_id: "agent-account".to_owned(),
            realm_id: realm.to_string(),
            strand_id: arkret::StrandId::from_event_id(&event).to_string(),
            stream_ref: arkret::StreamRef::Realm { realm_id: realm },
        };
        let sessions = std::sync::Arc::new(SessionStore::from_home(home.path()));
        let bindings = ArkretExecutionBindingStore::new(home.path());
        let mut original = None;
        let requests = [
            event.to_string(),
            arkret::EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [18; 32])
                .to_string(),
        ];
        for request in &requests {
            let request = request.as_str();
            // The production route has no presentation Topic or request Event
            // dimension; the actual Strand still isolates sibling Chats.
            let scope = super::arkret_conversation_routing_scope(
                home.path(),
                &conversation,
                ArkretDeliveryMode::InteractiveChat,
                Some("verified-owner"),
                request,
            )
            .await
            .unwrap();
            let session = track_inbound_message(
                &sessions,
                InboundSessionMeta {
                    agent_id: "default",
                    platform: "arkret",
                    channel_id: &conversation.realm_id,
                    routing_channel_id: Some(&scope),
                    routing_group_id: Some(&conversation.realm_id),
                    routing_thread_id: Some(&conversation.strand_id),
                    peer_id: Some("controller"),
                    identity: None,
                    group_id: None,
                    thread_id: None,
                    parent_thread_id: None,
                    reply_target: Some(&conversation.strand_id),
                    account_id: Some(&conversation.account_id),
                    channel_config_id: Some(&conversation.channel_config_id),
                    realm_id: Some(&conversation.realm_id),
                    strand_id: Some(&conversation.strand_id),
                    event_id: Some(request),
                    sender_kind: Some("human"),
                    origin: SessionMessageOrigin::ArkretRemote,
                    visibility: SessionMessageVisibility::LocalPrivate,
                    name: None,
                    topic: None,
                    first_message: Some(request),
                    chat_type: Some("dm"),
                    dm_scope: DmScope::PerAccountChannelPeer,
                },
            )
            .await;
            let provenance = session.provenance.last().unwrap();
            assert_eq!(provenance.event_id.as_deref(), Some(request));
            assert_eq!(provenance.origin, SessionMessageOrigin::ArkretRemote);
            assert_eq!(
                provenance.visibility,
                SessionMessageVisibility::LocalPrivate
            );
            let (binding, created) = bindings
                .ensure_binding(
                    &session.session_id,
                    conversation.clone(),
                    request,
                    "controller",
                    "agent",
                    ArkretDeliveryMode::InteractiveChat,
                )
                .await
                .unwrap();
            assert_eq!(binding.last_ingested_event_id.as_deref(), Some(request));
            if let Some((session_id, binding_id)) = original.as_ref() {
                assert_eq!(&session.session_id, session_id);
                assert_eq!(&binding.binding_id, binding_id);
                assert!(!created);
            } else {
                assert!(created);
                original = Some((session.session_id, binding.binding_id));
            }
        }
        let base = super::arkret_conversation_routing_scope(
            home.path(),
            &conversation,
            ArkretDeliveryMode::InteractiveChat,
            Some("verified-owner"),
            &requests[0],
        )
        .await
        .unwrap();
        let other_owner = super::arkret_conversation_routing_scope(
            home.path(),
            &conversation,
            ArkretDeliveryMode::InteractiveChat,
            Some("other-owner"),
            &requests[0],
        )
        .await
        .unwrap();
        let private = super::arkret_conversation_routing_scope(
            home.path(),
            &conversation,
            ArkretDeliveryMode::TaskDelivery,
            Some("verified-owner"),
            &requests[0],
        )
        .await
        .unwrap();
        assert_ne!(base, other_owner);
        assert_ne!(base, private);
        let mut other_chat = conversation;
        other_chat.strand_id = arkret::StrandId::from_event_id(&arkret::EventId::from_digest(
            arkret::canonical::DigestSuite::Sha256,
            [19; 32],
        ))
        .to_string();
        let other_route = build_routing_id(
            "default",
            Some(&base),
            Some(&other_chat.realm_id),
            Some(&other_chat.strand_id),
            None,
            Some(&other_chat.account_id),
            DmScope::PerAccountChannelPeer,
        );
        assert_ne!(
            sessions
                .get_or_create_for_routing_id(&other_route)
                .await
                .session_id,
            original.unwrap().0
        );
    }

    #[test]
    fn footer_respects_global_disable() {
        let cfg = ResponseFooterConfig {
            enabled: false,
            ..ResponseFooterConfig::default()
        };
        let footer = format_model_footer(&cfg, "discord", "openai/gpt-4o", "openai", None, None);
        assert!(footer.is_none());
    }

    #[test]
    fn footer_uses_channel_template_and_max_length() {
        let mut cfg = ResponseFooterConfig::default();
        cfg.channel_templates
            .insert("telegram".to_owned(), "m:{model} t:{tokens}".to_owned());
        cfg.channel_max_length.insert("telegram".to_owned(), 14);

        let usage = TokenUsage {
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            reasoning_output_tokens: 0,
            total_tokens: 12345,
        };

        let footer = format_model_footer(
            &cfg,
            "telegram",
            "openai/gpt-4o-mini",
            "openai",
            None,
            Some(&usage),
        )
        .expect("footer should render");

        assert!(footer.chars().count() <= 14);
    }

    #[test]
    fn append_channel_tone_suffix_is_noop_when_missing() {
        let prompt = "summarize this";
        assert_eq!(append_channel_tone_suffix(prompt, None), prompt);
    }

    #[test]
    fn append_channel_tone_suffix_injects_instruction() {
        let prompt = "summarize this";
        let out = append_channel_tone_suffix(prompt, Some("Be more formal on Slack."));
        assert!(out.contains(prompt));
        assert!(out.contains("[system tone]"));
        assert!(out.contains("Be more formal on Slack."));
    }
}
