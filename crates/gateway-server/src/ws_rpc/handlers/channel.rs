use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::types::{INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, RpcResult};
use super::channel_management::load_nostr_profile;
use crate::channel::GatewayChannel;
use crate::session::{SessionEntry, SessionStore};

// ── Send / Wake / Channels ──────────────────────────────────────────────────

pub(crate) async fn handle_send(parameters: &Value, channel: &Arc<GatewayChannel>) -> RpcResult {
    let channel_id = parameters
        .get("channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = parameters
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let thread_id = parameters
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let reply_target = parameters
        .get("reply_target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let saved_channel_config_id = requested_channel_instance_id(parameters);

    if channel_id.is_empty() || text.is_empty() {
        return Err((
            INVALID_REQUEST,
            "missing 'channel' or 'text' parameter".to_owned(),
        ));
    }

    match channel
        .send_platform_message_with_context(
            channel_id,
            text,
            None,
            None,
            None,
            thread_id,
            reply_target,
            saved_channel_config_id,
            parameters.get("operation_id").and_then(Value::as_str),
        )
        .await
    {
        Ok(()) => Ok(json!({ "status": "sent" })),
        Err(err) => Err((INTERNAL_ERROR, format!("send error: {err}"))),
    }
}

pub(crate) async fn handle_send_metrics() -> RpcResult {
    let metrics = crate::channels::runtime::send_metrics_snapshot().await;
    Ok(json!({ "metrics": metrics }))
}

pub(crate) async fn handle_wake(parameters: &Value, channel: &Arc<GatewayChannel>) -> RpcResult {
    let message = parameters
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("wake");
    let agent = parameters
        .get("agent")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    let heartbeat = parameters
        .get("heartbeat")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if heartbeat {
        // Heartbeat mode: just acknowledge without invoking agent.
        return Ok(json!({ "status": "heartbeat", "timestamp": chrono::Utc::now().to_rfc3339() }));
    }

    match channel.invoke_agent_text(message, agent).await {
        Ok(reply) => Ok(json!({ "status": "awake", "response": reply })),
        Err(err) => Err((INTERNAL_ERROR, format!("wake error: {err}"))),
    }
}

fn catalog() -> impl Iterator<Item = savfox_gateway_shared::ChannelCapabilities> {
    savfox_gateway_shared::CHANNEL_CATALOG
        .iter()
        .map(|spec| spec.in_build(cfg!(feature = "arkret")))
}

pub(crate) async fn handle_channels_list(_channel: &Arc<GatewayChannel>) -> RpcResult {
    Ok(json!({"channels": catalog().collect::<Vec<_>>()}))
}

fn platform_status(spec: savfox_gateway_shared::ChannelCapabilities, configured: bool) -> Value {
    json!({"configured":configured, "running":false,"connected":false,"capabilities":spec})
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SavedChannelState {
    pub(crate) exists: bool,
    pub(crate) enabled: bool,
    pub(crate) ready: bool,
    pub(crate) channel_name: Option<String>,
    pub(crate) channel_slug: Option<String>,
    pub(crate) config: Option<savfox_core::config::channel_store::ChannelConfig>,
}

pub(crate) fn canonical_channel_platform(platform: &str) -> String {
    match platform.trim().to_ascii_lowercase().as_str() {
        "lark" => "feishu".to_owned(),
        other => other.to_owned(),
    }
}

fn channel_platform_matches_kind(kind: &str, platform: &str) -> bool {
    canonical_channel_platform(kind) == canonical_channel_platform(platform)
}

fn requested_channel_instance_id(parameters: &Value) -> Option<&str> {
    parameters
        .get("id")
        .or_else(|| parameters.get("config_id"))
        .or_else(|| parameters.get("configId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn first_non_empty_channel_config_string(
    map: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<String> {
    keys.iter().find_map(|key| {
        map.get(*key).and_then(|value| {
            let text = value.as_str()?.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_owned())
            }
        })
    })
}

fn first_channel_config_bool(map: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| map.get(*key).and_then(Value::as_bool))
}

fn channel_config_collection_len(
    map: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<u32> {
    keys.iter().find_map(|key| {
        let value = map.get(*key)?;
        if let Some(items) = value.as_array() {
            return Some(items.len() as u32);
        }
        if let Some(text) = value.as_str() {
            let count = text
                .lines()
                .flat_map(|line| line.split(','))
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .count();
            if count > 0 {
                return Some(count as u32);
            }
        }

        None
    })
}

fn arkret_mode_from_config_obj(map: &serde_json::Map<String, Value>) -> String {
    match first_non_empty_channel_config_string(map, &["mode"]).as_deref() {
        Some("applet") => "applet".to_owned(),
        Some("agent") => "agent".to_owned(),
        Some(_) | None => "invalid".to_owned(),
    }
}

fn arkret_namespace_count(map: &serde_json::Map<String, Value>) -> Option<u32> {
    let namespaces = map.get("namespaces").and_then(Value::as_object)?;
    let count = ["realms", "handles"]
        .into_iter()
        .filter_map(|key| namespaces.get(key).and_then(Value::as_array))
        .map(|items| items.len() as u32)
        .sum::<u32>();
    (count > 0).then_some(count)
}

#[cfg(any(test, feature = "arkret"))]
fn arkret_diagnostics_for_account(account_id: Option<&str>, diagnostics: Vec<Value>) -> Vec<Value> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            account_id.is_some()
                && diagnostic.get("account_id").and_then(Value::as_str) == account_id
        })
        .collect()
}

#[cfg(feature = "arkret")]
fn saved_arkret_agent_diagnostics(
    config: &savfox_core::config::channel_store::ChannelConfig,
) -> Vec<Value> {
    let account_id = savfox_channels::arkret::ArkretChannelConfig::from_channel_config(config)
        .and_then(|parsed| parsed.accounts.first().map(|account| account.id.clone()));
    arkret_diagnostics_for_account(
        account_id.as_deref(),
        crate::channels::arkret::arkret_account_runtime_diagnostics(&config.id),
    )
}

#[cfg(any(test, feature = "arkret"))]
fn insert_arkret_listener_summary(
    info: &mut serde_json::Map<String, Value>,
    diagnostics: Vec<Value>,
) {
    // A re-paired channel retains audit diagnostics for its retired account.
    // Only the account selected by the saved config can describe this runtime.
    let diagnostics =
        arkret_diagnostics_for_account(info.get("account_id").and_then(Value::as_str), diagnostics);
    let ready = diagnostics.iter().any(|diagnostic| {
        diagnostic
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && diagnostic
                .get("phase")
                .and_then(Value::as_str)
                .is_some_and(|phase| matches!(phase, "subscribing" | "dispatching"))
    });
    let phase = if ready {
        diagnostics
            .iter()
            .filter_map(|diagnostic| diagnostic.get("phase").and_then(Value::as_str))
            .find(|phase| matches!(*phase, "dispatching" | "subscribing"))
            .unwrap_or("subscribing")
    } else {
        diagnostics
            .iter()
            .filter_map(|diagnostic| diagnostic.get("phase").and_then(Value::as_str))
            .find(|phase| *phase == "retry_wait")
            .or_else(|| {
                diagnostics
                    .iter()
                    .filter_map(|diagnostic| diagnostic.get("phase").and_then(Value::as_str))
                    .next()
            })
            .unwrap_or("stopped")
    };
    let last_error = diagnostics.iter().find_map(|diagnostic| {
        diagnostic
            .get("last_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|error| !error.is_empty())
    });

    info.insert("runtime_ready".to_owned(), json!(ready));
    info.insert("runtime_phase".to_owned(), json!(phase));
    let reason = diagnostics
        .iter()
        .find_map(|diagnostic| diagnostic.get("last_reason_code").and_then(Value::as_str));
    info.insert("last_reason_code".to_owned(), json!(reason));
    info.insert("last_error".to_owned(), json!(last_error));
    info.insert("listener_diagnostics".to_owned(), json!(diagnostics));
}

fn arkret_saved_config_running(config: &savfox_core::config::channel_store::ChannelConfig) -> bool {
    #[cfg(not(feature = "arkret"))]
    {
        let _ = config;
        false
    }
    #[cfg(feature = "arkret")]
    {
        let Some(raw) = config.config.as_object() else {
            return false;
        };
        if arkret_mode_from_config_obj(raw) == "applet" {
            crate::channels::arkret_applet::is_arkret_applet_registered(&config.id)
        } else {
            saved_arkret_agent_diagnostics(config)
                .iter()
                .any(|diagnostic| diagnostic.get("running").and_then(Value::as_bool) == Some(true))
        }
    }
}

fn arkret_saved_config_connected(
    config: &savfox_core::config::channel_store::ChannelConfig,
) -> bool {
    #[cfg(not(feature = "arkret"))]
    {
        let _ = config;
        false
    }
    #[cfg(feature = "arkret")]
    {
        let Some(raw) = config.config.as_object() else {
            return false;
        };
        if arkret_mode_from_config_obj(raw) == "applet" {
            crate::channels::arkret_applet::is_arkret_applet_registered(&config.id)
        } else {
            saved_arkret_agent_diagnostics(config)
                .iter()
                .any(|diagnostic| {
                    diagnostic
                        .get("running")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        && diagnostic
                            .get("phase")
                            .and_then(Value::as_str)
                            .is_some_and(|phase| matches!(phase, "subscribing" | "dispatching"))
                })
        }
    }
}

pub(crate) fn saved_channel_config_ready(
    config: &savfox_core::config::channel_store::ChannelConfig,
) -> bool {
    let Some(raw) = config.config.as_object() else {
        return false;
    };

    match canonical_channel_platform(&config.kind).as_str() {
        "discord" => {
            first_non_empty_channel_config_string(raw, &["bot_token", "botToken", "token"])
                .is_some()
        }
        "telegram" => {
            first_non_empty_channel_config_string(raw, &["bot_token", "botToken", "token"])
                .is_some()
        }
        "slack" => first_non_empty_channel_config_string(raw, &["bot_token", "botToken", "token"])
            .is_some(),
        "webhook" => {
            first_non_empty_channel_config_string(
                raw,
                &["secret", "webhook_secret", "verify_token"],
            )
            .is_some()
                || first_non_empty_channel_config_string(
                    raw,
                    &["callback_url", "url", "webhook_url"],
                )
                .is_some()
        }
        "dingtalk" => {
            savfox_channels::dingtalk::DingtalkChannelConfig::from_channel_config(config).is_some()
        }
        "feishu" => savfox_channels::feishu::FeishuChannelConfig::from_channel_config(config)
            .is_some_and(|parsed| {
                parsed
                    .app_access_token
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
                    || (parsed
                        .app_id
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                        && parsed
                            .app_secret
                            .as_deref()
                            .is_some_and(|value| !value.trim().is_empty()))
            }),
        "matrix" => savfox_channels::matrix::MatrixChannelConfig::from_channel_config(config)
            .is_some_and(|parsed| parsed.is_ready()),
        "arkret" => {
            #[cfg(not(feature = "arkret"))]
            {
                false
            }
            #[cfg(feature = "arkret")]
            {
                if arkret_mode_from_config_obj(raw) == "applet" {
                    savfox_channels::arkret::applet::ArkretAppletConfig::from_channel_config(config)
                        .is_some_and(|parsed| parsed.validate().is_ok())
                } else {
                    savfox_channels::arkret::ArkretChannelConfig::from_channel_config(config)
                        .is_some_and(|parsed| parsed.validate().is_ok())
                }
            }
        }
        "mattermost" => {
            first_non_empty_channel_config_string(raw, &["server_url", "serverUrl"]).is_some()
                && first_non_empty_channel_config_string(raw, &["bot_token", "botToken", "token"])
                    .is_some()
        }
        "googlechat" => first_non_empty_channel_config_string(
            raw,
            &[
                "webhook_url",
                "webhookUrl",
                "incoming_webhook_url",
                "incomingWebhookUrl",
                "url",
            ],
        )
        .is_some(),
        "line" => first_non_empty_channel_config_string(
            raw,
            &[
                "channel_token",
                "channel_access_token",
                "channelAccessToken",
                "channelToken",
                "token",
                "access_token",
                "accessToken",
            ],
        )
        .is_some(),
        "whatsapp" => {
            first_non_empty_channel_config_string(raw, &["access_token", "accessToken"]).is_some()
                && first_non_empty_channel_config_string(raw, &["phone_number_id", "phoneNumberId"])
                    .is_some()
        }
        "qq" | "wechat" => first_non_empty_channel_config_string(
            raw,
            &["webhook_url", "webhookUrl", "send_url", "sendUrl", "url"],
        )
        .is_some(),
        "zalo" => {
            first_non_empty_channel_config_string(raw, &["app_id", "appId"]).is_some()
                && first_non_empty_channel_config_string(raw, &["app_secret", "appSecret"])
                    .is_some()
                && first_non_empty_channel_config_string(raw, &["access_token", "accessToken"])
                    .is_some()
        }
        "nextcloud" => {
            first_non_empty_channel_config_string(raw, &["server_url", "serverUrl"]).is_some()
                && first_non_empty_channel_config_string(raw, &["username", "user"]).is_some()
                && first_non_empty_channel_config_string(raw, &["password", "app_password"])
                    .is_some()
                && channel_config_collection_len(raw, &["rooms", "room_tokens"]).unwrap_or(0) > 0
        }
        "twitch" => {
            first_non_empty_channel_config_string(raw, &["bot_username", "botUsername"]).is_some()
                && first_non_empty_channel_config_string(raw, &["oauth_token", "oauthToken"])
                    .is_some()
                && channel_config_collection_len(raw, &["channels"]).unwrap_or(0) > 0
        }
        "tlon" => {
            first_non_empty_channel_config_string(raw, &["ship_url", "shipUrl"]).is_some()
                && first_non_empty_channel_config_string(raw, &["access_code", "accessCode"])
                    .is_some()
                && first_non_empty_channel_config_string(raw, &["ship_name", "shipName"]).is_some()
        }
        _ => !raw.is_empty(),
    }
}

pub(crate) fn saved_channel_state(
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
    platform: &str,
) -> SavedChannelState {
    let preferred = saved_configs
        .iter()
        .find(|cfg| {
            channel_platform_matches_kind(&cfg.kind, platform)
                && cfg.enabled
                && saved_channel_config_ready(cfg)
        })
        .or_else(|| {
            saved_configs
                .iter()
                .find(|cfg| channel_platform_matches_kind(&cfg.kind, platform) && cfg.enabled)
        })
        .or_else(|| {
            saved_configs
                .iter()
                .find(|cfg| channel_platform_matches_kind(&cfg.kind, platform))
        });

    SavedChannelState {
        exists: saved_configs
            .iter()
            .any(|cfg| channel_platform_matches_kind(&cfg.kind, platform)),
        enabled: saved_configs
            .iter()
            .any(|cfg| channel_platform_matches_kind(&cfg.kind, platform) && cfg.enabled),
        ready: saved_configs.iter().any(|cfg| {
            channel_platform_matches_kind(&cfg.kind, platform)
                && cfg.enabled
                && saved_channel_config_ready(cfg)
        }),
        channel_name: preferred.map(|cfg| cfg.name.clone()),
        channel_slug: preferred.map(|cfg| cfg.slug.clone()),
        config: preferred.cloned(),
    }
}

pub(crate) async fn load_saved_channel_configs(
    channel: &GatewayChannel,
) -> Vec<savfox_core::config::channel_store::ChannelConfig> {
    savfox_core::config::channel_store::list_channel_configs(&channel.config().savfox_home)
        .await
        .unwrap_or_default()
}

pub(crate) fn started_saved_channel_count(
    platform: &str,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
    started_channel_ids: &HashSet<String>,
) -> usize {
    saved_configs
        .iter()
        .filter(|config| {
            channel_platform_matches_kind(&config.kind, platform)
                && config.enabled
                && saved_channel_config_ready(config)
                && started_channel_ids.contains(&config.id)
        })
        .count()
}

fn runtime_channel_configured(
    platform: &str,
    runtime: &crate::channel::RuntimeBridgeSecrets,
) -> bool {
    match canonical_channel_platform(platform).as_str() {
        "discord" => {
            runtime.discord_bot_token.is_some() || std::env::var("DISCORD_BOT_TOKEN").is_ok()
        }
        "telegram" => {
            runtime.telegram_bot_token.is_some() || std::env::var("TELEGRAM_BOT_TOKEN").is_ok()
        }
        "slack" => runtime.slack_bot_token.is_some() || std::env::var("SLACK_BOT_TOKEN").is_ok(),
        "webhook" => {
            runtime.webhook_secret.is_some()
                || std::env::var("WEBHOOK_SECRET").is_ok()
                || std::env::var("WEBHOOK_CALLBACK_URL").is_ok()
        }
        "dingtalk" => {
            std::env::var("DINGTALK_WEBHOOK_URL").is_ok()
                || std::env::var("DINGTALK_ACCESS_TOKEN").is_ok()
        }
        "feishu" => {
            std::env::var("FEISHU_TENANT_ACCESS_TOKEN").is_ok()
                || std::env::var("FEISHU_APP_ACCESS_TOKEN").is_ok()
        }
        "matrix" => {
            std::env::var("MATRIX_ACCESS_TOKEN")
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
                || (std::env::var("MATRIX_PASSWORD")
                    .ok()
                    .is_some_and(|value| !value.trim().is_empty())
                    && std::env::var("MATRIX_USER_ID")
                        .ok()
                        .is_some_and(|value| !value.trim().is_empty()))
        }
        "whatsapp" => {
            std::env::var("WHATSAPP_ACCESS_TOKEN").is_ok()
                && std::env::var("WHATSAPP_PHONE_NUMBER_ID").is_ok()
        }
        "mattermost" => {
            std::env::var("MATTERMOST_URL").is_ok() && std::env::var("MATTERMOST_TOKEN").is_ok()
        }
        "googlechat" => std::env::var("GOOGLECHAT_WEBHOOK_URL").is_ok(),
        "line" => {
            std::env::var("LINE_CHANNEL_TOKEN").is_ok()
                || std::env::var("LINE_CHANNEL_ACCESS_TOKEN").is_ok()
        }
        "qq" => std::env::var("QQ_WEBHOOK_URL").is_ok(),
        "wechat" => std::env::var("WECHAT_WEBHOOK_URL").is_ok(),
        "twitch" => {
            std::env::var("TWITCH_OAUTH_TOKEN").is_ok()
                && std::env::var("TWITCH_BOT_USERNAME").is_ok()
        }
        "zalo" => std::env::var("ZALO_OA_ACCESS_TOKEN").is_ok(),
        _ => false,
    }
}

pub(crate) fn channel_is_configured(
    platform: &str,
    runtime: &crate::channel::RuntimeBridgeSecrets,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
    nostr_configured: bool,
) -> bool {
    let platform = canonical_channel_platform(platform);
    if platform == "nostr" {
        return nostr_configured;
    }

    runtime_channel_configured(&platform, runtime)
        || saved_channel_state(saved_configs, &platform).ready
}

fn insert_saved_channel_metadata(
    info: &mut serde_json::Map<String, Value>,
    platform: &str,
    saved_state: &SavedChannelState,
) {
    info.insert("saved".to_owned(), json!(saved_state.exists));
    if !saved_state.exists {
        return;
    }

    info.insert("enabled".to_owned(), json!(saved_state.enabled));
    if let Some(ref cfg) = saved_state.config
        && !cfg.id.is_empty()
    {
        info.insert("id".to_owned(), json!(cfg.id));
    }
    if let Some(name) = saved_state.channel_name.as_ref() {
        info.insert("channel_name".to_owned(), json!(name));
    }
    if let Some(slug) = saved_state.channel_slug.as_ref() {
        info.insert("slug".to_owned(), json!(slug));
    }

    let Some(config_obj) = saved_state
        .config
        .as_ref()
        .and_then(|config| config.config.as_object())
    else {
        return;
    };

    match canonical_channel_platform(platform).as_str() {
        "discord" => {
            let mode = first_non_empty_channel_config_string(
                config_obj,
                &[
                    "mode",
                    "event_mode",
                    "eventMode",
                    "inbound_mode",
                    "inboundMode",
                ],
            )
            .unwrap_or_else(|| "stream".to_owned());
            info.insert("mode".to_owned(), json!(mode));
            if let Some(guild_id) =
                first_non_empty_channel_config_string(config_obj, &["guild_id", "guildId"])
            {
                info.insert("guild_id".to_owned(), json!(guild_id));
            }
        }
        "telegram" => {
            let mode = if first_channel_config_bool(config_obj, &["polling"]).unwrap_or(false) {
                "polling"
            } else {
                "webhook"
            };
            info.insert("mode".to_owned(), json!(mode));
        }
        "slack" => {
            if let Some(workspace_name) = first_non_empty_channel_config_string(
                config_obj,
                &["workspace_name", "workspace", "team_name", "team"],
            ) {
                info.insert("workspace_name".to_owned(), json!(workspace_name));
            }
        }
        "matrix" => {
            if let Some(mode) = first_non_empty_channel_config_string(config_obj, &["mode"]) {
                info.insert("mode".to_owned(), json!(mode));
            }
            if let Some(homeserver) = first_non_empty_channel_config_string(
                config_obj,
                &["homeserver", "homeserver_url", "server_url"],
            ) {
                info.insert("homeserver".to_owned(), json!(homeserver));
            }
            if let Some(user_id) =
                first_non_empty_channel_config_string(config_obj, &["userId", "user_id"])
            {
                info.insert("user_id".to_owned(), json!(user_id));
            }
            if let Some(sender_localpart) = first_non_empty_channel_config_string(
                config_obj,
                &["senderLocalpart", "sender_localpart"],
            ) {
                info.insert("sender_localpart".to_owned(), json!(sender_localpart));
            }
            if let Some(public_url) =
                first_non_empty_channel_config_string(config_obj, &["publicUrl", "public_url"])
            {
                info.insert("appservice_url".to_owned(), json!(public_url));
            }
        }
        "arkret" => {
            let mode = arkret_mode_from_config_obj(config_obj);
            info.insert("mode".to_owned(), json!(&mode));
            if let Some(base_url) =
                first_non_empty_channel_config_string(config_obj, &["baseUrl", "base_url", "url"])
            {
                info.insert("base_url".to_owned(), json!(base_url));
            }
            if let Some(service_id) =
                first_non_empty_channel_config_string(config_obj, &["serviceId", "service_id"])
            {
                info.insert("service_id".to_owned(), json!(service_id));
            }
            #[cfg(feature = "arkret")]
            if let Some(config) = saved_state.config.as_ref() {
                if mode == "applet" {
                    if let Some(parsed) =
                        savfox_channels::arkret::applet::ArkretAppletConfig::from_channel_config(
                            config,
                        )
                    {
                        info.insert("applet_id".to_owned(), json!(&parsed.applet_id));
                        info.insert("bot_actor_id".to_owned(), json!(&parsed.bot_actor_id));
                        info.insert("base_url".to_owned(), json!(&parsed.base_url));
                        info.insert("service_id".to_owned(), json!(&parsed.service_id));
                        info.insert("protocol_count".to_owned(), json!(parsed.protocols.len()));
                        let namespace_count =
                            parsed.namespaces.realms.len() + parsed.namespaces.handles.len();
                        info.insert("namespace_count".to_owned(), json!(namespace_count));
                    } else {
                        if let Some(applet_id) = first_non_empty_channel_config_string(
                            config_obj,
                            &["appletId", "applet_id"],
                        ) {
                            info.insert("applet_id".to_owned(), json!(applet_id));
                        }
                        if let Some(protocol_count) =
                            channel_config_collection_len(config_obj, &["protocols"])
                        {
                            info.insert("protocol_count".to_owned(), json!(protocol_count));
                        }
                        if let Some(namespace_count) = arkret_namespace_count(config_obj) {
                            info.insert("namespace_count".to_owned(), json!(namespace_count));
                        }
                    }
                } else if let Some(parsed) =
                    savfox_channels::arkret::ArkretChannelConfig::from_channel_config(config)
                {
                    info.insert("base_url".to_owned(), json!(&parsed.base_url));
                    if let Some(service_id) = parsed.service_id.as_deref() {
                        info.insert("service_id".to_owned(), json!(service_id));
                    }
                    if let Some(account) = parsed.accounts.first() {
                        info.insert("account_id".to_owned(), json!(&account.id));
                        info.insert("principal_id".to_owned(), json!(&account.principal_id));
                        if let Some(verification_method) = account.verification_method.as_deref() {
                            info.insert(
                                "verification_method".to_owned(),
                                json!(verification_method),
                            );
                        }
                        if let Some(authorized_event_ref) = account.authorized_event_ref.as_deref()
                        {
                            info.insert(
                                "authorized_event_ref".to_owned(),
                                json!(authorized_event_ref),
                            );
                        }
                        let runtime_pairing_state = if account
                            .authorized_event_ref
                            .as_deref()
                            .is_some_and(|value| !value.trim().is_empty())
                            && account
                                .verification_method
                                .as_deref()
                                .is_some_and(|value| !value.trim().is_empty())
                        {
                            "paired"
                        } else if account.key_ref.is_some() {
                            "pending_authorization"
                        } else {
                            "pending_runtime_key"
                        };
                        info.insert(
                            "runtime_pairing_state".to_owned(),
                            json!(runtime_pairing_state),
                        );
                        let runtime_scope_count = if account.requested_scope.is_empty() {
                            channel_config_collection_len(
                                config_obj,
                                &["requestedScope", "requested_scope"],
                            )
                            .unwrap_or(0) as usize
                        } else {
                            account.requested_scope.len()
                        };
                        info.insert("runtime_scope_count".to_owned(), json!(runtime_scope_count));
                    }
                    insert_arkret_listener_summary(
                        info,
                        crate::channels::arkret::arkret_account_runtime_diagnostics(&config.id),
                    );
                }
            }
        }
        "mattermost" => {
            if let Some(server_url) =
                first_non_empty_channel_config_string(config_obj, &["server_url", "serverUrl"])
            {
                info.insert("server_url".to_owned(), json!(server_url));
            }
            if let Some(team_name) =
                first_non_empty_channel_config_string(config_obj, &["team_name", "teamName"])
            {
                info.insert("team_name".to_owned(), json!(team_name));
            }
        }
        "feishu" => {
            if let Some(app_id) =
                first_non_empty_channel_config_string(config_obj, &["appId", "app_id"])
            {
                info.insert("app_id".to_owned(), json!(app_id));
            }
        }
        "webhook" => {
            let configured = first_non_empty_channel_config_string(
                config_obj,
                &["callback_url", "webhook_url", "url"],
            )
            .is_some();
            info.insert("callback_configured".to_owned(), json!(configured));
        }
        "dingtalk" => {
            let configured =
                first_non_empty_channel_config_string(config_obj, &["webhook_url", "url"])
                    .is_some();
            info.insert("callback_configured".to_owned(), json!(configured));
        }
        "zalo" => {
            if let Some(app_id) =
                first_non_empty_channel_config_string(config_obj, &["app_id", "appId"])
            {
                info.insert("app_id".to_owned(), json!(app_id));
            }
        }
        "nextcloud" => {
            if let Some(server_url) =
                first_non_empty_channel_config_string(config_obj, &["server_url", "serverUrl"])
            {
                info.insert("server_url".to_owned(), json!(server_url));
            }
            if let Some(room_count) =
                channel_config_collection_len(config_obj, &["rooms", "room_tokens"])
            {
                info.insert("room_count".to_owned(), json!(room_count));
            }
        }
        "twitch" => {
            if let Some(bot_username) =
                first_non_empty_channel_config_string(config_obj, &["bot_username", "botUsername"])
            {
                info.insert("bot_username".to_owned(), json!(bot_username));
            }
            if let Some(channel_count) = channel_config_collection_len(config_obj, &["channels"]) {
                info.insert("channel_count".to_owned(), json!(channel_count));
            }
        }
        "tlon" => {
            if let Some(ship_url) =
                first_non_empty_channel_config_string(config_obj, &["ship_url", "shipUrl"])
            {
                info.insert("ship_url".to_owned(), json!(ship_url));
            }
            if let Some(ship_name) =
                first_non_empty_channel_config_string(config_obj, &["ship_name", "shipName"])
            {
                info.insert("ship_name".to_owned(), json!(ship_name));
            }
            if let Some(channel_count) = channel_config_collection_len(config_obj, &["channels"]) {
                info.insert("channel_count".to_owned(), json!(channel_count));
            }
        }
        _ => {}
    }
}

fn instance_status(
    platform: &str,
    configured: bool,
    running: bool,
    connected: bool,
    last_error: Option<&str>,
) -> serde_json::Map<String, Value> {
    let snapshot = savfox_gateway_shared::ChannelStatusSnapshot {
        configured,
        running,
        connected,
        last_error: last_error.map(str::to_owned),
        ..Default::default()
    };
    let Value::Object(mut fields) = json!(snapshot) else {
        unreachable!()
    };
    fields.retain(|_, value| !value.is_null());
    fields.insert("platform".into(), json!(platform));
    fields
}

pub(crate) async fn handle_channels_status(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let runtime = channel.runtime_channel_secrets().await;
    let saved_configs = load_saved_channel_configs(channel).await;
    let probe_requested = parameters
        .get("probe")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let health_metrics = crate::channels::runtime::channel_health_snapshot().await;
    let send_metrics = crate::channels::runtime::send_metrics_snapshot().await;
    let nostr_profile = load_nostr_profile(channel).await;
    let nostr_configured = nostr_profile
        .get("private_key")
        .and_then(|v| v.as_str())
        .is_some_and(|v| !v.trim().is_empty());
    let nostr_public_key = nostr_profile
        .get("public_key")
        .cloned()
        .unwrap_or(Value::Null);
    let nostr_relay_count = nostr_profile
        .get("relays")
        .and_then(|v| v.as_array())
        .map(|arr| arr.len() as u32)
        .unwrap_or(0);
    let discord_runtime_states = savfox_channels::discord::discord_stream_state_snapshot();
    let discord_runtime = saved_configs
        .iter()
        .filter(|config| channel_platform_matches_kind(&config.kind, "discord"))
        .find_map(|config| discord_runtime_states.get(&config.id).cloned())
        .or_else(|| discord_runtime_states.values().next().cloned());
    let matrix_runtime_states = crate::channels::matrix::matrix_runtime_state_snapshot();
    let matrix_runtime = saved_configs
        .iter()
        .filter(|config| channel_platform_matches_kind(&config.kind, "matrix"))
        .find_map(|config| matrix_runtime_states.get(&config.id).cloned())
        .or_else(|| matrix_runtime_states.values().next().cloned());
    let matrix_pending_invites =
        crate::channels::matrix::MatrixInviteStore::for_savfox_home(&channel.config().savfox_home)
            .list(false)
            .await
            .ok()
            .map(|invites| invites.len() as u32);
    let mut channels = Value::Object(
        catalog()
            .map(|spec| {
                let configured = channel_is_configured(
                    spec.platform,
                    &runtime,
                    &saved_configs,
                    nostr_configured,
                );
                (spec.platform.to_owned(), platform_status(spec, configured))
            })
            .collect(),
    );
    channels["matrix"]["pending_invites"] = json!(matrix_pending_invites);
    channels["nostr"]["public_key"] = nostr_public_key;
    channels["nostr"]["relay_count"] = json!(nostr_relay_count);
    channels["whatsapp"]["linked"] = json!(false);
    channels["whatsapp"]["qr_data_url"] = Value::Null;

    // Overlay persisted channel configs so UI can restore configured channels on page load.
    if let Some(channels_map) = channels.as_object_mut() {
        let mut processed_platforms = HashSet::new();
        for saved in &saved_configs {
            let key = canonical_channel_platform(&saved.kind);
            if !processed_platforms.insert(key.clone()) {
                continue;
            }

            let saved_state = saved_channel_state(&saved_configs, &key);
            let entry = channels_map.entry(key.clone()).or_insert_with(|| {
                json!({
                    "configured": false,
                    "running": false,
                    "connected": false,
                })
            });
            if let Some(obj) = entry.as_object_mut() {
                let configured = obj
                    .get("configured")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || saved_state.ready;
                obj.insert("configured".to_owned(), json!(configured));
                insert_saved_channel_metadata(obj, &key, &saved_state);
            }
        }

        if let Some(discord_runtime) = discord_runtime.as_ref()
            && let Some(discord_entry) = channels_map
                .get_mut("discord")
                .and_then(Value::as_object_mut)
        {
            discord_entry.insert("running".to_owned(), json!(discord_runtime.connected));
            discord_entry.insert("connected".to_owned(), json!(discord_runtime.connected));
            if let Some(bot_user_id) = discord_runtime.bot_user_id.as_deref() {
                discord_entry.insert("bot_user_id".to_owned(), json!(bot_user_id));
            }
            if let Some(bot_username) = discord_runtime.bot_username.as_deref() {
                discord_entry.insert("bot_username".to_owned(), json!(bot_username));
            }
            if let Some(guild_count) = discord_runtime.guild_count {
                discord_entry.insert("guild_count".to_owned(), json!(guild_count));
            }
            discord_entry.insert("last_error".to_owned(), json!(discord_runtime.last_error));
        }

        if let Some(matrix_runtime) = matrix_runtime.as_ref()
            && let Some(matrix_entry) = channels_map
                .get_mut("matrix")
                .and_then(Value::as_object_mut)
        {
            matrix_entry.insert("running".to_owned(), json!(true));
            matrix_entry.insert("connected".to_owned(), json!(matrix_runtime.connected));
            if let Some(mode) = matrix_runtime.mode.as_deref() {
                matrix_entry.insert("mode".to_owned(), json!(mode));
            }
            if let Some(homeserver) = matrix_runtime.homeserver.as_deref() {
                matrix_entry.insert("homeserver".to_owned(), json!(homeserver));
            }
            if let Some(user_id) = matrix_runtime.user_id.as_deref() {
                matrix_entry.insert("user_id".to_owned(), json!(user_id));
            }
            if let Some(room_count) = matrix_runtime.room_count {
                matrix_entry.insert("room_count".to_owned(), json!(room_count));
            }
            if let Some(pending_invites) = matrix_runtime.pending_invites.or(matrix_pending_invites)
            {
                matrix_entry.insert("pending_invites".to_owned(), json!(pending_invites));
            }
            if let Some(auto_join) = matrix_runtime.auto_join.as_deref() {
                matrix_entry.insert("auto_join".to_owned(), json!(auto_join));
            }
            if let Some(appservice_url) = matrix_runtime.appservice_url.as_deref() {
                matrix_entry.insert("appservice_url".to_owned(), json!(appservice_url));
            }
            if let Some(sender_localpart) = matrix_runtime.sender_localpart.as_deref() {
                matrix_entry.insert("sender_localpart".to_owned(), json!(sender_localpart));
            }
            if let Some(user_prefix) = matrix_runtime.user_prefix.as_deref() {
                matrix_entry.insert("user_prefix".to_owned(), json!(user_prefix));
            }
            if let Some(server_name) = matrix_runtime.server_name.as_deref() {
                matrix_entry.insert("server_name".to_owned(), json!(server_name));
            }
            if let Some(config_id) = matrix_runtime.config_id.as_deref() {
                matrix_entry.insert("config_id".to_owned(), json!(config_id));
            }
            // The generated registration contains as_token/hs_token. It is
            // deliberately not included in status polling responses; those
            // responses are retained in browser state and require only the
            // ordinary Channel Write scope.
            matrix_entry.insert("last_error".to_owned(), json!(matrix_runtime.last_error));
        }
    }

    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    if let Some(map) = channels.as_object_mut() {
        for (platform, info) in map.iter_mut() {
            let metrics = health_metrics.get(platform).cloned().unwrap_or_default();
            let send = send_metrics.get(platform).cloned().unwrap_or_default();
            let error_rate = if send.attempts == 0 {
                0.0
            } else {
                send.failed as f64 / send.attempts as f64
            };
            let connection_uptime_ms = metrics
                .connected_since_ms
                .map(|since| now_ms.saturating_sub(since));
            let last_activity_ms = [metrics.last_event_time_ms, metrics.last_message_time_ms]
                .into_iter()
                .flatten()
                .max();

            let configured = info
                .get("configured")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let connected = info
                .get("connected")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let can_probe =
                info.pointer("/capabilities/probe").and_then(Value::as_bool) == Some(true);
            let probe_status = if !can_probe {
                "unsupported".to_owned()
            } else if probe_requested {
                if !configured {
                    "not_configured".to_owned()
                } else if connected {
                    "ok".to_owned()
                } else {
                    "degraded".to_owned()
                }
            } else {
                metrics
                    .probe_status
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned())
            };
            if probe_requested && can_probe {
                crate::channels::runtime::record_channel_probe(platform, &probe_status).await;
            }

            if let Some(obj) = info.as_object_mut() {
                obj.insert(
                    "last_message_time".to_owned(),
                    json!(metrics.last_message_time_ms),
                );
                obj.insert(
                    "last_event_time".to_owned(),
                    json!(metrics.last_event_time_ms),
                );
                obj.insert(
                    "reconnect_attempt_count".to_owned(),
                    json!(metrics.reconnect_attempt_count),
                );
                obj.insert("probe_status".to_owned(), json!(probe_status));
                obj.insert(
                    "connection_uptime_ms".to_owned(),
                    json!(connection_uptime_ms),
                );
                obj.insert("error_rate".to_owned(), json!(error_rate));
                obj.insert("messages_total".to_owned(), json!(send.attempts));
                obj.insert("messages_failed".to_owned(), json!(send.failed));
                obj.insert(
                    "last_activity".to_owned(),
                    json!(last_activity_ms.map(|ts| ts as i64)),
                );
                obj.insert(
                    "last_probe_at".to_owned(),
                    json!(metrics.last_probe_time_ms.map(|ts| ts as i64)),
                );
                obj.insert(
                    "probe".to_owned(),
                    json!({
                        "ok": probe_status == "ok",
                        "status": probe_status,
                    }),
                );
            }
        }
    }

    let registry_started_channel_ids = {
        let registry = channel.channel_registry();
        registry
            .read()
            .await
            .keys()
            .cloned()
            .collect::<HashSet<_>>()
    };
    channels["matrix"]["started_count"] = json!(started_saved_channel_count(
        "matrix",
        &saved_configs,
        &registry_started_channel_ids
    ));
    let recovery_reports = channel.channel_recovery_registry().read().await.clone();
    let dingtalk_runtime_states = savfox_channels::dingtalk::dingtalk_stream_state_snapshot();
    let mut instances = serde_json::Map::new();
    for saved in &saved_configs {
        let platform = canonical_channel_platform(&saved.kind);
        let ready = saved_channel_config_ready(saved);
        let (running, connected) = match platform.as_str() {
            "discord" => {
                let running = savfox_channels::discord::is_discord_stream_running(&saved.id).await;
                let connected = discord_runtime_states
                    .get(&saved.id)
                    .map(|state| state.connected)
                    .unwrap_or(false);
                (running, connected)
            }
            "telegram" => {
                let running =
                    savfox_channels::telegram::is_telegram_polling_running(&saved.id).await;
                (running, running)
            }
            "matrix" => {
                let runtime = matrix_runtime_states.get(&saved.id);
                let running = runtime.is_some()
                    || (saved.enabled && ready && registry_started_channel_ids.contains(&saved.id));
                let connected = runtime.is_some_and(|state| state.connected);
                (running, connected)
            }
            "arkret" => {
                let running = arkret_saved_config_running(saved);
                (running, arkret_saved_config_connected(saved))
            }
            "feishu" => {
                let running = savfox_channels::feishu::is_feishu_stream_running(&saved.id).await;
                (running, running)
            }
            "dingtalk" => (
                savfox_channels::dingtalk::is_dingtalk_stream_running(&saved.id).await,
                false,
            ),
            _ => (false, false),
        };
        // A platform is active when at least one of its instances is active.
        if running {
            channels[&platform]["running"] = json!(true);
        }
        if connected {
            channels[&platform]["connected"] = json!(true);
        }
        let last_error = match platform.as_str() {
            "discord" => discord_runtime_states
                .get(&saved.id)
                .and_then(|state| state.last_error.as_deref()),
            "matrix" => matrix_runtime_states
                .get(&saved.id)
                .and_then(|state| state.last_error.as_deref()),
            _ => None,
        };
        let mut info = instance_status(&platform, ready, running, connected, last_error);
        if let Some(report) = recovery_reports.get(&saved.id)
            && let Ok(Value::Object(report_value)) = serde_json::to_value(report)
        {
            for (key, value) in report_value {
                let response_key = match key.as_str() {
                    "phase" => "recovery_phase",
                    "capability" => "runtime_capability",
                    "attempts" => "startup_attempts",
                    "updated_at" => "startup_updated_at",
                    other => other,
                };
                info.entry(response_key.to_owned()).or_insert(value);
            }
        }
        info.entry("runtime_capability")
            .or_insert_with(|| json!(crate::channels::recovery::runtime_capability(saved)));
        if let Some(state) = dingtalk_runtime_states.get(&saved.id) {
            info.insert("runtime_phase".to_owned(), json!(state.phase));
            info.insert("runtime_attempts".to_owned(), json!(state.attempt_count));
            info.insert(
                "runtime_updated_at_ms".to_owned(),
                json!(state.updated_at_ms),
            );
            if let Some(error) = state.last_error.as_deref() {
                info.insert("last_error".to_owned(), json!(error));
                info.insert("recovery_phase".to_owned(), json!("failed"));
                info.insert("health_state".to_owned(), json!("degraded"));
            }
        }
        if let Some(platform_info) = channels.get(&platform).and_then(Value::as_object) {
            for key in [
                "last_message_time",
                "last_event_time",
                "reconnect_attempt_count",
                "probe_status",
                "connection_uptime_ms",
                "error_rate",
                "messages_total",
                "messages_failed",
                "last_activity",
                "last_probe_at",
                "probe",
            ] {
                if let Some(value) = platform_info.get(key) {
                    info.insert(key.to_owned(), value.clone());
                }
            }
        }
        let saved_state = SavedChannelState {
            exists: true,
            enabled: saved.enabled,
            ready,
            channel_name: Some(saved.name.clone()),
            channel_slug: Some(saved.slug.clone()),
            config: Some(saved.clone()),
        };
        insert_saved_channel_metadata(&mut info, &platform, &saved_state);
        if connected {
            info.insert("health_state".to_owned(), json!("connected"));
        } else if running
            && recovery_reports.get(&saved.id).is_some_and(|report| {
                report.capability == crate::channels::recovery::ChannelRuntimeCapability::Persistent
            })
        {
            info.insert("health_state".to_owned(), json!("listening"));
        }
        if platform == "arkret" {
            match info.get("runtime_phase").and_then(Value::as_str) {
                Some("migration_required") => {
                    info.insert("recovery_phase".to_owned(), json!("migration_required"));
                    info.insert("health_state".to_owned(), json!("migration_required"));
                }
                Some("retry_wait") => {
                    info.insert("recovery_phase".to_owned(), json!("retrying"));
                    info.insert("health_state".to_owned(), json!("degraded"));
                }
                Some("subscribing" | "dispatching") => {
                    info.insert("recovery_phase".to_owned(), json!("ready"));
                    info.insert("health_state".to_owned(), json!("connected"));
                }
                _ => {}
            }
            #[cfg(feature = "arkret")]
            {
                let mut enabled = saved.clone();
                enabled.enabled = true;
                if let Ok(parsed) =
                    savfox_channels::arkret::ArkretChannelConfig::from_strict_agent_config(&enabled)
                {
                    let account = &parsed.accounts[0];
                    info.insert(
                        "local_requested_scope".to_owned(),
                        json!(&account.requested_scope),
                    );
                    let missing = savfox_channels::arkret::missing_required_scope_actions(
                        &account.requested_scope,
                        account.listen,
                        account.send,
                    );
                    info.insert("missing_required_actions".to_owned(), json!(missing));
                    let runtime_public_key_digest = account
                        .key_ref
                        .as_ref()
                        .zip(account.verification_method.as_deref())
                        .and_then(|(key_ref, verification_method)| {
                            savfox_channels::arkret::ed25519_runtime_public_key_digest(
                                key_ref,
                                verification_method,
                            )
                            .ok()
                        });
                    let Some(runtime_public_key_digest) = runtime_public_key_digest else {
                        info.insert("authority_status".to_owned(), json!("error"));
                        info.insert(
                            "authority_error".to_owned(),
                            json!("failed to resolve the configured Arkret runtime key"),
                        );
                        instances.insert(saved.id.clone(), Value::Object(info));
                        continue;
                    };
                    match savfox_channels::arkret::load_verified_runtime_scope(
                        &channel.config().savfox_home,
                        &saved.id,
                        account,
                        &runtime_public_key_digest,
                    )
                    .await
                    {
                        Ok(Some(verified)) => {
                            info.insert("authority_status".to_owned(), json!("last_session"));
                            info.insert(
                                "verified_authorization_scope".to_owned(),
                                json!(verified.actions),
                            );
                            info.insert(
                                "runtime_public_key_digest".to_owned(),
                                json!(runtime_public_key_digest),
                            );
                        }
                        Ok(None) => {
                            info.insert("authority_status".to_owned(), json!("pending_session"));
                        }
                        Err(error) => {
                            info.insert("authority_status".to_owned(), json!("error"));
                            info.insert("authority_error".to_owned(), json!(error.to_string()));
                        }
                    }
                }
            }
        }
        instances.insert(saved.id.clone(), Value::Object(info));
    }

    if let Some(arkret) = channels.get_mut("arkret").and_then(Value::as_object_mut) {
        let arkret_instances = instances
            .values()
            .filter(|instance| instance.get("platform").and_then(Value::as_str) == Some("arkret"))
            .collect::<Vec<_>>();
        let ready_count = arkret_instances
            .iter()
            .filter(|instance| {
                instance
                    .get("runtime_phase")
                    .and_then(Value::as_str)
                    .is_some_and(|phase| matches!(phase, "subscribing" | "dispatching"))
            })
            .count();
        let retrying_count = arkret_instances
            .iter()
            .filter(|instance| {
                instance.get("runtime_phase").and_then(Value::as_str) == Some("retry_wait")
            })
            .count();
        let migration_required_count = arkret_instances
            .iter()
            .filter(|instance| {
                instance.get("runtime_phase").and_then(Value::as_str) == Some("migration_required")
            })
            .count();
        let failed_count = arkret_instances.len().saturating_sub(
            ready_count
                .saturating_add(retrying_count)
                .saturating_add(migration_required_count),
        );
        arkret.insert("instance_count".to_owned(), json!(arkret_instances.len()));
        arkret.insert("ready_count".to_owned(), json!(ready_count));
        arkret.insert("retrying_count".to_owned(), json!(retrying_count));
        arkret.insert(
            "migration_required_count".to_owned(),
            json!(migration_required_count),
        );
        arkret.insert("failed_count".to_owned(), json!(failed_count));
        arkret.insert(
            "running".to_owned(),
            json!(ready_count + retrying_count > 0),
        );
        arkret.insert("connected".to_owned(), json!(ready_count > 0));
        arkret.insert(
            "health_state".to_owned(),
            json!(if ready_count > 0 {
                "connected"
            } else if migration_required_count > 0 {
                "migration_required"
            } else if retrying_count > 0 {
                "degraded"
            } else {
                "stopped"
            }),
        );
        arkret.remove("last_error");
    }

    let requested_channel = parameters
        .get("channel")
        .or_else(|| parameters.get("platform"))
        .and_then(|v| v.as_str())
        .map(canonical_channel_platform);
    if let Some(channel) = requested_channel.as_deref() {
        if let Some(requested_id) = requested_channel_instance_id(parameters) {
            let instance = instances.get(requested_id).ok_or_else(|| {
                (
                    INVALID_REQUEST,
                    format!("unknown {channel} channel instance: {requested_id}"),
                )
            })?;
            if instance.get("platform").and_then(Value::as_str) != Some(channel) {
                return Err((
                    INVALID_REQUEST,
                    format!("channel instance '{requested_id}' is not a {channel} instance"),
                ));
            }
            return Ok(instance.clone());
        }
        if let Some(entry) = channels.get(channel) {
            let mut payload = entry.clone();
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("platform".to_owned(), Value::String(channel.to_owned()));
            }
            return Ok(payload);
        }
        return Err((INVALID_REQUEST, format!("unknown channel: {channel}")));
    }

    Ok(json!({
        "channels": channels,
        "instances": instances,
    }))
}

