use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Wire value used in place of a configured channel credential.
///
/// This constant is shared by the gateway and web editor so a redacted value
/// can never be mistaken for a real credential during save/export flows.
pub const CHANNEL_SECRET_REDACTION_PLACEHOLDER: &str = "__SAVFOX_CHANNEL_SECRET_REDACTED__";

/// Return whether a Channel config field carries secret or credential-bearing
/// data and therefore must be write-only on ordinary RPC responses.
///
/// Keys are normalized across snake_case, camelCase, kebab-case and dotted
/// forms. Explicit entries cover current fields whose names do not contain a
/// conventional credential marker.
#[must_use]
pub fn channel_config_key_is_sensitive(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();

    normalized.contains("token")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("credential")
        || normalized.contains("privatekey")
        || normalized.contains("signingkey")
        || normalized.contains("keyencryptionkey")
        || matches!(
            normalized.as_str(),
            "authorization"
                | "accesscode"
                | "keypair"
                | "keyref"
                | "managedactorauthoring"
                | "loginchallenge"
                | "pairingcode"
                | "webhookurl"
        )
}

/// Independent gateway capabilities. A form does not imply a running listener,
/// and a webhook does not imply support for outbound delivery.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct ChannelCapabilities {
    pub platform: &'static str,
    pub configurable: bool,
    pub receive: bool,
    pub send: bool,
    pub probe: bool,
    pub listener: bool,
    pub endpoint: Option<&'static str>,
}

impl ChannelCapabilities {
    pub const fn new(platform: &'static str) -> Self {
        Self {
            platform,
            configurable: false,
            receive: false,
            send: false,
            probe: false,
            listener: false,
            endpoint: None,
        }
    }

    pub fn in_build(mut self, arkret: bool) -> Self {
        if !arkret && self.platform == "arkret" {
            self = Self {
                configurable: true,
                ..Self::new("arkret")
            };
        }
        self
    }
}

macro_rules! platform {
    ($id:literal, webhook $(, $flag:ident)*) => {
        ChannelCapabilities { endpoint: Some(concat!("/webhooks/", $id)), receive:true, $($flag:true,)* ..ChannelCapabilities::new($id) }
    };
    ($id:literal $(, $flag:ident)*) => {
        ChannelCapabilities { $($flag:true,)* ..ChannelCapabilities::new($id) }
    };
}

pub const CHANNEL_CATALOG: &[ChannelCapabilities] = &[
    platform!("discord", webhook, configurable, send, listener),
    platform!("dingtalk", webhook, configurable, send, listener),
    platform!("telegram", webhook, configurable, send, listener),
    platform!("slack", webhook, configurable, send),
    platform!("msteams", webhook, send),
    platform!("webhook", webhook, configurable),
    platform!("matrix", webhook, configurable, send, listener, probe),
    ChannelCapabilities {
        endpoint: Some("/_arkret/edge/applets/transactions"),
        ..platform!("arkret", configurable, receive, send, listener, probe)
    },
    platform!("mattermost", webhook, configurable, send),
    platform!("googlechat", webhook, configurable, send),
    platform!("line", webhook, configurable, send),
    platform!("qq", webhook, configurable, send),
    platform!("wechat", webhook, configurable, send),
    platform!("feishu", webhook, configurable, send, listener),
    platform!("irc", webhook, configurable, send),
    platform!("whatsapp", webhook, configurable, send),
    platform!("signal", webhook, configurable),
    platform!("zalo", webhook, configurable, send),
    platform!("nostr", configurable),
    platform!("imessage", configurable),
    platform!("nextcloud", configurable),
    platform!("twitch", configurable),
    platform!("tlon", configurable),
];

pub fn channel_capabilities(platform: &str) -> Option<ChannelCapabilities> {
    CHANNEL_CATALOG
        .iter()
        .find(|entry| entry.platform == platform)
        .copied()
}

/// The unfiltered status response. The two maps have different keys and denominators.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct ChannelsStatusSnapshot {
    #[serde(default)]
    pub channels: HashMap<String, ChannelStatusSnapshot>,
    #[serde(default)]
    pub instances: HashMap<String, ChannelStatusSnapshot>,
}