async fn runtime_target(
    parameters: &Value,
    home: &std::path::Path,
) -> Result<savfox_core::config::channel_store::ChannelConfig, (i64, String)> {
    use savfox_core::config::channel_store;
    let id = channel_store::ChannelInstanceId::parse(super::super::utils::require_str(
        parameters, "id",
    )?)
    .map_err(|error| (INVALID_REQUEST, error.to_string()))?;
    let saved = channel_store::load_instance(home, &id)
        .await
        .map_err(|error| (INTERNAL_ERROR, error.to_string()))?
        .ok_or_else(|| (INVALID_REQUEST, "unknown channel instance".to_owned()))?;
    if let Some(platform) = parameters
        .get("platform")
        .or_else(|| parameters.get("channel"))
        .and_then(Value::as_str)
        && !channel_platform_matches_kind(&saved.kind, platform)
    {
        return Err((
            INVALID_REQUEST,
            "platform does not match channel id".to_owned(),
        ));
    }
    if crate::channels::recovery::runtime_capability(&saved)
        != crate::channels::recovery::ChannelRuntimeCapability::Persistent
    {
        return Err((
            INVALID_REQUEST,
            "this channel has no persistent listener".to_owned(),
        ));
    }
    Ok(saved)
}

pub(crate) async fn handle_channels_login(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> RpcResult {
    let saved = runtime_target(parameters, &channel.config().savfox_home).await?;
    let status = if !saved.enabled || !saved_channel_config_ready(&saved) {
        "needs_config"
    } else if crate::channels::channel_runtime_alive(&saved, channel).await {
        "already_running"
    } else {
        crate::channels::start_saved_channel(
            &saved,
            &channel.channel_registry(),
            channel,
            session_store,
        )
        .await
        .map_err(|error| {
            (
                INTERNAL_ERROR,
                format!("failed to start '{}': {error}", saved.id),
            )
        })?;
        crate::channels::note_channel_started(&saved, channel, session_store).await;
        "started"
    };
    Ok(json!({"platform":saved.kind,"id":saved.id,"status":status}))
}

pub(crate) async fn handle_channels_logout(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let saved = runtime_target(parameters, &channel.config().savfox_home).await?;
    let stopped = crate::channels::stop_channel_instance(&saved, channel)
        .await
        .map_err(|error| {
            (
                INTERNAL_ERROR,
                format!("failed to stop '{}': {error}", saved.id),
            )
        })?;
    crate::channels::recovery::mark_channel_stopped(
        &channel.channel_recovery_registry(),
        &saved,
        false,
    )
    .await;
    Ok(
        json!({"platform":saved.kind,"id":saved.id,"stopped":u32::from(stopped),
        "status":if stopped {"stopped"} else {"already_stopped"}}),
    )
}

pub(crate) async fn handle_channels_test(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let platform = parameters
        .get("platform")
        .or_else(|| parameters.get("channel"))
        .and_then(|v| v.as_str())
        .map(canonical_channel_platform)
        .unwrap_or_default();
    if platform.is_empty() {
        return Err((INVALID_REQUEST, "missing 'platform' parameter".to_owned()));
    }

    let runtime = channel.runtime_channel_secrets().await;
    let saved_configs = load_saved_channel_configs(channel).await;
    let nostr_profile = load_nostr_profile(channel).await;
    let nostr_configured = nostr_profile
        .get("private_key")
        .and_then(|v| v.as_str())
        .is_some_and(|v| !v.trim().is_empty());
    let requested_id = parameters
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let configured = if let Some(requested_id) = requested_id {
        saved_configs
            .iter()
            .find(|config| {
                config.id == requested_id && channel_platform_matches_kind(&config.kind, &platform)
            })
            .is_some_and(saved_channel_config_ready)
    } else {
        channel_is_configured(&platform, &runtime, &saved_configs, nostr_configured)
    };

    if platform == "matrix" {
        return handle_matrix_channel_test(parameters, channel, &saved_configs).await;
    }
    if platform == "arkret" {
        return handle_arkret_channel_test(parameters, &saved_configs).await;
    }

    Ok(json!({
        "platform": platform,
        "ok": configured,
        "message": if configured {
            format!("{platform} configuration is present. No connection probe is available.")
        } else {
            format!("{platform} is not configured. Please add configuration in the channel settings.")
        }
    }))
}

#[cfg(not(feature = "arkret"))]
pub(crate) async fn handle_channels_arkret_inspect(
    _params: &Value,
    _channel: &Arc<GatewayChannel>,
) -> RpcResult {
    Err((
        INVALID_REQUEST,
        "Arkret support is not enabled in this build".to_owned(),
    ))
}

#[cfg(feature = "arkret")]
pub(crate) async fn handle_channels_arkret_inspect(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let config_id = requested_channel_instance_id(parameters).ok_or_else(|| {
        (
            INVALID_REQUEST,
            "channels.arkret.inspect requires an exact channel instance id".to_owned(),
        )
    })?;
    let raw = savfox_core::config::channel_store::get_channel_config(
        &channel.config().savfox_home,
        config_id,
    )
    .await
    .map_err(|error| (INTERNAL_ERROR, error.to_string()))?
    .ok_or_else(|| {
        (
            INVALID_REQUEST,
            format!("Arkret channel instance '{config_id}' was not found"),
        )
    })?;
    if !raw.kind.eq_ignore_ascii_case("arkret") {
        return Err((
            INVALID_REQUEST,
            format!("channel instance '{config_id}' is not an Arkret config"),
        ));
    }
    let parsed = savfox_channels::arkret::ArkretChannelConfig::from_strict_agent_config(&raw)
        .map_err(|error| (INVALID_REQUEST, error.to_string()))?;
    let account = &parsed.accounts[0];
    let verification_method = account.verification_method.as_deref().ok_or_else(|| {
        (
            INVALID_REQUEST,
            "Arkret agent config is missing verificationMethod".to_owned(),
        )
    })?;
    let key_ref = account.key_ref.as_ref().ok_or_else(|| {
        (
            INVALID_REQUEST,
            "Arkret agent config is missing keyRef".to_owned(),
        )
    })?;
    let key_digest =
        savfox_channels::arkret::ed25519_runtime_public_key_digest(key_ref, verification_method)
            .map_err(|error| (INTERNAL_ERROR, error.to_string()))?;
    let diagnostics = crate::channels::arkret::arkret_account_runtime_diagnostics(config_id)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.get("account_id").and_then(Value::as_str) == Some(account.id.as_str())
        })
        .collect::<Vec<_>>();
    let runtime_phase = diagnostics
        .iter()
        .find_map(|diagnostic| diagnostic.get("phase").and_then(Value::as_str))
        .unwrap_or("stopped");
    let reason_code = diagnostics
        .iter()
        .find_map(|diagnostic| diagnostic.get("last_reason_code").and_then(Value::as_str));
    let verified = savfox_channels::arkret::load_verified_runtime_scope(
        &channel.config().savfox_home,
        config_id,
        account,
        &key_digest,
    )
    .await
    .map_err(|error| (INTERNAL_ERROR, error.to_string()))?;
    let (authority_status, verified_scope, excess_scope) = if let Some(verified) = verified {
        let excess = account
            .requested_scope
            .iter()
            .filter(|action| !verified.actions.contains(action))
            .cloned()
            .collect::<Vec<_>>();
        ("last_session", json!(verified.actions), json!(excess))
    } else {
        ("pending_session", Value::Null, Value::Null)
    };
    Ok(json!({
        "platform": "arkret",
        "instance_id": config_id,
        "agent_id": account.principal_id,
        "account_id": account.id,
        "runtime_public_key_digest": key_digest,
        "authorization_ref": account.authorized_event_ref,
        "local_requested_scope": account.requested_scope,
        "verified_authorization_scope": verified_scope,
        "excess_scope": excess_scope,
        "authority_status": authority_status,
        "runtime_phase": runtime_phase,
        "last_reason_code": reason_code,
        "listener_diagnostics": diagnostics,
    }))
}

fn arkret_test_channel_config(
    parameters: &Value,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
) -> Option<savfox_core::config::channel_store::ChannelConfig> {
    if let Some(config) = parameters.get("config").filter(|value| value.is_object()) {
        let id = parameters
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("arkret-test");
        let name = parameters
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(id);
        return Some(savfox_core::config::channel_store::ChannelConfig {
            id: id.to_owned(),
            kind: "arkret".to_owned(),
            slug: id.to_owned(),
            name: name.to_owned(),
            enabled: true,
            config: object_without_null_fields(config),
            router: None,
            dm_policy: None,
            group_policy: None,
            created_at: None,
            updated_at: None,
        });
    }

    if let Some(requested_id) = parameters
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return saved_configs
            .iter()
            .find(|config| {
                config.id == requested_id && channel_platform_matches_kind(&config.kind, "arkret")
            })
            .cloned();
    }

    saved_configs
        .iter()
        .find(|config| {
            channel_platform_matches_kind(&config.kind, "arkret")
                && config.enabled
                && saved_channel_config_ready(config)
        })
        .or_else(|| {
            saved_configs.iter().find(|config| {
                channel_platform_matches_kind(&config.kind, "arkret") && config.enabled
            })
        })
        .cloned()
}

fn object_without_null_fields(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    Value::Object(
        obj.iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| {
                let value = if value.is_object() {
                    object_without_null_fields(value)
                } else {
                    value.clone()
                };
                (key.clone(), value)
            })
            .collect(),
    )
}