/// Common projection of a platform or instance. Platform-specific details remain
/// available in the single-channel response.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct ChannelStatusSnapshot {
    pub configured: bool,
    pub running: bool,
    pub connected: bool,
    pub last_error: Option<String>,
    pub runtime_capability: Option<String>,
    pub recovery_phase: Option<String>,
    pub health_state: Option<String>,
    pub last_message_time: Option<u64>,
    pub last_event_time: Option<u64>,
    pub connection_uptime_ms: Option<u64>,
    pub error_rate: Option<f64>,
    pub messages_total: Option<u64>,
    pub messages_failed: Option<u64>,
}

impl ChannelStatusSnapshot {
    pub fn error(&self) -> Option<&str> {
        self.last_error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    pub fn needs_attention(&self) -> bool {
        self.error().is_some()
            || matches!(
                self.recovery_phase.as_deref(),
                Some("failed" | "retrying" | "migration_required" | "unsupported_runtime")
            )
            || self.health_state.as_deref() == Some("degraded")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelHealthCounts {
    pub connected: usize,
    pub running: usize,
    pub disconnected: usize,
    pub errors: usize,
}

impl ChannelsStatusSnapshot {
    /// Count saved instances only. An empty map means zero saved instances.
    pub fn instance_health(&self) -> ChannelHealthCounts {
        let mut counts = ChannelHealthCounts::default();
        for status in self.instances.values() {
            if status.running && status.connected {
                counts.connected += 1;
            } else if status.running {
                counts.running += 1;
            } else if status.configured {
                counts.disconnected += 1;
            }
            counts.errors += usize::from(status.error().is_some());
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ChannelsStatusSnapshot, channel_config_key_is_sensitive};

    #[test]
    fn catalog_has_unique_ids_and_explicit_ingress() {
        let mut ids = std::collections::HashSet::new();
        for spec in super::CHANNEL_CATALOG {
            assert!(ids.insert(spec.platform));
            assert!(spec.endpoint.is_none() || spec.receive);
        }
        let whatsapp = super::channel_capabilities("whatsapp").unwrap();
        assert_eq!(whatsapp.endpoint, Some("/webhooks/whatsapp"));
        assert!(whatsapp.configurable && whatsapp.send && !whatsapp.listener && !whatsapp.probe);
        let disabled = super::channel_capabilities("arkret")
            .unwrap()
            .in_build(false);
        assert!(disabled.endpoint.is_none() && !disabled.receive && !disabled.send);
    }

    #[test]
    fn channel_secret_schema_covers_conventional_and_explicit_keys() {
        for key in [
            "bot_token",
            "accessToken",
            "signing-secret",
            "app.password",
            "private_key",
            "signing_key_seed_hex",
            "webhook_url",
            "keyRef",
            "access_code",
            "managed_actor_authoring",
            "key_encryption_key_hex",
        ] {
            assert!(channel_config_key_is_sensitive(key), "{key}");
        }
        for key in ["public_key", "app_id", "homeserver", "channel_name"] {
            assert!(!channel_config_key_is_sensitive(key), "{key}");
        }
    }

    #[test]
    fn instance_counts_never_include_platforms_or_blank_errors() {
        let mut snapshot: ChannelsStatusSnapshot = serde_json::from_value(json!({
            "channels":{"discord":{"running":true,"last_error":"platform only"}}
        }))
        .unwrap();
        assert_eq!(
            snapshot.instance_health(),
            super::ChannelHealthCounts::default()
        );
        snapshot.instances = serde_json::from_value(json!({
            "discord-a":{"running":true,"connected":true,"last_error":"   "},
            "matrix-b":{"configured":true,"last_error":"lost connection"},
            "arkret-c":{"running":true,"last_error":null,"recovery_phase":"retrying"}
        }))
        .unwrap();
        assert_eq!(
            snapshot.instance_health(),
            super::ChannelHealthCounts {
                connected: 1,
                running: 1,
                disconnected: 1,
                errors: 1
            }
        );
        assert!(snapshot.instances["arkret-c"].needs_attention());
        assert!(!snapshot.instances["discord-a"].needs_attention());
        let wire = serde_json::to_value(&snapshot).unwrap();
        assert!(wire["instances"]["matrix-b"].get("lastError").is_none());
        assert_eq!(
            serde_json::from_value::<ChannelsStatusSnapshot>(wire).unwrap(),
            snapshot
        );
    }
}