#[cfg(not(feature = "arkret"))]
async fn handle_arkret_channel_test(
    _params: &Value,
    _saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
) -> RpcResult {
    Err((
        INVALID_REQUEST,
        "Arkret support is not enabled in this build".to_owned(),
    ))
}

#[cfg(feature = "arkret")]
async fn handle_arkret_channel_test(
    parameters: &Value,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
) -> RpcResult {
    let Some(raw_config) = arkret_test_channel_config(parameters, saved_configs) else {
        return Ok(json!({
            "platform": "arkret",
            "ok": false,
            "message": "arkret is not configured. Please add configuration in the channel settings.",
        }));
    };
    let mode = raw_config
        .config
        .as_object()
        .map(arkret_mode_from_config_obj)
        .unwrap_or_else(|| "agent".to_owned());

    if mode == "applet" {
        let parsed =
            savfox_channels::arkret::applet::ArkretAppletConfig::from_channel_config(&raw_config)
                .ok_or_else(|| {
                (
                    INVALID_REQUEST,
                    "Arkret applet channel config must be an object with mode='applet'".to_owned(),
                )
            })?;
        parsed
            .validate()
            .map_err(|err| (INVALID_REQUEST, err.to_string()))?;
        let namespace_count = parsed.namespaces.realms.len() + parsed.namespaces.handles.len();
        return Ok(json!({
            "platform": "arkret",
            "ok": true,
            "mode": "applet",
            "applet_id": parsed.applet_id.as_str(),
            "service_id": parsed.service_id.as_str(),
            "protocol_count": parsed.protocols.len(),
            "namespace_count": namespace_count,
            "message": "Arkret applet configuration is valid",
        }));
    }

    let parsed =
        savfox_channels::arkret::ArkretChannelConfig::from_strict_agent_config(&raw_config)
            .map_err(|error| (INVALID_REQUEST, error.to_string()))?;
    parsed
        .validate()
        .map_err(|err| (INVALID_REQUEST, err.to_string()))?;
    Ok(json!({
        "platform": "arkret",
        "ok": true,
        "mode": "agent",
        "base_url": parsed.base_url.as_str(),
        "service_id": parsed.service_id.as_deref(),
        "account_count": parsed.accounts.len(),
        "listener_count": parsed.accounts.iter().filter(|account| account.listen).count(),
        "message": "Arkret agent configuration is valid",
    }))
}

#[cfg(not(feature = "arkret"))]
pub(crate) async fn handle_channels_arkret_runtime_key_claim(
    _params: &Value,
    _channel: &Arc<GatewayChannel>,
) -> RpcResult {
    Err((
        INVALID_REQUEST,
        "Arkret support is not enabled in this build".to_owned(),
    ))
}

#[cfg(feature = "arkret")]
pub(crate) async fn handle_channels_arkret_runtime_key_claim(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let saved_configs = load_saved_channel_configs(channel).await;
    let Some(raw_config) = arkret_test_channel_config(parameters, &saved_configs) else {
        return Err((
            INVALID_REQUEST,
            "Arkret agent channel config is required".to_owned(),
        ));
    };
    let parsed =
        savfox_channels::arkret::ArkretChannelConfig::from_strict_agent_pairing_config(&raw_config)
            .map_err(|error| (INVALID_REQUEST, format!("{error:#}")))?;
    let account_id = parameters
        .get("account_id")
        .or_else(|| parameters.get("accountId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let account = if let Some(account_id) = account_id {
        parsed
            .accounts
            .iter()
            .find(|account| account.id == account_id)
    } else {
        parsed.accounts.first()
    }
    .ok_or_else(|| {
        (
            INVALID_REQUEST,
            "Arkret agent channel config has no runtime account for claim generation".to_owned(),
        )
    })?;
    let now = chrono::Utc::now();
    let claim = savfox_channels::arkret::build_arkret_recoverable_runtime_key_claim(
        account,
        now,
        &channel.config().savfox_home,
    )
    .map_err(|err| (INVALID_REQUEST, format!("{err:#}")))?;
    let (_, public_key_digest) =
        arkret::signatures::agent::verify_agent_runtime_key_claim(&claim, now).map_err(|err| {
            (
                INVALID_REQUEST,
                format!("verify signed runtime key claim: {err}"),
            )
        })?;
    Ok(json!({
        "platform": "arkret",
        "ok": true,
        "mode": "agent",
        "account_id": account.id.as_str(),
        "public_key_digest": public_key_digest.as_str(),
        "agent_runtime_key_claim": claim,
        "message": "Signed AgentRuntimeKeyClaim locally; authorize it on the controller before verifying runtime-self",
    }))
}

#[cfg(not(feature = "arkret"))]
pub(crate) async fn handle_channels_arkret_verify_runtime_self(
    _params: &Value,
    _channel: &Arc<GatewayChannel>,
) -> RpcResult {
    Err((
        INVALID_REQUEST,
        "Arkret support is not enabled in this build".to_owned(),
    ))
}

#[cfg(feature = "arkret")]
pub(crate) async fn handle_channels_arkret_verify_runtime_self(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let saved_configs = load_saved_channel_configs(channel).await;
    let Some(raw_config) = arkret_test_channel_config(parameters, &saved_configs) else {
        return Err((
            INVALID_REQUEST,
            "Arkret agent channel config is required".to_owned(),
        ));
    };
    let parsed =
        savfox_channels::arkret::ArkretChannelConfig::from_strict_agent_pairing_config(&raw_config)
            .map_err(|error| (INVALID_REQUEST, format!("{error:#}")))?;
    let account_id = parameters
        .get("account_id")
        .or_else(|| parameters.get("accountId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let account = if let Some(account_id) = account_id {
        parsed
            .accounts
            .iter()
            .find(|account| account.id == account_id)
    } else {
        parsed.accounts.first()
    }
    .ok_or_else(|| {
        (
            INVALID_REQUEST,
            "Arkret agent channel config has no runtime account to verify".to_owned(),
        )
    })?;
    let key_ref = account.key_ref.as_ref().ok_or_else(|| {
        (
            INVALID_REQUEST,
            format!("Arkret agent '{}' missing keyRef", account.id),
        )
    })?;
    let verification_method = account
        .verification_method
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            (
                INVALID_REQUEST,
                format!(
                    "Arkret agent '{}' missing authorized verificationMethod",
                    account.id
                ),
            )
        })?;
    let local_public_key_digest =
        savfox_channels::arkret::ed25519_runtime_public_key_digest(key_ref, verification_method)
            .map_err(|err| (INVALID_REQUEST, format!("{err:#}")))?;
    let client = crate::channels::arkret::construct_arkret_runtime_self_client(
        &channel.config().savfox_home,
        &parsed,
        account,
    )
    .await
    .map_err(|err| (INVALID_REQUEST, format!("{err:#}")))?;
    let agent_view = client
        .agent_get(&account.principal_id)
        .await
        .map_err(|err| {
            (
                INVALID_REQUEST,
                format!("ak.self.agent.resource.get.v1 failed: {err:#}"),
            )
        })?;
    let key_state = agent_view.key_state.as_ref().ok_or_else(|| {
        (
            INVALID_REQUEST,
            "ak.self.agent.resource.get.v1 response omitted key_state".to_owned(),
        )
    })?;
    let authorized_public_key_digest = key_state
        .authorized_public_key_digest
        .as_ref()
        .map(arkret::Hash::as_str);
    let key_digest_matches =
        authorized_public_key_digest.map(|digest| digest == local_public_key_digest);
    let status = agent_view.agent.lifecycle;
    let approved = matches!(
        status,
        arkret::AgentLifecycleState::Active | arkret::AgentLifecycleState::Paused
    ) && key_digest_matches == Some(true);
    let ready = status == arkret::AgentLifecycleState::Active && key_digest_matches == Some(true);
    let authorized_by_other_runtime = key_digest_matches == Some(false);
    if approved {
        let method = key_state
            .authorized_verification_method
            .as_ref()
            .ok_or_else(|| {
                (
                    INVALID_REQUEST,
                    "active Agent omitted its verification method".to_owned(),
                )
            })?;
        let evidence = key_state.current_signer_evidence.as_ref().ok_or_else(|| {
            (
                INVALID_REQUEST,
                "active Agent omitted its signer evidence".to_owned(),
            )
        })?;
        let signer = &evidence.authenticated_signer_evidence;
        if signer.signer_kind != arkret::AuthenticatedSignerKind::Agent {
            return Err((
                INVALID_REQUEST,
                "active Agent returned non-Agent signer evidence".to_owned(),
            ));
        }
        if signer.subject_id.as_str() != account.principal_id
            || &signer.verification_method != method
            || verification_method != method.as_str()
        {
            return Err((
                INVALID_REQUEST,
                "active Agent signer evidence does not match the configured runtime identity"
                    .to_owned(),
            ));
        }
    }
    let message = if ready {
        "Runtime-self verification succeeded; agent is active"
    } else if status == arkret::AgentLifecycleState::Paused && approved {
        "Runtime key authorized, but the agent is paused; resume it in Inkson before starting Savfox"
    } else if authorized_by_other_runtime {
        "Agent currently authorizes a different runtime key; this Savfox key is not active"
    } else if status == arkret::AgentLifecycleState::Deactivated {
        "Agent was deactivated"
    } else {
        "Runtime key is not yet authorized on the Arkret server"
    };
    Ok(json!({
        "platform": "arkret",
        "ok": true,
        "mode": "agent",
        "account_id": account.id.as_str(),
        "status": status.as_wire_str(),
        "approved": approved,
        "ready": ready,
        "key_digest_matches": key_digest_matches,
        "authorized_by_other_runtime": authorized_by_other_runtime,
        "authorized_event_ref": key_state.authorized_event_ref,
        "signer_resolution_evidence_ref": key_state.signer_resolution_evidence_ref,
        "current_signer_evidence": key_state.current_signer_evidence,
        "verification_method": key_state.authorized_verification_method,
        "message": message,
    }))
}

#[cfg(not(feature = "arkret"))]
pub(crate) async fn handle_channels_arkret_generate_runtime_key_ref(
    _params: &Value,
    _channel: &Arc<GatewayChannel>,
) -> RpcResult {
    Err((
        INVALID_REQUEST,
        "Arkret support is not enabled in this build".to_owned(),
    ))
}

#[cfg(feature = "arkret")]
pub(crate) async fn handle_channels_arkret_generate_runtime_key_ref(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let label = parameters
        .get("pairing_request_id")
        .or_else(|| parameters.get("pairingRequestId"))
        .or_else(|| parameters.get("account_id"))
        .or_else(|| parameters.get("accountId"))
        .or_else(|| parameters.get("agent_id"))
        .or_else(|| parameters.get("agentId"))
        .or_else(|| parameters.get("principalId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let _ = channel;
    let keyring_account = format!(
        "runtime-{}",
        sanitize_arkret_runtime_key_label(label.unwrap_or("agent"))
    );
    let source_key_ref = parameters
        .get("key_ref")
        .or_else(|| parameters.get("keyRef"))
        .filter(|value| !value.is_null())
        .map(|value| {
            serde_json::from_value::<savfox_channels::arkret::ArkretKeyRef>(value.clone())
                .map_err(|err| anyhow::anyhow!("invalid legacy Arkret keyRef: {err}"))
        })
        .transpose()
        .map_err(|err| (INVALID_REQUEST, err.to_string()))?;
    let key_ref = match source_key_ref {
        Some(savfox_channels::arkret::ArkretKeyRef::Keyring { service, account }) => {
            savfox_channels::arkret::ArkretKeyRef::Keyring { service, account }
        }
        Some(_) => {
            return Err((
                INVALID_REQUEST,
                "Arkret agent runtime keys must already use kind='keyring'; legacy key sources are not migrated"
                    .to_owned(),
            ));
        }
        None => savfox_channels::arkret::get_or_generate_ed25519_key_ref_in_keyring(
            "savfox-arkret",
            keyring_account,
        )
        .map_err(|err| (INTERNAL_ERROR, format!("{err:#}")))?,
    };
    let key_ref_json = serde_json::to_value(&key_ref)
        .map_err(|err| (INTERNAL_ERROR, format!("serialize Arkret keyRef: {err}")))?;
    Ok(json!({
        "platform": "arkret",
        "ok": true,
        "mode": "agent",
        "key_ref": key_ref_json,
        "message": "Arkret runtime key stored in the platform credential vault",
    }))
}

#[cfg(feature = "arkret")]
fn sanitize_arkret_runtime_key_label(label: &str) -> String {
    let mut sanitized = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            sanitized.push(ch);
        } else if !sanitized.ends_with('-') {
            sanitized.push('-');
        }
        if sanitized.len() >= 64 {
            break;
        }
    }
    let sanitized = sanitized.trim_matches('-');
    if sanitized.is_empty() {
        "agent".to_owned()
    } else {
        sanitized.to_owned()
    }
}

fn matrix_test_channel_config(
    parameters: &Value,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
) -> Option<savfox_core::config::channel_store::ChannelConfig> {
    if let Some(config) = parameters.get("config").filter(|value| value.is_object()) {
        let id = parameters
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("matrix-test");
        let name = parameters
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(id);
        return Some(savfox_core::config::channel_store::ChannelConfig {
            id: id.to_owned(),
            kind: "matrix".to_owned(),
            slug: id.to_owned(),
            name: name.to_owned(),
            enabled: true,
            config: config.clone(),
            router: None,
            dm_policy: None,
            group_policy: None,
            created_at: None,
            updated_at: None,
        });
    }

    if let Some(requested_id) = parameters
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return saved_configs
            .iter()
            .find(|config| {
                config.id == requested_id && channel_platform_matches_kind(&config.kind, "matrix")
            })
            .cloned();
    }

    saved_configs
        .iter()
        .find(|config| {
            channel_platform_matches_kind(&config.kind, "matrix")
                && config.enabled
                && saved_channel_config_ready(config)
        })
        .or_else(|| {
            saved_configs.iter().find(|config| {
                channel_platform_matches_kind(&config.kind, "matrix") && config.enabled
            })
        })
        .cloned()
}

async fn handle_matrix_channel_test(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
) -> RpcResult {
    let Some(raw_config) = matrix_test_channel_config(parameters, saved_configs) else {
        return Ok(json!({
            "platform": "matrix",
            "ok": false,
            "message": "matrix is not configured. Please add configuration in the channel settings.",
        }));
    };
    let parsed = savfox_channels::matrix::MatrixChannelConfig::from_channel_config(&raw_config)
        .ok_or_else(|| {
            (
                INVALID_REQUEST,
                "Matrix channel config must be an object".to_owned(),
            )
        })?;
    parsed
        .validate_auth()
        .map_err(|err| (INVALID_REQUEST, err.to_string()))?;

    let pending_invites =
        crate::channels::matrix::MatrixInviteStore::for_savfox_home(&channel.config().savfox_home)
            .list(false)
            .await
            .ok()
            .map(|invites| {
                invites
                    .into_iter()
                    .filter(|invite| invite.config_id == raw_config.id)
                    .count() as u32
            });

    match parsed.mode {
        savfox_channels::matrix::MatrixMode::User => {
            let resolved = GatewayChannel::resolve_matrix_client(
                &parsed.homeserver,
                parsed.access_token.as_deref(),
                parsed.user_id.as_deref(),
                parsed.password.as_deref(),
                parsed.device_name.as_deref(),
            )
            .await
            .map_err(|err| {
                (
                    INTERNAL_ERROR,
                    format!("Matrix authentication failed: {err}"),
                )
            })?;
            let joined_rooms = resolved
                .client
                .get_joined_rooms()
                .await
                .map(|rooms| rooms.len() as u32)
                .ok();
            Ok(json!({
                "platform": "matrix",
                "ok": true,
                "mode": "user",
                "user_id": resolved.user_id,
                "room_count": joined_rooms,
                "pending_invites": pending_invites,
                "message": match joined_rooms {
                    Some(count) => format!("Matrix user connection ok ({count} joined rooms)"),
                    None => "Matrix user connection ok".to_owned(),
                },
            }))
        }
        savfox_channels::matrix::MatrixMode::Appservice => Ok(json!({
            "platform": "matrix",
            "ok": true,
            "mode": "appservice",
            "registration_configured": true,
            "message": "Matrix appservice configuration is valid",
        })),
    }
}

pub(crate) async fn handle_channels_matrix_invites(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let include_dismissed = parameters
        .get("include_dismissed")
        .or_else(|| parameters.get("includeDismissed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let config_id = parameters
        .get("config_id")
        .or_else(|| parameters.get("configId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let store =
        crate::channels::matrix::MatrixInviteStore::for_savfox_home(&channel.config().savfox_home);
    let mut invites = store.list(include_dismissed).await.map_err(|err| {
        (
            INTERNAL_ERROR,
            format!("failed to load Matrix invites: {err}"),
        )
    })?;
    if let Some(config_id) = config_id {
        invites.retain(|invite| invite.config_id == config_id);
    }

    Ok(json!({
        "status": "ok",
        "invites": invites,
    }))
}

pub(crate) async fn handle_channels_matrix_invite_accept(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let room_id = parameters
        .get("room_id")
        .or_else(|| parameters.get("roomId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| (INVALID_REQUEST, "missing 'room_id' parameter".to_owned()))?;
    let config_id = parameters
        .get("config_id")
        .or_else(|| parameters.get("configId"))
        .and_then(Value::as_str)
        .unwrap_or("");

    channel
        .accept_matrix_invite(config_id, room_id)
        .await
        .map_err(|err| {
            (
                INTERNAL_ERROR,
                format!("failed to accept Matrix invite: {err}"),
            )
        })?;

    Ok(json!({
        "status": "accepted",
        "room_id": room_id,
    }))
}

pub(crate) async fn handle_channels_matrix_invite_reject(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let room_id = parameters
        .get("room_id")
        .or_else(|| parameters.get("roomId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| (INVALID_REQUEST, "missing 'room_id' parameter".to_owned()))?;
    let config_id = parameters
        .get("config_id")
        .or_else(|| parameters.get("configId"))
        .and_then(Value::as_str)
        .unwrap_or("");

    channel
        .reject_matrix_invite(config_id, room_id)
        .await
        .map_err(|err| {
            (
                INTERNAL_ERROR,
                format!("failed to reject Matrix invite: {err}"),
            )
        })?;

    Ok(json!({
        "status": "rejected",
        "room_id": room_id,
    }))
}

pub(crate) async fn handle_channels_matrix_invite_dismiss(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let room_id = parameters
        .get("room_id")
        .or_else(|| parameters.get("roomId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| (INVALID_REQUEST, "missing 'room_id' parameter".to_owned()))?;
    let config_id = parameters
        .get("config_id")
        .or_else(|| parameters.get("configId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| (INVALID_REQUEST, "missing 'config_id' parameter".to_owned()))?;

    let store =
        crate::channels::matrix::MatrixInviteStore::for_savfox_home(&channel.config().savfox_home);
    let dismissed = store.dismiss(config_id, room_id).await.map_err(|err| {
        (
            INTERNAL_ERROR,
            format!("failed to dismiss Matrix invite: {err}"),
        )
    })?;

    Ok(json!({
        "status": if dismissed { "dismissed" } else { "not_found" },
        "room_id": room_id,
    }))
}

pub(crate) async fn handle_channels_account_update(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let platform = parameters
        .get("platform")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let account = parameters
        .get("account")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let enabled = parameters
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if platform.is_empty() {
        return Err((INVALID_REQUEST, "missing 'platform' parameter".to_owned()));
    }
    if account.is_empty() {
        return Err((INVALID_REQUEST, "missing 'account' parameter".to_owned()));
    }

    let path = channel
        .config()
        .savfox_home
        .join("gateway")
        .join("channel-accounts.json");
    let mut root = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}));
    if !root.is_object() {
        root = json!({});
    }
    root[platform]["accounts"][account] = json!({
        "enabled": enabled,
        "updated_at": chrono::Utc::now().to_rfc3339(),
    });

    let _ = crate::json_store::ensure_parent_dir(&path).await;
    let payload = serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_owned());
    if let Err(err) = tokio::fs::write(&path, payload).await {
        return Err((
            INTERNAL_ERROR,
            format!("failed to persist account state: {err}"),
        ));
    }

    Ok(json!({
        "platform": platform,
        "account": account,
        "enabled": enabled,
        "status": "updated",
    }))
}

const DIRECTORY_SUPPORTED_CHANNELS: [&str; 6] =
    ["discord", "slack", "telegram", "whatsapp", "qq", "wechat"];

fn normalize_directory_channel(value: &str) -> Option<String> {
    let normalized = value.trim().to_ascii_lowercase();
    if DIRECTORY_SUPPORTED_CHANNELS.contains(&normalized.as_str()) {
        Some(normalized)
    } else {
        None
    }
}

fn parse_directory_channels(parameters: &Value) -> Result<Vec<String>, (i64, String)> {
    let mut channels = Vec::new();

    if let Some(raw_channels) = parameters.get("channels").and_then(|v| v.as_array()) {
        for raw in raw_channels {
            if let Some(value) = raw.as_str() {
                let Some(channel) = normalize_directory_channel(value) else {
                    return Err((INVALID_PARAMS, format!("unsupported channel: {value}")));
                };
                if !channels.contains(&channel) {
                    channels.push(channel);
                }
            }
        }
    }

    for key in ["channel", "platform"] {
        if let Some(value) = parameters.get(key).and_then(|v| v.as_str()) {
            let Some(channel) = normalize_directory_channel(value) else {
                return Err((INVALID_PARAMS, format!("unsupported channel: {value}")));
            };
            if !channels.contains(&channel) {
                channels.push(channel);
            }
        }
    }

    if channels.is_empty() {
        return Ok(DIRECTORY_SUPPORTED_CHANNELS
            .iter()
            .map(|v| (*v).to_owned())
            .collect());
    }

    Ok(channels)
}

fn parse_directory_query(parameters: &Value) -> Option<String> {
    let query = parameters.get("query").and_then(|v| v.as_str())?.trim();
    if query.is_empty() {
        None
    } else {
        Some(query.to_ascii_lowercase())
    }
}

fn parse_directory_limit(parameters: &Value, default_limit: usize) -> usize {
    parameters
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v.clamp(1, 500) as usize)
        .unwrap_or(default_limit)
}

fn directory_query_match(query: Option<&str>, fields: &[&str]) -> bool {
    let Some(query) = query else {
        return true;
    };
    fields
        .iter()
        .any(|value| value.to_ascii_lowercase().contains(query))
}

fn session_platform(entry: &SessionEntry) -> Option<String> {
    let channel = entry
        .channel
        .as_deref()
        .or(entry.last_channel.as_deref())
        .or(entry.from.as_deref())?;
    if let Some((platform, _)) = channel.split_once(':') {
        let trimmed = platform.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_ascii_lowercase())
        }
    } else {
        let trimmed = channel.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_ascii_lowercase())
        }
    }
}

fn session_channel_id(entry: &SessionEntry) -> Option<String> {
    let channel = entry.channel.as_deref().or(entry.last_channel.as_deref())?;
    if let Some((_, id)) = channel.split_once(':') {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    } else {
        None
    }
}

fn session_group_id(entry: &SessionEntry) -> Option<String> {
    if let Some(group_id) = entry
        .group_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(group_id.to_owned());
    }

    if matches!(entry.chat_type.as_deref(), Some("group" | "channel")) {
        return session_channel_id(entry);
    }
    None
}

fn latest_provenance(entry: &SessionEntry) -> Option<&crate::session::SessionMessageProvenance> {
    entry.provenance.iter().max_by_key(|item| item.timestamp)
}

fn session_peer_id(entry: &SessionEntry) -> Option<String> {
    entry
        .to
        .as_deref()
        .or(entry.last_to.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            latest_provenance(entry)
                .map(|item| item.user_id.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            entry
                .identity
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
}

fn session_display_name(entry: &SessionEntry) -> Option<String> {
    latest_provenance(entry)
        .map(|item| item.name.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn channel_accounts_path(channel: &GatewayChannel) -> std::path::PathBuf {
    channel
        .config()
        .savfox_home
        .join("gateway")
        .join("channel-accounts.json")
}

async fn load_channel_accounts(channel: &GatewayChannel) -> Value {
    let path = channel_accounts_path(channel);
    let content = tokio::fs::read_to_string(path)
        .await
        .unwrap_or_else(|_| "{}".to_owned());
    serde_json::from_str::<Value>(&content)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}))
}

fn directory_channel_configured(
    channel: &str,
    runtime: &crate::channel::RuntimeBridgeSecrets,
    saved_configs: &[savfox_core::config::channel_store::ChannelConfig],
) -> bool {
    runtime_channel_configured(channel, runtime)
        || saved_channel_state(saved_configs, channel).ready
}

pub(crate) async fn handle_directory_self(
    parameters: &Value,
    channel: &Arc<GatewayChannel>,
    session_store: &Arc<SessionStore>,
) -> RpcResult {
    let channels = parse_directory_channels(parameters)?;
    let runtime = channel.runtime_channel_secrets().await;
    let saved_configs = load_saved_channel_configs(channel).await;
    let account_doc = load_channel_accounts(channel).await;
    let sessions = session_store.list().await;

    let mut accounts = Vec::new();

    for channel in &channels {
        let configured = directory_channel_configured(channel, &runtime, &saved_configs);
        let mut seen_accounts = HashSet::new();

        if let Some(account_map) = account_doc
            .get(channel)
            .and_then(|v| v.get("accounts"))
            .and_then(|v| v.as_object())
        {
            for (account_id, details) in account_map {
                let account_id = account_id.trim();
                if account_id.is_empty() {
                    continue;
                }
                let enabled = details
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if seen_accounts.insert(account_id.to_owned()) {
                    accounts.push(json!({
                        "channel": channel,
                        "account_id": account_id,
                        "configured": configured,
                        "enabled": enabled,
                        "source": "channel-accounts",
                    }));
                }
            }
        }

        for entry in &sessions {
            if session_platform(entry).as_deref() != Some(channel.as_str()) {
                continue;
            }
            let Some(account_id) = entry
                .account_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            if seen_accounts.insert(account_id.to_owned()) {
                accounts.push(json!({
                    "channel": channel,
                    "account_id": account_id,
                    "configured": configured,
                    "enabled": true,
                    "source": "sessions",
                }));
            }
        }

        if seen_accounts.is_empty() {
            let fallback_account = match channel.as_str() {
                "whatsapp" => std::env::var("WHATSAPP_PHONE_NUMBER_ID")
                    .unwrap_or_else(|_| "default".to_owned()),
                _ => "default".to_owned(),
            };
            accounts.push(json!({
                "channel": channel,
                "account_id": fallback_account,
                "configured": configured,
                "enabled": configured,
                "source": "runtime",
            }));
        }
    }

    Ok(json!({
        "channels": channels,
        "accounts": accounts,
    }))
}

pub(crate) async fn handle_directory_peers_list(
    parameters: &Value,
    session_store: &Arc<SessionStore>,
) -> RpcResult {
    let channels = parse_directory_channels(parameters)?;
    let channel_set: HashSet<String> = channels.iter().cloned().collect();
    let query = parse_directory_query(parameters);
    let limit = parse_directory_limit(parameters, 50);

    let mut entries = session_store.list().await;
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));

    let mut seen = HashSet::new();
    let mut peers = Vec::new();

    for entry in entries {
        let Some(channel) = session_platform(&entry) else {
            continue;
        };
        if !channel_set.contains(&channel) {
            continue;
        }

        let Some(peer_id) = session_peer_id(&entry) else {
            continue;
        };
        let name = session_display_name(&entry).unwrap_or_else(|| peer_id.clone());
        let identity = entry.identity.clone().unwrap_or_default();
        let chat_type = entry.chat_type.clone().unwrap_or_else(|| "dm".to_owned());

        if !directory_query_match(
            query.as_deref(),
            &[&channel, &peer_id, &name, &identity, &chat_type],
        ) {
            continue;
        }

        let dedupe_key = format!("{channel}:{peer_id}");
        if !seen.insert(dedupe_key) {
            continue;
        }

        peers.push(json!({
            "channel": channel,
            "peer_id": peer_id,
            "name": name,
            "identity": entry.identity,
            "chat_type": chat_type,
            "group_id": entry.group_id,
            "last_seen_ms": entry.updated_at,
            "session_id": entry.session_id,
        }));

        if peers.len() >= limit {
            break;
        }
    }

    Ok(json!({
        "channels": channels,
        "query": query,
        "limit": limit,
        "peers": peers,
    }))
}

#[derive(Debug, Clone, Default)]
struct DirectoryGroupAccumulator {
    channel: String,
    group_id: String,
    name: String,
    topic: Option<String>,
    members: HashSet<String>,
    sessions: u64,
    last_seen_ms: u64,
}

pub(crate) async fn handle_directory_groups_list(
    parameters: &Value,
    session_store: &Arc<SessionStore>,
) -> RpcResult {
    let channels = parse_directory_channels(parameters)?;
    let channel_set: HashSet<String> = channels.iter().cloned().collect();
    let query = parse_directory_query(parameters);
    let limit = parse_directory_limit(parameters, 50);

    let mut grouped: HashMap<String, DirectoryGroupAccumulator> = HashMap::new();
    for entry in session_store.list().await {
        let Some(channel) = session_platform(&entry) else {
            continue;
        };
        if !channel_set.contains(&channel) {
            continue;
        }

        let Some(group_id) = session_group_id(&entry) else {
            continue;
        };
        let group_name_candidate = entry
            .subject
            .clone()
            .or(entry.group_channel.clone())
            .or(entry.label.clone())
            .filter(|value| !value.trim().is_empty());
        let key = format!("{channel}:{group_id}");
        let accumulator = grouped
            .entry(key)
            .or_insert_with(|| DirectoryGroupAccumulator {
                channel: channel.clone(),
                group_id: group_id.clone(),
                name: group_name_candidate
                    .clone()
                    .unwrap_or_else(|| group_id.clone()),
                topic: group_name_candidate.clone(),
                members: HashSet::new(),
                sessions: 0,
                last_seen_ms: entry.updated_at,
            });

        accumulator.sessions = accumulator.sessions.saturating_add(1);
        accumulator.last_seen_ms = accumulator.last_seen_ms.max(entry.updated_at);
        if (accumulator.name == accumulator.group_id || accumulator.name.trim().is_empty())
            && group_name_candidate.is_some()
        {
            accumulator.name = group_name_candidate.clone().unwrap_or_default();
        }
        if accumulator
            .topic
            .as_deref()
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
            && group_name_candidate.is_some()
        {
            accumulator.topic = group_name_candidate.clone();
        }

        for provenance in &entry.provenance {
            if !provenance.user_id.trim().is_empty() {
                accumulator.members.insert(provenance.user_id.clone());
            }
        }
        if let Some(peer_id) = session_peer_id(&entry) {
            accumulator.members.insert(peer_id);
        }
    }

    let mut groups = grouped
        .into_values()
        .filter(|group| {
            directory_query_match(
                query.as_deref(),
                &[&group.channel, &group.group_id, &group.name],
            )
        })
        .map(|group| {
            json!({
                "channel": group.channel,
                "group_id": group.group_id,
                "name": group.name,
                "topic": group.topic,
                "members_estimate": group.members.len(),
                "sessions": group.sessions,
                "last_seen_ms": group.last_seen_ms,
            })
        })
        .collect::<Vec<_>>();

    groups.sort_by_key(|item| {
        std::cmp::Reverse(
            item.get("last_seen_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        )
    });
    groups.truncate(limit);

    Ok(json!({
        "channels": channels,
        "query": query,
        "limit": limit,
        "groups": groups,
    }))
}

#[derive(Debug, Clone, Default)]
struct DirectoryMemberAccumulator {
    channel: String,
    user_id: String,
    name: String,
    sessions: u64,
    last_seen_ms: u64,
}

pub(crate) async fn handle_directory_groups_members(
    parameters: &Value,
    session_store: &Arc<SessionStore>,
) -> RpcResult {
    let group_id = parameters
        .get("group_id")
        .or_else(|| parameters.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if group_id.is_empty() {
        return Err((INVALID_PARAMS, "missing 'group_id' parameter".to_owned()));
    }

    let channels = parse_directory_channels(parameters)?;
    let channel_set: HashSet<String> = channels.iter().cloned().collect();
    let query = parse_directory_query(parameters);
    let limit = parse_directory_limit(parameters, 200);

    let mut members: HashMap<String, DirectoryMemberAccumulator> = HashMap::new();

    for entry in session_store.list().await {
        let Some(channel) = session_platform(&entry) else {
            continue;
        };
        if !channel_set.contains(&channel) {
            continue;
        }
        if session_group_id(&entry).as_deref() != Some(group_id.as_str()) {
            continue;
        }

        if entry.provenance.is_empty() {
            if let Some(peer_id) = session_peer_id(&entry) {
                let name = session_display_name(&entry).unwrap_or_else(|| peer_id.clone());
                let key = format!("{channel}:{peer_id}");
                let member = members
                    .entry(key)
                    .or_insert_with(|| DirectoryMemberAccumulator {
                        channel: channel.clone(),
                        user_id: peer_id.clone(),
                        name: name.clone(),
                        sessions: 0,
                        last_seen_ms: entry.updated_at,
                    });
                member.sessions = member.sessions.saturating_add(1);
                member.last_seen_ms = member.last_seen_ms.max(entry.updated_at);
                if member.name.trim().is_empty() && !name.trim().is_empty() {
                    member.name = name;
                }
            }
            continue;
        }

        for provenance in &entry.provenance {
            let user_id = provenance.user_id.trim();
            if user_id.is_empty() {
                continue;
            }
            let name = provenance.name.trim();
            let key = format!("{channel}:{user_id}");
            let member = members
                .entry(key)
                .or_insert_with(|| DirectoryMemberAccumulator {
                    channel: channel.clone(),
                    user_id: user_id.to_owned(),
                    name: if name.is_empty() {
                        user_id.to_owned()
                    } else {
                        name.to_owned()
                    },
                    sessions: 0,
                    last_seen_ms: entry.updated_at.max(provenance.timestamp),
                });

            member.sessions = member.sessions.saturating_add(1);
            member.last_seen_ms = member
                .last_seen_ms
                .max(entry.updated_at)
                .max(provenance.timestamp);
            if member.name == member.user_id && !name.is_empty() {
                member.name = name.to_owned();
            }
        }
    }

    let mut list = members
        .into_values()
        .filter(|member| {
            directory_query_match(
                query.as_deref(),
                &[&member.channel, &member.user_id, &member.name],
            )
        })
        .map(|member| {
            json!({
                "channel": member.channel,
                "user_id": member.user_id,
                "name": member.name,
                "sessions": member.sessions,
                "last_seen_ms": member.last_seen_ms,
            })
        })
        .collect::<Vec<_>>();

    list.sort_by_key(|item| {
        std::cmp::Reverse(
            item.get("last_seen_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        )
    });
    list.truncate(limit);

    Ok(json!({
        "group_id": group_id,
        "channels": channels,
        "query": query,
        "limit": limit,
        "members": list,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        SavedChannelState, arkret_test_channel_config, insert_saved_channel_metadata,
        matrix_test_channel_config, saved_channel_config_ready,
    };
    #[cfg(feature = "arkret")]
    use super::{insert_arkret_listener_summary, sanitize_arkret_runtime_key_label};

    #[test]
    fn server_instance_payloads_feed_dashboard_health() {
        let discord = super::instance_status("discord", true, true, true, None);
        let matrix = super::instance_status("matrix", true, false, false, Some("sync failed"));
        let mut arkret = super::instance_status("arkret", true, true, false, None);
        arkret.insert("account_id".into(), json!("current"));
        super::insert_arkret_listener_summary(
            &mut arkret,
            vec![json!({
                "account_id":"current","phase":"retry_wait","last_error":"session failed"
            })],
        );
        let payload =
            json!({"instances":{"discord-main":discord,"matrix-main":matrix,"arkret-main":arkret}});
        assert!(!payload.to_string().contains("lastError"));
        let received: savfox_gateway_shared::ChannelsStatusSnapshot =
            serde_json::from_value(payload).unwrap();
        assert_eq!(
            received.instance_health(),
            savfox_gateway_shared::ChannelHealthCounts {
                connected: 1,
                running: 1,
                disconnected: 1,
                errors: 2
            }
        );
    }

    fn channel_config(
        kind: &str,
        config: serde_json::Value,
    ) -> savfox_core::config::channel_store::ChannelConfig {
        savfox_core::config::channel_store::ChannelConfig {
            id: format!("{kind}-default"),
            kind: kind.to_owned(),
            slug: String::new(),
            name: kind.to_owned(),
            enabled: true,
            config,
            router: None,
            dm_policy: None,
            group_policy: None,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn channel_test_selects_the_requested_instance() {
        let mut arkret_one = channel_config("arkret", json!({"mode": "agent"}));
        arkret_one.id = "arkret-one".to_owned();
        let mut arkret_two = channel_config("arkret", json!({"mode": "agent"}));
        arkret_two.id = "arkret-two".to_owned();
        let mut matrix_one = channel_config("matrix", json!({"homeserver": "one"}));
        matrix_one.id = "matrix-one".to_owned();
        let saved = vec![arkret_one, arkret_two, matrix_one];

        assert_eq!(
            arkret_test_channel_config(&json!({"id": "arkret-two"}), &saved)
                .map(|config| config.id),
            Some("arkret-two".to_owned())
        );
        assert_eq!(
            matrix_test_channel_config(&json!({"id": "matrix-one"}), &saved)
                .map(|config| config.id),
            Some("matrix-one".to_owned())
        );
        assert!(arkret_test_channel_config(&json!({"id": "arkret-missing"}), &saved).is_none());
    }

    #[tokio::test]
    async fn runtime_actions_require_an_exact_persistent_instance() {
        use savfox_core::config::channel_store::merge_channel_config;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        for (kind, id) in [
            ("matrix", "matrix-a"),
            ("matrix", "matrix-b"),
            ("whatsapp", "whatsapp-a"),
        ] {
            merge_channel_config(&home, kind, "same", &json!({"id":id}))
                .await
                .unwrap();
        }
        for invalid in [
            json!({"platform":"matrix"}),
            json!({"id":"matrix"}),
            json!({"id":"matrix-a","platform":"discord"}),
            json!({"id":"matrix-missing"}),
            json!({"id":"whatsapp-a"}),
        ] {
            assert!(super::runtime_target(&invalid, &home).await.is_err());
        }
        let selected = super::runtime_target(&json!({"id":"matrix-b","platform":"matrix"}), &home)
            .await
            .unwrap();
        assert_eq!(selected.id, "matrix-b");
    }

    #[test]
    fn send_only_channel_needs_no_listener_or_form() {
        let spec = savfox_gateway_shared::ChannelCapabilities {
            send: true,
            ..savfox_gateway_shared::ChannelCapabilities::new("mock")
        };
        let listed = json!(spec);
        let status = super::platform_status(spec, true);
        assert_eq!(status["capabilities"], listed);
        assert_eq!(listed["send"], true);
        assert_eq!(listed["configurable"], false);
        assert_eq!(listed["receive"], false);
        assert_eq!(status["running"], false);
        assert_eq!(status["connected"], false);
    }

    #[test]
    fn channel_status_metadata_never_returns_credential_bearing_webhook_urls() {
        for kind in ["webhook", "dingtalk"] {
            let config = channel_config(
                kind,
                json!({
                    "webhook_url": "https://hooks.example.com/send?access_token=secret-token"
                }),
            );
            let state = SavedChannelState {
                exists: true,
                enabled: true,
                ready: true,
                channel_name: Some("Default".to_owned()),
                channel_slug: Some("default".to_owned()),
                config: Some(config),
            };
            let mut info = serde_json::Map::new();

            insert_saved_channel_metadata(&mut info, kind, &state);

            let serialized = Value::Object(info);
            assert_eq!(serialized["callback_configured"], true);
            assert!(!serialized.to_string().contains("secret-token"));
            assert!(serialized.get("webhook_url").is_none());
            assert!(serialized.get("callback_url").is_none());
        }
    }

    /// Exact verificationMethod authorized for this Agent runtime key.
    ///
    /// It is supplied independently as a complete DID URL and is never derived
    /// from the stable Agent core id or a synthetic Signal device identity.
    #[cfg(feature = "arkret")]
    fn sdk_agent_verification_method() -> String {
        "did:web:agent.example#runtime-1".to_owned()
    }

    #[cfg(feature = "arkret")]
    fn approved_agent_channel_config() -> savfox_core::config::channel_store::ChannelConfig {
        use base64::Engine as _;

        let signing_key = ed25519_dalek::SigningKey::from_bytes(&[37; 32]);
        let mut config = channel_config(
            "arkret",
            json!({
                "mode": "agent",
                "baseUrl": "https://arkret.example.org",
                "serviceId": "ak:did_core:web:arkret.example.org",
                "agentId": "ak:did_core:web:agent.example",
                "principalControlRealmId": arkret::RealmId::from_event_id(
                    &arkret::EventId::from_digest(
                        arkret::canonical::DigestSuite::Sha256,
                        [0x11; 32]
                    )
                ),
                "keyRef": {
                    "kind": "inline_seed_base64",
                    "value": base64::engine::general_purpose::STANDARD_NO_PAD.encode(signing_key.to_bytes())
                },
                "verificationMethod": sdk_agent_verification_method(),
                "authorizedEventRef": arkret::EventId::from_digest(
                    arkret::canonical::DigestSuite::Sha256,
                    [0x63; 32]
                ),
                "controllerAccountId": {
                    "principal_id": "ak:did_core:web:controller.example",
                    "station_id": "ak:did_core:web:station.example"
                },
                "requestedScope": savfox_channels::arkret::default_agent_runtime_scope().unwrap()
            }),
        );
        let jwk = arkret::signatures::JsonWebKey::from_ed25519_verifying_key(
            &signing_key.verifying_key(),
        );
        let evidence = arkret::build_agent_signer_evidence(
            arkret::DidCoreId::new("ak:did_core:web:agent.example").unwrap(),
            arkret::DidUrl::new(sdk_agent_verification_method()).unwrap(),
            serde_json::from_value(serde_json::to_value(jwk).unwrap()).unwrap(),
            arkret::StreamCommitId::from_digest([55; 32]),
            "2026-09-16T00:00:00.000Z".parse().unwrap(),
        )
        .unwrap();
        let reference = evidence.signer_evidence_ref().unwrap();
        config.config["signerResolutionEvidenceRef"] = json!(reference);
        config.config["currentSignerEvidence"] = json!(arkret::KeyStateCurrentSignerEvidence {
            signer_resolution_evidence_ref: reference,
            authenticated_signer_evidence: evidence,
        });
        config
    }

    #[test]
    fn line_ready_accepts_channel_access_token_alias() {
        let config = channel_config(
            "line",
            json!({
                "channel_access_token": "token-123",
                "channel_secret": "secret-123"
            }),
        );

        assert!(saved_channel_config_ready(&config));
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_runtime_key_label_is_filesystem_safe() {
        assert_eq!(
            sanitize_arkret_runtime_key_label("did:webvh:example.org:agents/support"),
            "did-webvh-example.org-agents-support"
        );
        assert_eq!(sanitize_arkret_runtime_key_label(""), "agent");
    }

    #[test]
    fn googlechat_ready_requires_webhook_url() {
        let ready = channel_config(
            "googlechat",
            json!({
                "webhook_url": "https://chat.googleapis.com/v1/spaces/AAAA/messages"
            }),
        );
        let not_ready = channel_config(
            "googlechat",
            json!({
                "space_id": "spaces/AAAA"
            }),
        );

        assert!(saved_channel_config_ready(&ready));
        assert!(!saved_channel_config_ready(&not_ready));
    }

    #[test]
    fn qq_and_wechat_ready_require_webhook_url() {
        let qq = channel_config(
            "qq",
            json!({
                "webhook_url": "https://bridge.example.com/qq/send"
            }),
        );
        let wechat = channel_config(
            "wechat",
            json!({
                "webhook_url": "https://bridge.example.com/wechat/send"
            }),
        );

        assert!(saved_channel_config_ready(&qq));
        assert!(saved_channel_config_ready(&wechat));
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_agent_ready_requires_completed_runtime_pairing() {
        let ready = approved_agent_channel_config();
        let missing_authorization = channel_config(
            "arkret",
            json!({
                "mode": "agent",
                "baseUrl": "https://arkret.example.org",
                "serviceId": "ak:did_core:web:arkret.example.org",
                "agentId": "ak:did_core:web:agent.example",
                "principalControlRealmId": arkret::RealmId::from_event_id(
                    &arkret::EventId::from_digest(
                        arkret::canonical::DigestSuite::Sha256,
                        [0x11; 32]
                    )
                ),
                "keyRef": { "kind": "env", "var": "SAVFOX_ARKRET_AGENT_KEY" },
                "verificationMethod": "did:web:agent.example#runtime-1"
            }),
        );

        let parsed_ready =
            savfox_channels::arkret::ArkretChannelConfig::from_channel_config(&ready)
                .expect("ready Arkret config should parse");
        parsed_ready
            .validate()
            .expect("ready Arkret config should validate");
        assert!(saved_channel_config_ready(&ready));
        assert!(!saved_channel_config_ready(&missing_authorization));
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_agent_ready_rejects_content_scope_without_service_scope() {
        let content_only = channel_config(
            "arkret",
            json!({
                "mode": "agent",
                "baseUrl": "https://arkret.example.org",
                "serviceId": "ak:did_core:web:arkret.example.org",
                "agentId": "ak:did_core:web:agent.example",
                "principalControlRealmId": arkret::RealmId::from_event_id(
                    &arkret::EventId::from_digest(
                        arkret::canonical::DigestSuite::Sha256,
                        [0x11; 32]
                    )
                ),
                "keyRef": { "kind": "env", "var": "SAVFOX_ARKRET_AGENT_KEY" },
                "verificationMethod": "did:web:agent.example#runtime-1",
                "authorizedEventRef": "ak:event:AQABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f",
                "requestedScope": ["ak.event.read", "ak.message.create"],
                "listen": true,
                "send": false
            }),
        );

        assert!(!saved_channel_config_ready(&content_only));
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_metadata_separates_pairing_from_runtime_readiness() {
        let config = approved_agent_channel_config();
        let authorized_event_ref = config.config["authorizedEventRef"].clone();
        let state = SavedChannelState {
            exists: true,
            enabled: true,
            ready: true,
            channel_name: Some("Arkret".to_owned()),
            channel_slug: Some("arkret".to_owned()),
            config: Some(config),
        };
        let mut info = serde_json::Map::new();

        insert_saved_channel_metadata(&mut info, "arkret", &state);

        assert_eq!(info["runtime_pairing_state"], "paired");
        assert_eq!(info["runtime_phase"], "stopped");
        assert_eq!(info["runtime_ready"], false);
        assert_eq!(info["authorized_event_ref"], authorized_event_ref);
        assert_eq!(info["verification_method"], sdk_agent_verification_method());
        assert_eq!(
            info["runtime_scope_count"],
            savfox_channels::arkret::default_agent_runtime_scope()
                .unwrap()
                .len()
        );
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_listener_summary_surfaces_retry_failure() {
        let mut info = serde_json::Map::new();
        info.insert("account_id".to_owned(), json!("current"));
        insert_arkret_listener_summary(
            &mut info,
            vec![json!({
                "account_id": "current",
                "running": true,
                "phase": "retry_wait",
                "last_error": "session authentication failed"
            })],
        );

        assert_eq!(info["runtime_ready"], false);
        assert_eq!(info["runtime_phase"], "retry_wait");
        assert_eq!(info["last_error"], "session authentication failed");
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_listener_summary_ignores_retired_pairing_failure() {
        let mut info = serde_json::Map::new();
        info.insert("account_id".to_owned(), json!("new-account"));
        info.insert("last_error".to_owned(), json!("stale aggregate error"));
        info.insert("last_reason_code".to_owned(), json!("proof_invalid"));
        insert_arkret_listener_summary(
            &mut info,
            vec![
                json!({"account_id":"old-account", "running":false, "phase":"stopped",
                "last_error":"old session refused", "last_reason_code":"proof_invalid"}),
                json!({"account_id":"new-account", "running":true, "phase":"subscribing",
                "last_error":null, "last_reason_code":null}),
            ],
        );
        assert_eq!(info["runtime_ready"], true);
        assert_eq!(info["runtime_phase"], "subscribing");
        assert!(info["last_error"].is_null());
        assert!(info["last_reason_code"].is_null());
        assert_eq!(info["listener_diagnostics"].as_array().unwrap().len(), 1);
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_listener_summary_cannot_inherit_retired_connection() {
        let mut info = serde_json::Map::new();
        info.insert("account_id".to_owned(), json!("new-account"));
        insert_arkret_listener_summary(
            &mut info,
            vec![json!({"account_id":"old-account", "running":true, "phase":"subscribing"})],
        );
        assert_eq!(info["runtime_ready"], false);
        assert_eq!(info["runtime_phase"], "stopped");
        assert!(info["listener_diagnostics"].as_array().unwrap().is_empty());
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_listener_summary_keeps_current_failure_with_retired_connection() {
        let mut info = serde_json::Map::new();
        info.insert("account_id".to_owned(), json!("new-account"));
        insert_arkret_listener_summary(
            &mut info,
            vec![
                json!({"account_id":"old-account", "running":true, "phase":"subscribing"}),
                json!({"account_id":"new-account", "running":true, "phase":"retry_wait",
                "last_error":"current session refused", "last_reason_code":"proof_invalid"}),
            ],
        );
        assert_eq!(info["runtime_ready"], false);
        assert_eq!(info["runtime_phase"], "retry_wait");
        assert_eq!(info["last_error"], "current session refused");
        assert_eq!(info["last_reason_code"], "proof_invalid");
    }

    #[cfg(feature = "arkret")]
    #[test]
    fn arkret_applet_ready_requires_valid_applet_config() {
        let ready = channel_config(
            "arkret",
            json!({
                "mode": "applet",
                "appletId": "ak:applet:21532600-0000-7000-8000-000000000000",
                "serviceId": "ak:did_core:webvh:z6mkbridge",
                "service_did":"did:webvh:z6mkbridge:bridge.example",
                "service_resolution_path":"service-resolution.json",
                "trust_domain":"ak:trust_domain:example.net",
                "verification_method":"did:webvh:z6mkbridge:bridge.example#key-1",
                "managed_actor_authoring":{"principal_endpoint":"https://actors.example", "key_encryption_key_hex":"22".repeat(32)},
                "controllerPrincipalId": "ak:did_core:webvh:zAdminScid",
                "baseUrl": "https://savfox.example/appservices/arkret/arkret-default",
                "arkretServerUrl": "https://arkret.example.org",
                "arkretServerDid": "did:webvh:z6mkstation:arkret.example.org",
                "keyRef": { "kind": "env", "var": "SAVFOX_ARKRET_APPLET_KEY" },
                "protocols": ["slack"],
                "namespaces": {
                    "realms": [
                        { "pattern": "slack:team:*:channel:*", "exclusive": true }
                    ],
                    "handles": [
                        { "pattern": "slack.acme.example/*", "exclusive": false }
                    ]
                }
            }),
        );
        let missing_server_trust = channel_config(
            "arkret",
            json!({
                "mode": "applet",
                "appletId": "ak:applet:21532600-0000-7000-8000-000000000000",
                "serviceId": "ak:did_core:webvh:z6mkbridge",
                "service_did":"did:webvh:z6mkbridge:bridge.example",
                "service_resolution_path":"service-resolution.json",
                "trust_domain":"ak:trust_domain:example.net",
                "verification_method":"did:webvh:z6mkbridge:bridge.example#key-1",
                "managed_actor_authoring":{"principal_endpoint":"https://actors.example", "key_encryption_key_hex":"22".repeat(32)},
                "controllerPrincipalId": "ak:did_core:webvh:zAdminScid",
                "baseUrl": "https://savfox.example/appservices/arkret/arkret-default",
                "arkretServerUrl": "https://arkret.example.org",
                "protocols": ["slack"]
            }),
        );

        assert!(saved_channel_config_ready(&ready));
        assert!(!saved_channel_config_ready(&missing_server_trust));
    }
}
