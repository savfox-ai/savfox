//! Channel configuration, runtime health and Arkret pairing in Glory + Sapid.
mod view;
use std::collections::HashMap;

use glory::prelude::{col, each, row, text, when};
use glory::{Cage, Scope, Widget};
use savfox_gateway_shared::CHANNEL_SECRET_REDACTION_PLACEHOLDER;
use savfox_utils::string::normalize_slug;
use serde_json::{Value, json};
pub(crate) use view::render;

use crate::api::ws::WsRpc;
use crate::ui::{self, AppContext};
fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().to_string() + chars.as_str(),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ChannelTypeInfo {
    id: String,
    name: String,
    description: String,
    config_fields: Vec<ConfigField>,
}

#[derive(Clone, Debug, PartialEq)]
struct ConfigField {
    key: String,
    label: String,
    field_type: FieldType,
    placeholder: String,
    secret: bool,
    required: bool,
    help: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavedChannelSummary {
    kind: String,
    id: String,
    name: String,
    enabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum FieldType {
    Text,
    Password,
    Number,
    Textarea,
    Toggle,
    Select(Vec<String>),
}

fn saved_channel_summaries(configs: Option<&Value>) -> Vec<SavedChannelSummary> {
    configs
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|config| {
            let kind = config
                .get("kind")
                .and_then(Value::as_str)
                .or_else(|| {
                    config
                        .get("id")
                        .and_then(Value::as_str)
                        .and_then(|raw| raw.split('-').next())
                })?
                .trim()
                .to_ascii_lowercase();
            let id = config
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_owned();
            let name = config
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(&id)
                .to_owned();
            let enabled = config
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some(SavedChannelSummary {
                kind,
                id,
                name,
                enabled,
            })
        })
        .collect()
}

fn next_available_channel_name(
    kind: &str,
    base_name: &str,
    configs: &[SavedChannelSummary],
) -> String {
    let id_is_available = |name: &str| {
        let candidate = compute_channel_id(name, kind);
        configs
            .iter()
            .all(|config| !config.id.eq_ignore_ascii_case(&candidate))
    };
    if id_is_available(base_name) {
        return base_name.to_owned();
    }
    for suffix in 2.. {
        let candidate = format!("{base_name} {suffix}");
        if id_is_available(&candidate) {
            return candidate;
        }
    }
    unreachable!("an unused channel name suffix must exist")
}

fn new_channel_form_values(
    channel_id: &str,
    fields: &[ConfigField],
    channel_name: String,
) -> std::collections::HashMap<String, String> {
    let mut values = default_channel_values(channel_id, fields);
    values.insert(channel_name_key(channel_id), channel_name);
    values
}

/// Cached channel metadata. The full set of channel descriptors is fully
/// `'static` (only `String` / `&'static str` fields), so we build it once via
/// `LazyLock` instead of rebuilding+cloning it on every render.
static CHANNEL_TYPES: std::sync::LazyLock<Vec<ChannelTypeInfo>> =
    std::sync::LazyLock::new(build_channel_types);

fn get_channel_types() -> &'static [ChannelTypeInfo] {
    &CHANNEL_TYPES
}

fn build_channel_types() -> Vec<ChannelTypeInfo> {
    let mut forms = vec![
        ChannelTypeInfo {
            id: "discord".into(),
            name: "Discord".into(),
            description: "Connect to Discord servers via bot token".into(),
            config_fields: vec![
                ConfigField {
                    key: "bot_token".into(),
                    label: "Bot Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Enter Discord bot token".into(),
                    secret: true,
                    required: true,
                    help: "Your bot's authentication token from the Discord Developer Portal",
                },
                ConfigField {
                    key: "application_id".into(),
                    label: "Application ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "Discord application ID".into(),
                    secret: false,
                    required: false,
                    help: "The application ID from your Discord Developer Portal app settings",
                },
                ConfigField {
                    key: "application_public_key".into(),
                    label: "Application Public Key".into(),
                    field_type: FieldType::Text,
                    placeholder: "Discord application public key".into(),
                    secret: false,
                    required: false,
                    help: "Used to verify incoming interaction webhooks from Discord",
                },
                ConfigField {
                    key: "guild_id".into(),
                    label: "Guild ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "Discord guild (server) ID".into(),
                    secret: false,
                    required: false,
                    help: "The server (guild) ID to restrict the bot to a single server",
                },
                ConfigField {
                    key: "mode".into(),
                    label: "Inbound Mode".into(),
                    field_type: FieldType::Select(vec!["stream".into(), "webhook".into()]),
                    placeholder: "stream".into(),
                    secret: false,
                    required: false,
                    help: "Stream opens a Discord Gateway connection for DMs and plain messages; webhook keeps slash-command interactions only",
                },
            ],
        },
        ChannelTypeInfo {
            id: "telegram".into(),
            name: "Telegram".into(),
            description: "Connect via Telegram bot".into(),
            config_fields: vec![
                ConfigField {
                    key: "bot_token".into(),
                    label: "Bot Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Enter Telegram bot token from @BotFather".into(),
                    secret: true,
                    required: true,
                    help: "Your bot's authentication token from BotFather",
                },
                ConfigField {
                    key: "webhook_url".into(),
                    label: "Webhook URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://your-domain.com/webhooks/telegram".into(),
                    secret: false,
                    required: false,
                    help: "The URL where Telegram will send updates; leave empty to use polling",
                },
                ConfigField {
                    key: "polling".into(),
                    label: "Use Polling".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Use long-polling instead of webhooks to receive updates",
                },
            ],
        },
        ChannelTypeInfo {
            id: "slack".into(),
            name: "Slack".into(),
            description: "Connect to Slack workspaces via Socket Mode".into(),
            config_fields: vec![
                ConfigField {
                    key: "bot_token".into(),
                    label: "Bot Token (xoxb-)".into(),
                    field_type: FieldType::Password,
                    placeholder: "xoxb-...".into(),
                    secret: true,
                    required: true,
                    help: "Bot user OAuth token starting with xoxb- from your Slack app",
                },
                ConfigField {
                    key: "signing_secret".into(),
                    label: "Signing Secret".into(),
                    field_type: FieldType::Password,
                    placeholder: "Slack signing secret".into(),
                    secret: true,
                    required: true,
                    help: "Used to verify that requests come from Slack",
                },
                ConfigField {
                    key: "app_id".into(),
                    label: "App ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "Slack app ID".into(),
                    secret: false,
                    required: false,
                    help: "Your Slack application ID from the app settings page",
                },
            ],
        },
        ChannelTypeInfo {
            id: "whatsapp".into(),
            name: "WhatsApp".into(),
            description: "Connect via WhatsApp Cloud API".into(),
            config_fields: vec![
                ConfigField {
                    key: "phone_number_id".into(),
                    label: "Phone Number ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "WhatsApp phone number ID".into(),
                    secret: false,
                    required: true,
                    help: "The phone number ID from Meta Business Suite for your WhatsApp number",
                },
                ConfigField {
                    key: "access_token".into(),
                    label: "Access Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "WhatsApp access token".into(),
                    secret: true,
                    required: true,
                    help: "Permanent access token from Meta for Developers dashboard",
                },
                ConfigField {
                    key: "verify_token".into(),
                    label: "Verify Token".into(),
                    field_type: FieldType::Text,
                    placeholder: "Webhook verification token".into(),
                    secret: false,
                    required: false,
                    help: "Custom string used to verify webhook setup with Meta",
                },
            ],
        },
        ChannelTypeInfo {
            id: "nostr".into(),
            name: "Nostr".into(),
            description: "Decentralized relay-based messaging".into(),
            config_fields: vec![
                ConfigField {
                    key: "public_key".into(),
                    label: "Public Key".into(),
                    field_type: FieldType::Text,
                    placeholder: "npub... or hex".into(),
                    secret: false,
                    required: false,
                    help: "Your Nostr public key in npub or hex format",
                },
                ConfigField {
                    key: "private_key".into(),
                    label: "Private Key".into(),
                    field_type: FieldType::Password,
                    placeholder: "nsec... or hex".into(),
                    secret: true,
                    required: true,
                    help: "Your Nostr private key in nsec or hex format for signing events",
                },
                ConfigField {
                    key: "relay_urls".into(),
                    label: "Relay URLs".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "wss://relay.damus.io\nwss://nos.lol".into(),
                    secret: false,
                    required: true,
                    help: "WebSocket relay URLs to connect to, one per line",
                },
            ],
        },
        ChannelTypeInfo {
            id: "signal".into(),
            name: "Signal".into(),
            description: "Connect via Signal CLI".into(),
            config_fields: vec![
                ConfigField {
                    key: "phone_number".into(),
                    label: "Phone Number".into(),
                    field_type: FieldType::Text,
                    placeholder: "+1234567890".into(),
                    secret: false,
                    required: true,
                    help: "The phone number registered with Signal in E.164 format",
                },
                ConfigField {
                    key: "device_name".into(),
                    label: "Device Name".into(),
                    field_type: FieldType::Text,
                    placeholder: "savfox-signal".into(),
                    secret: false,
                    required: false,
                    help: "Friendly name for this linked device shown in Signal settings",
                },
            ],
        },
        ChannelTypeInfo {
            id: "imessage".into(),
            name: "iMessage".into(),
            description: "Connect via BlueBubbles server".into(),
            config_fields: vec![
                ConfigField {
                    key: "server_url".into(),
                    label: "BlueBubbles Server URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "http://localhost:1234".into(),
                    secret: false,
                    required: true,
                    help: "The URL of your running BlueBubbles server instance",
                },
                ConfigField {
                    key: "password".into(),
                    label: "Password".into(),
                    field_type: FieldType::Password,
                    placeholder: "BlueBubbles server password".into(),
                    secret: true,
                    required: true,
                    help: "BlueBubbles server password for API authentication",
                },
            ],
        },
        ChannelTypeInfo {
            id: "matrix".into(),
            name: "Matrix".into(),
            description: "Connect a Matrix user or appservice bridge".into(),
            config_fields: vec![
                ConfigField {
                    key: "mode".into(),
                    label: "Mode".into(),
                    field_type: FieldType::Select(vec!["user".into(), "appservice".into()]),
                    placeholder: "user".into(),
                    secret: false,
                    required: true,
                    help: "User mode logs in as a bot account; appservice mode registers a bridge",
                },
                ConfigField {
                    key: "homeserver".into(),
                    label: "Homeserver URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://matrix.org".into(),
                    secret: false,
                    required: true,
                    help: "The base URL of your Matrix homeserver",
                },
                ConfigField {
                    key: "userId".into(),
                    label: "User ID (optional with token)".into(),
                    field_type: FieldType::Text,
                    placeholder: "@bot:matrix.org".into(),
                    secret: false,
                    required: false,
                    help: "Matrix user ID; auto-detected when using an access token",
                },
                ConfigField {
                    key: "accessToken".into(),
                    label: "Access Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "syt_... (user ID fetched automatically)".into(),
                    secret: true,
                    required: false,
                    help: "Matrix access token for authentication (alternative to password)",
                },
                ConfigField {
                    key: "password".into(),
                    label: "Password (alternative to token)".into(),
                    field_type: FieldType::Password,
                    placeholder: "Bot account password".into(),
                    secret: true,
                    required: false,
                    help: "Bot account password used when no access token is provided",
                },
                ConfigField {
                    key: "deviceName".into(),
                    label: "Device Name".into(),
                    field_type: FieldType::Text,
                    placeholder: "Savfox Gateway".into(),
                    secret: false,
                    required: false,
                    help: "Friendly device name shown in Matrix session list",
                },
                ConfigField {
                    key: "encryption".into(),
                    label: "Enable E2EE".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Enable end-to-end encryption for messages",
                },
                ConfigField {
                    key: "dmPolicy".into(),
                    label: "DM Policy".into(),
                    field_type: FieldType::Select(vec![
                        "pairing".into(),
                        "allowlist".into(),
                        "open".into(),
                        "disabled".into(),
                    ]),
                    placeholder: "pairing".into(),
                    secret: false,
                    required: false,
                    help: "Controls who can initiate direct messages with the bot",
                },
                ConfigField {
                    key: "dmAllowFrom".into(),
                    label: "DM Allow From (comma-separated)".into(),
                    field_type: FieldType::Text,
                    placeholder: "@user:server.org, @admin:example.com".into(),
                    secret: false,
                    required: false,
                    help: "Matrix user IDs allowed to DM the bot when using allowlist policy",
                },
                ConfigField {
                    key: "groupPolicy".into(),
                    label: "Group Policy".into(),
                    field_type: FieldType::Select(vec![
                        "allowlist".into(),
                        "open".into(),
                        "disabled".into(),
                    ]),
                    placeholder: "allowlist".into(),
                    secret: false,
                    required: false,
                    help: "Controls which rooms the bot responds in",
                },
                ConfigField {
                    key: "groups".into(),
                    label: "Allowed Rooms (comma-separated)".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "!roomId:server.org\n#alias:server.org".into(),
                    secret: false,
                    required: false,
                    help: "Room IDs or aliases the bot is allowed to join and respond in",
                },
                ConfigField {
                    key: "autoJoin".into(),
                    label: "Invite Join Strategy".into(),
                    field_type: FieldType::Select(vec![
                        "off".into(),
                        "allowlist".into(),
                        "always".into(),
                    ]),
                    placeholder: "off".into(),
                    secret: false,
                    required: false,
                    help: "Controls whether Matrix room invites are queued for review, joined by allowlist, or always joined",
                },
                ConfigField {
                    key: "autoJoinAllowlist".into(),
                    label: "Invite Allowlist".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "!roomId:server.org\n#alias:server.org\n*".into(),
                    secret: false,
                    required: false,
                    help: "Room IDs, aliases, or * allowed for automatic invite joining when strategy is allowlist",
                },
                ConfigField {
                    key: "allowedSenders".into(),
                    label: "Allowed Senders".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "@user:server.org\n@admin:example.com".into(),
                    secret: false,
                    required: false,
                    help: "Optional Matrix user IDs allowed to trigger the bot; leave empty to allow all senders",
                },
                ConfigField {
                    key: "serverName".into(),
                    label: "Server Name".into(),
                    field_type: FieldType::Text,
                    placeholder: "matrix.example.com".into(),
                    secret: false,
                    required: false,
                    help: "Server name used in appservice registration for namespace regex",
                },
                ConfigField {
                    key: "publicUrl".into(),
                    label: "Public Base URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://gateway.example.com".into(),
                    secret: false,
                    required: false,
                    help: "Public URL the homeserver uses to reach this appservice",
                },
                ConfigField {
                    key: "appserviceId".into(),
                    label: "Appservice ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "savfox-matrix".into(),
                    secret: false,
                    required: false,
                    help: "Unique identifier for this appservice in the homeserver config",
                },
                ConfigField {
                    key: "appserviceToken".into(),
                    label: "Appservice Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Matrix appservice AS token".into(),
                    secret: true,
                    required: false,
                    help: "Token the appservice uses to authenticate to the homeserver",
                },
                ConfigField {
                    key: "homeserverToken".into(),
                    label: "Homeserver Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Matrix appservice HS token".into(),
                    secret: true,
                    required: false,
                    help: "Token the homeserver uses to authenticate to the appservice",
                },
                ConfigField {
                    key: "senderLocalpart".into(),
                    label: "Sender Localpart".into(),
                    field_type: FieldType::Text,
                    placeholder: "savfox".into(),
                    secret: false,
                    required: false,
                    help: "Local part of the appservice bot user (e.g. savfox in @savfox:server)",
                },
                ConfigField {
                    key: "userPrefix".into(),
                    label: "Virtual User Prefix".into(),
                    field_type: FieldType::Text,
                    placeholder: "_savfox_".into(),
                    secret: false,
                    required: false,
                    help: "Prefix for virtual user IDs managed by the appservice",
                },
                ConfigField {
                    key: "aliasPrefix".into(),
                    label: "Room Alias Prefix".into(),
                    field_type: FieldType::Text,
                    placeholder: "_savfox_".into(),
                    secret: false,
                    required: false,
                    help: "Prefix for room aliases managed by the appservice",
                },
            ],
        },
        ChannelTypeInfo {
            id: "arkret".into(),
            name: "Arkret".into(),
            description: "Connect an Arkret AI agent or registered applet".into(),
            config_fields: vec![
                ConfigField {
                    key: "mode".into(),
                    label: "Connection Type".into(),
                    field_type: FieldType::Select(vec!["agent".into(), "applet".into()]),
                    placeholder: "agent".into(),
                    secret: false,
                    required: true,
                    help: "Agent consumes a local 0940 AgentRuntimeEnrollmentPackage and verifies runtime-self. Applet exposes Savfox as a registered Arkret Applet endpoint.",
                },
                ConfigField {
                    key: "baseUrl".into(),
                    label: "Arkret Base URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://arkret.example.org".into(),
                    secret: false,
                    required: true,
                    help: "Arkret server URL for Agent or Applet mode.",
                },
                ConfigField {
                    key: "serviceId".into(),
                    label: "Arkret Service Core ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:did_core:web:arkret.example.org".into(),
                    secret: false,
                    required: false,
                    help: "Arkret Station DidCoreId used as the agentAccountId.station_id and agent_key_proof audience.",
                },
                ConfigField {
                    key: "agentId".into(),
                    label: "Agent Core ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:did_core:web:agent.example".into(),
                    secret: false,
                    required: false,
                    help: "Stable DidCoreId of the Agent principal.",
                },
                ConfigField {
                    key: "principalControlRealmId".into(),
                    label: "Principal Control Realm ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:realm:01904100-0000-7000-8000-000000000001".into(),
                    secret: false,
                    required: false,
                    help: "Control realm of the Agent principal bound into AgentRuntimeEnrollmentPackage.",
                },
                ConfigField {
                    key: "deviceId".into(),
                    label: "Device ID (internal)".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:device:...".into(),
                    secret: false,
                    required: false,
                    help: "Internal Arkret runtime device id. Savfox derives this automatically.",
                },
                ConfigField {
                    key: "advanced".into(),
                    label: "Advanced settings".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Show low-level Arkret scope, signing, and applet runtime fields.",
                },
                ConfigField {
                    key: "deliveryMode".into(),
                    label: "Delivery mode".into(),
                    field_type: FieldType::Select(vec![
                        "interactive_chat".into(),
                        "task_delivery".into(),
                    ]),
                    placeholder: "interactive_chat".into(),
                    secret: false,
                    required: false,
                    help: "Interactive chat sends every assistant reply and is the default. Select task delivery to publish only explicit checkpoints.",
                },
                ConfigField {
                    key: "appletId".into(),
                    label: "Applet ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:applet:...".into(),
                    secret: false,
                    required: true,
                    help: "Registered Arkret applet identifier.",
                },
                ConfigField {
                    key: "controllerAccountId".into(),
                    label: "Controller Account ID".into(),
                    field_type: FieldType::Textarea,
                    placeholder: r#"{"principal_id":"ak:did_core:webvh:zControllerScid","station_id":"ak:did_core:web:station.example"}"#.into(),
                    secret: false,
                    required: true,
                    help: "Agent mode: exact principal-plus-Station AccountId of the controller that owns this Agent. Sidecar authority checks compare the complete account identity.",
                },
                ConfigField {
                    key: "controllerPrincipalId".into(),
                    label: "Controller Principal ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:did_core:webvh:zControllerScid".into(),
                    secret: false,
                    required: true,
                    help: "Applet mode: stable principal identity core that owns or signs the applet registration. It must not be the applet service identity.",
                },
                ConfigField {
                    key: "service_did".into(), label: "Applet Service DID".into(),
                    field_type: FieldType::Text, placeholder: r#"did:webvh:zServiceScid:service.example"#.into(),
                    secret: false, required: true, help: "Resolvable DID for the registered Applet service identity.",
                },
                ConfigField {
                    key: "trust_domain".into(), label: "Trust Domain".into(),
                    field_type: FieldType::Text, placeholder: r#"ak:trust_domain:example.net"#.into(),
                    secret: false, required: true, help: "Trust domain from the installed Applet configuration.",
                },
                ConfigField {
                    key: "managed_actor_authoring".into(), label: "Managed Actor Custody".into(),
                    field_type: FieldType::Textarea, placeholder: r#"{"key_encryption_key_hex":"..."}"#.into(),
                    secret: true, required: true, help: "Provide a separate 32-byte hexadecimal custody key and optional Realm Device settings.",
                },
                ConfigField {
                    key: "arkretServerUrl".into(),
                    label: "Arkret Server URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://arkret.example.org".into(),
                    secret: false,
                    required: false,
                    help: "Arkret server used by the applet for outbound event submission.",
                },
                ConfigField {
                    key: "arkretServerDid".into(),
                    label: "Arkret Server DID".into(),
                    field_type: FieldType::Text,
                    placeholder: "did:webvh:arkret.example.org".into(),
                    secret: false,
                    required: false,
                    help: "Trusted Arkret server DID for applet outbound authentication and HTTP Message Signature verification.",
                },
                ConfigField {
                    key: "protocols".into(),
                    label: "Applet Protocols".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "slack\ndiscord".into(),
                    secret: false,
                    required: false,
                    help: "External protocols bridged by this applet, one per line or comma-separated.",
                },
                ConfigField {
                    key: "namespaceRealms".into(),
                    label: "Realm Namespaces".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "slack:team:*:channel:*".into(),
                    secret: false,
                    required: false,
                    help: "Applet realm namespace patterns. Saved as Arkret namespaces.realms[].",
                },
                ConfigField {
                    key: "namespaceHandles".into(),
                    label: "Handle Namespaces".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "slack.example/*".into(),
                    secret: false,
                    required: false,
                    help: "Applet third-party handle namespace patterns. Saved as Arkret namespaces.handles[].",
                },
                ConfigField {
                    key: "requestedScopes".into(),
                    label: "Requested Scopes".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "ak.message.create\nck.flow.create".into(),
                    secret: false,
                    required: false,
                    help: "Requested applet scopes, one per line or comma-separated",
                },
                ConfigField {
                    key: "receiveEvents".into(),
                    label: "Receive Events".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Allow Arkret to push event transactions to this applet",
                },
                ConfigField {
                    key: "receiveEphemeral".into(),
                    label: "Receive Ephemeral".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Allow ephemeral Arkret events such as typing/presence",
                },
                ConfigField {
                    key: "rateLimited".into(),
                    label: "Allow Rate Limiting".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Permit the Arkret server to rate-limit applet transaction pushes",
                },
                ConfigField {
                    key: "authorizationGrantId".into(),
                    label: "Authorization Grant ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:event:...".into(),
                    secret: false,
                    required: false,
                    help: "Optional capability grant event id attached to outbound applet events",
                },
                ConfigField {
                    key: "registrationEpoch".into(),
                    label: "Registration Epoch".into(),
                    field_type: FieldType::Text,
                    placeholder: "sha256:<hex>".into(),
                    secret: false,
                    required: false,
                    help: "Operator supplied registration evidence hash",
                },
                ConfigField {
                    key: "trustedVerificationMethods".into(),
                    label: "Trusted Verification Methods JSON".into(),
                    field_type: FieldType::Textarea,
                    placeholder: r#"[{"verificationMethod":"did:webvh:arkret.example.org#key-1","publicKeyMultibase":"z..."}]"#.into(),
                    secret: false,
                    required: false,
                    help: "Optional array of Arkret server HTTP Message Signature public keys",
                },
                ConfigField {
                    key: "verificationMethod".into(),
                    label: "Runtime key DID URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "did:key:z6Mk…#runtime-1".into(),
                    secret: false,
                    required: false,
                    help: "Use the complete did:key URL from the approved connection. The runtime fragment must differ from the birth key.",
                },
                ConfigField {
                    key: "authorizedEventRef".into(),
                    label: "Authorization event (internal)".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:event:...".into(),
                    secret: false,
                    required: false,
                    help: "ak.agent.key.authorize event reference produced after controller approval.",
                },
                ConfigField {
                    key: "runtimeKeyRequest".into(),
                    label: "Request approval".into(),
                    field_type: FieldType::Textarea,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Savfox generates the local runtime key when needed and builds the internal approval payload for Inkson.",
                },
                ConfigField {
                    key: "runtimeTarget".into(),
                    label: "Trusted Agent target".into(),
                    field_type: FieldType::Textarea,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Paste the five-field provision receipt from the controller after independently selecting the Station URL and service ID.",
                },
                ConfigField {
                    key: "authBaseUrl".into(),
                    label: "Account Authority deployment URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://auth.example.org/tenant/".into(),
                    secret: false,
                    required: false,
                    help: "The Account Authority base from the accepted target, including its deployment path.",
                },
                ConfigField {
                    key: "authorityCommitId".into(),
                    label: "Authorization Commit".into(),
                    field_type: FieldType::Text,
                    placeholder: "ak:stream_commit:...".into(),
                    secret: false,
                    required: false,
                    help: "The Commit covering the approved authorization Event.",
                },
                ConfigField {
                    key: "authorizationResult".into(),
                    label: "Approved connection".into(),
                    field_type: FieldType::Textarea,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Paste the eight-field connection from the controller. It must exactly match the previously selected target.",
                },
                ConfigField {
                    key: "unbind".into(),
                    label: "Bound agent".into(),
                    field_type: FieldType::Textarea,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "A runtime binds exactly one Agent. Unbind clears the local binding and runtime state. Replace or deactivate the old Agent runtime authorization at its controller to fence the old KeyPackage pool.",
                },
                ConfigField {
                    key: "grantEventPath".into(),
                    label: "Grant Event Path".into(),
                    field_type: FieldType::Text,
                    placeholder: "C:\\secrets\\arkret-grant.json".into(),
                    secret: false,
                    required: false,
                    help: "Path to a pre-signed ak.capability.grant Event JSON",
                },
                ConfigField {
                    key: "keyRef".into(),
                    label: "Local Runtime Key".into(),
                    field_type: FieldType::Textarea,
                    placeholder: r#"{"kind":"env","var":"SAVFOX_ARKRET_BOT_KEY"}"#.into(),
                    secret: true,
                    required: false,
                    help: "Advanced local runtime key reference. By default Savfox generates a local file key automatically.",
                },
            ],
        },
        ChannelTypeInfo {
            id: "mattermost".into(),
            name: "Mattermost".into(),
            description: "Connect to Mattermost servers".into(),
            config_fields: vec![
                ConfigField {
                    key: "server_url".into(),
                    label: "Server URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://mattermost.example.com".into(),
                    secret: false,
                    required: true,
                    help: "The base URL of your Mattermost server",
                },
                ConfigField {
                    key: "bot_token".into(),
                    label: "Bot Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Mattermost bot token".into(),
                    secret: true,
                    required: true,
                    help: "Bot account token from Mattermost integrations settings",
                },
                ConfigField {
                    key: "team_name".into(),
                    label: "Team Name".into(),
                    field_type: FieldType::Text,
                    placeholder: "my-team".into(),
                    secret: false,
                    required: false,
                    help: "The team slug to restrict the bot to a specific team",
                },
            ],
        },
        ChannelTypeInfo {
            id: "googlechat".into(),
            name: "Google Chat".into(),
            description: "Connect to Google Chat via incoming webhook".into(),
            config_fields: vec![
                ConfigField {
                    key: "webhook_url".into(),
                    label: "Webhook URL".into(),
                    field_type: FieldType::Password,
                    placeholder: "https://chat.googleapis.com/v1/spaces/...".into(),
                    secret: true,
                    required: true,
                    help: "Incoming webhook URL used to post Savfox replies back to Google Chat",
                },
                ConfigField {
                    key: "space_id".into(),
                    label: "Space ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "spaces/AAAA...".into(),
                    secret: false,
                    required: false,
                    help: "Optional inbound space filter; if set, only this space is accepted",
                },
                ConfigField {
                    key: "verification_token".into(),
                    label: "Verification Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Optional shared token".into(),
                    secret: true,
                    required: false,
                    help: "Optional token checked against the webhook request for extra protection",
                },
            ],
        },
        ChannelTypeInfo {
            id: "irc".into(),
            name: "IRC".into(),
            description: "Connect to IRC networks".into(),
            config_fields: vec![
                ConfigField {
                    key: "server".into(),
                    label: "Server".into(),
                    field_type: FieldType::Text,
                    placeholder: "irc.libera.chat".into(),
                    secret: false,
                    required: true,
                    help: "IRC server hostname to connect to",
                },
                ConfigField {
                    key: "port".into(),
                    label: "Port".into(),
                    field_type: FieldType::Number,
                    placeholder: "6667".into(),
                    secret: false,
                    required: false,
                    help: "Server port (6667 for plain, 6697 for TLS)",
                },
                ConfigField {
                    key: "nick".into(),
                    label: "Nickname".into(),
                    field_type: FieldType::Text,
                    placeholder: "MyBot".into(),
                    secret: false,
                    required: true,
                    help: "The IRC nickname the bot will use",
                },
                ConfigField {
                    key: "channel".into(),
                    label: "Channel".into(),
                    field_type: FieldType::Text,
                    placeholder: "#channel".into(),
                    secret: false,
                    required: true,
                    help: "The IRC channel to join, including the # prefix",
                },
                ConfigField {
                    key: "use_tls".into(),
                    label: "Use TLS".into(),
                    field_type: FieldType::Toggle,
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "Enable TLS/SSL encryption for the IRC connection",
                },
            ],
        },
        ChannelTypeInfo {
            id: "line".into(),
            name: "LINE".into(),
            description: "Connect to LINE messaging".into(),
            config_fields: vec![
                ConfigField {
                    key: "channel_access_token".into(),
                    label: "Channel Access Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "LINE channel access token".into(),
                    secret: true,
                    required: true,
                    help: "Long-lived channel access token from the LINE Developers console",
                },
                ConfigField {
                    key: "channel_secret".into(),
                    label: "Channel Secret".into(),
                    field_type: FieldType::Password,
                    placeholder: "LINE channel secret".into(),
                    secret: true,
                    required: true,
                    help: "Channel secret used to verify webhook signatures",
                },
            ],
        },
        ChannelTypeInfo {
            id: "qq".into(),
            name: "QQ".into(),
            description: "Connect QQ through a webhook bridge".into(),
            config_fields: vec![
                ConfigField {
                    key: "webhook_url".into(),
                    label: "Bridge Webhook URL".into(),
                    field_type: FieldType::Password,
                    placeholder: "https://bridge.example.com/qq/send".into(),
                    secret: true,
                    required: true,
                    help: "Bridge endpoint Savfox uses to send QQ replies",
                },
                ConfigField {
                    key: "verify_token".into(),
                    label: "Verify Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Optional shared token".into(),
                    secret: true,
                    required: false,
                    help: "Optional token required on inbound webhook requests from your QQ bridge",
                },
            ],
        },
        ChannelTypeInfo {
            id: "wechat".into(),
            name: "WeChat".into(),
            description: "Connect WeChat through a webhook bridge".into(),
            config_fields: vec![
                ConfigField {
                    key: "webhook_url".into(),
                    label: "Bridge Webhook URL".into(),
                    field_type: FieldType::Password,
                    placeholder: "https://bridge.example.com/wechat/send".into(),
                    secret: true,
                    required: true,
                    help: "Bridge endpoint Savfox uses to send WeChat replies",
                },
                ConfigField {
                    key: "verify_token".into(),
                    label: "Verify Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Optional shared token".into(),
                    secret: true,
                    required: false,
                    help: "Optional token required on inbound webhook requests from your WeChat bridge",
                },
            ],
        },
        ChannelTypeInfo {
            id: "webhook".into(),
            name: "Generic Webhook".into(),
            description: "Send/receive messages via HTTP webhook".into(),
            config_fields: vec![
                ConfigField {
                    key: "url".into(),
                    label: "URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://example.com/webhook".into(),
                    secret: false,
                    required: true,
                    help: "The URL where the platform will send events",
                },
                ConfigField {
                    key: "secret".into(),
                    label: "Secret".into(),
                    field_type: FieldType::Password,
                    placeholder: "Optional secret for verification".into(),
                    secret: true,
                    required: false,
                    help: "Shared secret used to sign and verify webhook payloads",
                },
                ConfigField {
                    key: "method".into(),
                    label: "Method".into(),
                    field_type: FieldType::Select(vec!["POST".into(), "GET".into()]),
                    placeholder: String::new(),
                    secret: false,
                    required: false,
                    help: "HTTP method used when sending outbound webhook requests",
                },
            ],
        },
        ChannelTypeInfo {
            id: "feishu".into(),
            name: "Feishu/Lark".into(),
            description: "Connect to Feishu or Lark".into(),
            config_fields: vec![
                ConfigField {
                    key: "app_id".into(),
                    label: "App ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "Feishu app ID".into(),
                    secret: false,
                    required: true,
                    help: "Application ID from the Feishu/Lark developer console",
                },
                ConfigField {
                    key: "app_secret".into(),
                    label: "App Secret".into(),
                    field_type: FieldType::Password,
                    placeholder: "Feishu app secret".into(),
                    secret: true,
                    required: true,
                    help: "Application secret for authenticating API requests",
                },
            ],
        },
        ChannelTypeInfo {
            id: "zalo".into(),
            name: "Zalo".into(),
            description: "Connect to Zalo OA via webhook and customer service API".into(),
            config_fields: vec![
                ConfigField {
                    key: "app_id".into(),
                    label: "App ID".into(),
                    field_type: FieldType::Text,
                    placeholder: "Zalo OA app ID".into(),
                    secret: false,
                    required: true,
                    help: "Application ID from your Zalo OA developer account",
                },
                ConfigField {
                    key: "app_secret".into(),
                    label: "App Secret".into(),
                    field_type: FieldType::Password,
                    placeholder: "Zalo OA app secret".into(),
                    secret: true,
                    required: true,
                    help: "Application secret for authenticating Zalo API requests",
                },
                ConfigField {
                    key: "access_token".into(),
                    label: "Access Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "Zalo OA access token".into(),
                    secret: true,
                    required: true,
                    help: "OA access token for sending messages via the Zalo API",
                },
                ConfigField {
                    key: "webhook_verify_token".into(),
                    label: "Verify Token".into(),
                    field_type: FieldType::Text,
                    placeholder: "Optional webhook verify token".into(),
                    secret: false,
                    required: false,
                    help: "Custom token used to verify incoming webhook requests from Zalo",
                },
            ],
        },
        ChannelTypeInfo {
            id: "dingtalk".into(),
            name: "DingTalk".into(),
            description: "Connect to DingTalk custom robot/webhook".into(),
            config_fields: vec![
                ConfigField {
                    key: "webhook_url".into(),
                    label: "Webhook URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://oapi.dingtalk.com/robot/send?access_token=...".into(),
                    secret: false,
                    required: true,
                    help: "The DingTalk custom robot webhook URL including access token",
                },
                ConfigField {
                    key: "access_token".into(),
                    label: "Access Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "DingTalk robot access token".into(),
                    secret: true,
                    required: true,
                    help: "Robot access token from the DingTalk custom robot settings",
                },
                ConfigField {
                    key: "secret".into(),
                    label: "Sign Secret".into(),
                    field_type: FieldType::Password,
                    placeholder: "Optional DingTalk webhook sign secret".into(),
                    secret: true,
                    required: false,
                    help: "Signing secret for additional webhook security verification",
                },
            ],
        },
        ChannelTypeInfo {
            id: "nextcloud".into(),
            name: "NextCloud Talk".into(),
            description: "Connect to NextCloud Talk rooms via the OCS API".into(),
            config_fields: vec![
                ConfigField {
                    key: "server_url".into(),
                    label: "Server URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "https://cloud.example.com".into(),
                    secret: false,
                    required: true,
                    help: "The base URL of your NextCloud instance",
                },
                ConfigField {
                    key: "username".into(),
                    label: "Username".into(),
                    field_type: FieldType::Text,
                    placeholder: "NextCloud username".into(),
                    secret: false,
                    required: true,
                    help: "NextCloud user account used to access Talk rooms",
                },
                ConfigField {
                    key: "password".into(),
                    label: "App Password".into(),
                    field_type: FieldType::Password,
                    placeholder: "NextCloud app password".into(),
                    secret: true,
                    required: true,
                    help: "App password generated in NextCloud security settings",
                },
                ConfigField {
                    key: "rooms".into(),
                    label: "Rooms".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "room-token-1\nroom-token-2".into(),
                    secret: false,
                    required: false,
                    help: "Talk room tokens to monitor, one per line",
                },
                ConfigField {
                    key: "poll_interval_secs".into(),
                    label: "Poll Interval (s)".into(),
                    field_type: FieldType::Number,
                    placeholder: "15".into(),
                    secret: false,
                    required: false,
                    help: "How often to poll for new messages in seconds",
                },
            ],
        },
        ChannelTypeInfo {
            id: "twitch".into(),
            name: "Twitch".into(),
            description: "Connect to Twitch chat via IRC/TMI".into(),
            config_fields: vec![
                ConfigField {
                    key: "bot_username".into(),
                    label: "Bot Username".into(),
                    field_type: FieldType::Text,
                    placeholder: "twitch_bot_name".into(),
                    secret: false,
                    required: true,
                    help: "Twitch username the bot will use to join chat",
                },
                ConfigField {
                    key: "oauth_token".into(),
                    label: "OAuth Token".into(),
                    field_type: FieldType::Password,
                    placeholder: "oauth:...".into(),
                    secret: true,
                    required: true,
                    help: "OAuth token starting with oauth: for Twitch IRC authentication",
                },
                ConfigField {
                    key: "channels".into(),
                    label: "Channels".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "channel_one\nchannel_two".into(),
                    secret: false,
                    required: true,
                    help: "Twitch channel names to join, one per line (without #)",
                },
                ConfigField {
                    key: "command_prefix".into(),
                    label: "Command Prefix".into(),
                    field_type: FieldType::Text,
                    placeholder: "!savfox".into(),
                    secret: false,
                    required: false,
                    help: "Prefix that triggers bot commands in chat messages",
                },
            ],
        },
        ChannelTypeInfo {
            id: "tlon".into(),
            name: "Tlon".into(),
            description: "Connect to an Urbit ship via Tlon / graph-store".into(),
            config_fields: vec![
                ConfigField {
                    key: "ship_url".into(),
                    label: "Ship URL".into(),
                    field_type: FieldType::Text,
                    placeholder: "http://localhost:8080".into(),
                    secret: false,
                    required: true,
                    help: "The HTTP URL of your running Urbit ship",
                },
                ConfigField {
                    key: "access_code".into(),
                    label: "Access Code".into(),
                    field_type: FieldType::Password,
                    placeholder: "Urbit +code output".into(),
                    secret: true,
                    required: true,
                    help: "Access code from running +code in your Urbit dojo",
                },
                ConfigField {
                    key: "ship_name".into(),
                    label: "Ship Name".into(),
                    field_type: FieldType::Text,
                    placeholder: "~zod".into(),
                    secret: false,
                    required: true,
                    help: "Your Urbit ship name including the ~ prefix",
                },
                ConfigField {
                    key: "channels".into(),
                    label: "Channels".into(),
                    field_type: FieldType::Textarea,
                    placeholder: "chat/~ship/group\nchat/~ship/another-group".into(),
                    secret: false,
                    required: false,
                    help: "Graph-store channel paths to monitor, one per line",
                },
            ],
        },
    ];
    forms.retain(|form| {
        savfox_gateway_shared::channel_capabilities(&form.id).is_some_and(|spec| spec.configurable)
    });
    forms
}

fn format_uptime_compact(ms: u64) -> String {
    let total_seconds = ms / 1000;
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3600;
    let minutes = (total_seconds % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

fn arkret_pairing_state_label(state: &str) -> String {
    match state {
        "paired" | "active" => "Paired".to_owned(),
        "pending_authorization" => "Pending authorization".to_owned(),
        "pending_runtime_key" => "Pending runtime key".to_owned(),
        other => other.to_owned(),
    }
}

fn arkret_runtime_phase_label(phase: &str) -> String {
    match phase {
        "scheduled" | "starting" => "Starting".to_owned(),
        "subscribing" => "Listening".to_owned(),
        "dispatching" => "Dispatching".to_owned(),
        "retry_wait" => "Retrying".to_owned(),
        "migration_required" => "Re-provision required".to_owned(),
        "stopped" => "Stopped".to_owned(),
        other => other.to_owned(),
    }
}

fn value_to_field_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(_) | Value::Object(_) => Some(value.to_string()),
    }
}

fn split_config_list(value: &str) -> Vec<String> {
    value
        .split([',', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

fn namespace_patterns_to_text(value: Option<&Value>) -> String {
    let Some(Value::Array(items)) = value else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(pattern) = item.as_str() {
                return Some(pattern.trim().to_owned());
            }
            item.as_object()
                .and_then(|obj| obj.get("pattern"))
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned)
        })
        .filter(|pattern| !pattern.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn namespace_patterns_from_text(value: &str, exclusive: bool) -> Vec<Value> {
    split_config_list(value)
        .into_iter()
        .map(|pattern| {
            json!({
                "pattern": pattern,
                "exclusive": exclusive,
            })
        })
        .collect()
}

fn parse_json_config_field(label: &str, value: &str) -> Result<Value, String> {
    serde_json::from_str::<Value>(value).map_err(|err| format!("{label} must be valid JSON: {err}"))
}

fn field_value_key(channel_id: &str, field_key: &str) -> String {
    format!("{channel_id}.{field_key}")
}

fn channel_name_key(channel_id: &str) -> String {
    format!("{channel_id}.__name")
}

fn arkret_pairing_state_key(channel_id: &str) -> String {
    format!("{channel_id}.__pairing_state")
}

fn saved_channel_id_key(channel_id: &str) -> String {
    format!("{channel_id}.__saved_channel_id")
}

fn saved_arkret_binding_key(channel_id: &str) -> String {
    format!("{channel_id}.__saved_arkret_binding")
}

fn arkret_unbind_confirmed(result: &Value) -> bool {
    result.get("unbound").and_then(Value::as_bool) == Some(true)
}

// The gateway verifies runtime_self. Bind its result to the still-selected
// connection and derive the local content address from the compact wire root.
fn arkret_runtime_signer_ref(payload: &Value, patch: &Value) -> Result<Value, String> {
    let signer: arkret_models_collaboration::agent_operations::KeyStateCurrentSignerEvidence =
        serde_json::from_value(payload["current_signer_evidence"].clone())
            .map_err(|error| format!("Invalid current signer evidence: {error}"))?;
    let root = signer.authenticated_signer_evidence;
    root.validate().map_err(|error| error.to_string())?;
    if payload["authorized_event_ref"] != patch["authorizedEventRef"]
        || payload["verification_method"] != patch["verificationMethod"]
        || json!(root.signer_kind) != "agent"
        || json!(root.subject_id) != patch["agentId"]
        || json!(root.verification_method) != patch["verificationMethod"]
        || json!(root.authority_commit_id) != patch["authorityCommitId"]
    {
        return Err("Runtime-self evidence does not match the approved connection".into());
    }
    root.signer_evidence_ref()
        .map(|reference| json!(reference))
        .map_err(|error| error.to_string())
}

fn remember_arkret_scope_candidate(
    channel_id: &str,
    patch: &Value,
    snapshot: &mut std::collections::HashMap<String, String>,
    values: &mut std::collections::HashMap<String, String>,
) -> Result<(), String> {
    let scope = patch
        .get("requestedScope")
        .ok_or_else(|| "Pairing candidate has no requestedScope".to_owned())?;
    let actions: Vec<String> = serde_json::from_value(scope.clone())
        .map_err(|_| "Pairing requestedScope must be a string array".to_owned())?;
    savfox_gateway_shared::arkret::validate_agent_runtime_scope(&actions)?;
    let key = field_value_key(channel_id, "requestedScope");
    for source in [&*snapshot, &*values] {
        if let Some(existing) = source.get(&key) {
            let existing: Value = serde_json::from_str(existing)
                .map_err(|_| "Pairing scope changed during request preparation".to_owned())?;
            if existing != *scope {
                return Err("Pairing scope changed during request preparation; retry with the exact candidate".to_owned());
            }
        }
    }
    // Keep the target that produced the local claim distinct from the
    // editable text fields and the later controller connection.
    let target_key = field_value_key(channel_id, "__enrollmentTarget");
    let target = json!([
        patch["baseUrl"],
        patch["authBaseUrl"],
        patch["serviceId"],
        patch["agentId"],
        patch["controllerAccountId"],
        patch["principalControlRealmId"],
        patch["runtimeTarget"],
        patch["keyRef"]
    ])
    .to_string();
    if snapshot
        .get(&target_key)
        .is_some_and(|prior| prior != &target)
    {
        return Err("The selected target or runtime key changed after the claim.".into());
    }
    snapshot.insert(target_key.clone(), target.clone());
    values.insert(target_key, target);
    let serialized = scope.to_string();
    snapshot.insert(key.clone(), serialized.clone());
    values.insert(key, serialized);
    Ok(())
}

fn compute_channel_id(name: &str, kind: &str) -> String {
    let slug = normalize_slug(name).unwrap_or_else(|| "default".to_string());
    format!("{kind}-{slug}")
}

fn channel_form_id(
    channel_id: &str,
    channel_name: &str,
    values: &std::collections::HashMap<String, String>,
) -> String {
    values
        .get(&saved_channel_id_key(channel_id))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| compute_channel_id(channel_name, channel_id))
}

fn arkret_form_instance(values: &std::collections::HashMap<String, String>) -> String {
    let name = values
        .get(&channel_name_key("arkret"))
        .map(String::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("default");
    channel_form_id("arkret", name, values)
}

fn router_mode_key(channel_id: &str) -> String {
    format!("{channel_id}.__router_mode")
}

fn router_agent_id_key(channel_id: &str) -> String {
    format!("{channel_id}.__router_agent_id")
}

fn router_default_agent_id_key(channel_id: &str) -> String {
    format!("{channel_id}.__router_default_agent_id")
}

fn router_rules_key(channel_id: &str) -> String {
    format!("{channel_id}.__router_rules_json")
}

fn restore_router_values(
    channel_id: &str,
    restored: &mut std::collections::HashMap<String, String>,
    router_value: Option<&Value>,
) {
    let Some(router) = router_value.and_then(Value::as_object) else {
        return;
    };
    let Some(router_type) = router.get("type").and_then(Value::as_str) else {
        return;
    };

    restored.insert(router_mode_key(channel_id), router_type.to_string());

    match router_type {
        "agent_id" => {
            if let Some(agent_id) = router.get("agent_id").and_then(Value::as_str) {
                restored.insert(router_agent_id_key(channel_id), agent_id.to_string());
            }
        }
        "route_rules" => {
            if let Some(default_agent_id) = router
                .get("default_agent_id")
                .or_else(|| router.get("default_agent"))
                .and_then(Value::as_str)
            {
                restored.insert(
                    router_default_agent_id_key(channel_id),
                    default_agent_id.to_string(),
                );
            }
            if let Some(rules) = router.get("rules") {
                let rules_text =
                    serde_json::to_string_pretty(rules).unwrap_or_else(|_| rules.to_string());
                restored.insert(router_rules_key(channel_id), rules_text);
            }
        }
        _ => {}
    }
}

fn restore_channel_values(
    channel_id: &str,
    fields: &[ConfigField],
    saved: &Value,
) -> std::collections::HashMap<String, String> {
    let mut restored = std::collections::HashMap::<String, String>::new();

    // Restore channel name
    if let Some(name) = saved.get("name").and_then(|v| v.as_str()) {
        restored.insert(channel_name_key(channel_id), name.to_string());
    }

    if let Some(config_obj) = saved.get("config").and_then(Value::as_object) {
        for field in fields {
            if let Some(raw) = config_obj.get(&field.key)
                && let Some(text) = value_to_field_text(raw)
            {
                restored.insert(field_value_key(channel_id, &field.key), text);
            }
        }

        if is_arkret_channel(fields) {
            restore_arkret_derived_values(channel_id, &mut restored, config_obj);
        }
    }

    restore_router_values(channel_id, &mut restored, saved.get("router"));
    restore_policy_values(
        channel_id,
        &mut restored,
        saved.get("dm_policy"),
        saved.get("group_policy"),
    );
    restored
}

fn restore_arkret_derived_values(
    channel_id: &str,
    restored: &mut std::collections::HashMap<String, String>,
    config_obj: &serde_json::Map<String, Value>,
) {
    let has_binding = [
        "inksonBootstrap",
        "keyRef",
        "verificationMethod",
        "authorizedEventRef",
        "signerResolutionEvidenceRef",
        "currentSignerEvidence",
    ]
    .iter()
    .any(|key| config_obj.get(*key).is_some_and(|value| !value.is_null()));
    restored.insert(
        saved_arkret_binding_key(channel_id),
        has_binding.to_string(),
    );
    let namespaces = config_obj.get("namespaces").and_then(Value::as_object);
    if let Some(namespaces) = namespaces {
        let realms = namespace_patterns_to_text(namespaces.get("realms"));
        if !realms.is_empty() {
            restored.insert(field_value_key(channel_id, "namespaceRealms"), realms);
        }
        let handles = namespace_patterns_to_text(namespaces.get("handles"));
        if !handles.is_empty() {
            restored.insert(field_value_key(channel_id, "namespaceHandles"), handles);
        }
    }

    for key in [
        "inksonBootstrap",
        "keyRef",
        "trustedVerificationMethods",
        "managed_actor_authoring",
        "runtimeTarget",
        "requestedScope",
        "signerResolutionEvidenceRef",
        "currentSignerEvidence",
    ] {
        if let Some(raw) = config_obj.get(key) {
            if key == "requestedScope" && raw.is_null() && !has_binding {
                restored.remove(&field_value_key(channel_id, key));
                continue;
            }
            let rendered = serde_json::to_string_pretty(raw).unwrap_or_else(|_| raw.to_string());
            restored.insert(field_value_key(channel_id, key), rendered);
        }
    }
    if arkret_config_has_advanced_values(config_obj) {
        restored.insert(field_value_key(channel_id, "advanced"), "true".to_string());
    }
}

fn arkret_config_has_advanced_values(config_obj: &serde_json::Map<String, Value>) -> bool {
    let mode = config_obj
        .get("mode")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "agent".to_string());
    if mode != "applet" {
        return false;
    }
    let applet_advanced = [
        "arkretServerDid",
        "requestedScopes",
        "receiveEvents",
        "receiveEphemeral",
        "rateLimited",
        "authorizationGrantId",
        "registrationEpoch",
        "trustedVerificationMethods",
        "verificationMethod",
        "grantEventPath",
        "keyRef",
    ];
    applet_advanced
        .iter()
        .any(|key| config_obj.get(*key).is_some_and(arkret_value_is_present))
}

fn arkret_value_is_present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.trim().is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

fn current_router_mode(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> String {
    values
        .get(&router_mode_key(channel_id))
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| matches!(value.as_str(), "agent_id" | "route_rules"))
        .unwrap_or_default()
}

fn build_router_value(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> Result<Value, String> {
    let router_mode = current_router_mode(channel_id, values);
    if router_mode.is_empty() {
        return Ok(Value::Null);
    }

    if router_mode == "agent_id" {
        let agent_id = values
            .get(&router_agent_id_key(channel_id))
            .map(|value| value.trim())
            .unwrap_or("");
        if agent_id.is_empty() {
            return Err("Routing mode 'Single agent' requires an agent ID.".to_string());
        }
        return Ok(json!({
            "type": "agent_id",
            "agent_id": agent_id,
        }));
    }

    let rules_text = values
        .get(&router_rules_key(channel_id))
        .map(|value| value.trim())
        .unwrap_or("");
    let parsed_rules = if rules_text.is_empty() {
        None
    } else {
        Some(
            serde_json::from_str::<Value>(rules_text)
                .map_err(|err| format!("Router rules JSON is invalid: {err}"))?,
        )
    };

    let mut default_agent_id = values
        .get(&router_default_agent_id_key(channel_id))
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if default_agent_id.is_empty()
        && let Some(Value::Object(obj)) = parsed_rules.as_ref()
    {
        default_agent_id = obj
            .get("default_agent_id")
            .or_else(|| obj.get("default_agent"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
    }
    if default_agent_id.is_empty() {
        default_agent_id = "default".to_string();
    }

    let rules = match parsed_rules {
        None => Value::Array(Vec::new()),
        Some(Value::Array(rules)) => Value::Array(rules),
        Some(Value::Object(obj)) => match obj.get("rules") {
            Some(rules) if rules.is_array() => rules.clone(),
            Some(_) => {
                return Err("Router rules JSON object must contain an array `rules`.".to_string());
            }
            None => Value::Array(Vec::new()),
        },
        Some(_) => {
            return Err(
                "Router rules JSON must be an array or an object containing `rules`.".to_string(),
            );
        }
    };

    Ok(json!({
        "type": "route_rules",
        "default_agent_id": default_agent_id,
        "rules": rules,
    }))
}

// ---- Policy key helpers ----

fn dm_policy_mode_key(channel_id: &str) -> String {
    format!("{channel_id}.__dm_policy_mode")
}

fn dm_policy_list_key(channel_id: &str) -> String {
    format!("{channel_id}.__dm_policy_list")
}

fn group_policy_mode_key(channel_id: &str) -> String {
    format!("{channel_id}.__group_policy_mode")
}

fn group_policy_list_key(channel_id: &str) -> String {
    format!("{channel_id}.__group_policy_list")
}

fn restore_policy_values(
    channel_id: &str,
    restored: &mut std::collections::HashMap<String, String>,
    dm_policy: Option<&Value>,
    group_policy: Option<&Value>,
) {
    if let Some(dm) = dm_policy.and_then(Value::as_object) {
        if let Some(mode) = dm.get("mode").and_then(Value::as_str) {
            restored.insert(dm_policy_mode_key(channel_id), mode.to_string());
        }
        let list = dm
            .get("allowlist")
            .or_else(|| dm.get("denylist"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if !list.is_empty() {
            restored.insert(dm_policy_list_key(channel_id), list);
        }
    }
    if let Some(grp) = group_policy.and_then(Value::as_object) {
        if let Some(mode) = grp.get("mode").and_then(Value::as_str) {
            restored.insert(group_policy_mode_key(channel_id), mode.to_string());
        }
        let list = grp
            .get("allowlist")
            .or_else(|| grp.get("denylist"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if !list.is_empty() {
            restored.insert(group_policy_list_key(channel_id), list);
        }
    }
}

fn build_policy_value(mode: &str, list_text: &str) -> Value {
    let mode = mode.trim().to_ascii_lowercase();
    if mode.is_empty() || mode == "open" {
        return Value::Null;
    }
    let entries: Vec<String> = list_text
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let list_key = if mode == "denylist" {
        "denylist"
    } else {
        "allowlist"
    };
    json!({
        "mode": mode,
        list_key: entries,
    })
}

fn build_dm_policy(channel_id: &str, values: &std::collections::HashMap<String, String>) -> Value {
    let mode = values
        .get(&dm_policy_mode_key(channel_id))
        .map(|v| v.as_str())
        .unwrap_or("");
    let list = values
        .get(&dm_policy_list_key(channel_id))
        .map(|v| v.as_str())
        .unwrap_or("");
    build_policy_value(mode, list)
}

fn build_group_policy(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> Value {
    let mode = values
        .get(&group_policy_mode_key(channel_id))
        .map(|v| v.as_str())
        .unwrap_or("");
    let list = values
        .get(&group_policy_list_key(channel_id))
        .map(|v| v.as_str())
        .unwrap_or("");
    build_policy_value(mode, list)
}

async fn persist_channel_form(
    ws: &WsRpc,
    channel_id: &str,
    fields: &[ConfigField],
    values: &std::collections::HashMap<String, String>,
) -> Result<Value, String> {
    let channel_name = values
        .get(&channel_name_key(channel_id))
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "default".to_string());
    let channel_computed_id = channel_form_id(channel_id, &channel_name, values);
    let patch = build_channel_patch(channel_id, fields, values)?;
    let router = build_router_value(channel_id, values)?;
    let dm_policy = build_dm_policy(channel_id, values);
    let group_policy = build_group_policy(channel_id, values);

    ws.call::<Value>(
        "channels.config.save",
        Some(json!({
            "channel": channel_id,
            "id": channel_computed_id,
            "name": channel_name,
            "config": patch,
            "router": router,
            "dm_policy": dm_policy,
            "group_policy": group_policy,
        })),
    )
    .await
    .map_err(|error| error.to_string())
}

fn build_appservice_registration_from_values(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    let get = |key: &str| -> String {
        values
            .get(&field_value_key(channel_id, key))
            .cloned()
            .unwrap_or_default()
    };

    let server_name = get("serverName");
    let public_url = get("publicUrl");
    let appservice_id = get("appserviceId");
    let appservice_token = get("appserviceToken");
    let homeserver_token = get("homeserverToken");
    let sender_localpart = get("senderLocalpart");
    let user_prefix = {
        let v = get("userPrefix");
        if v.is_empty() {
            "_savfox_".to_string()
        } else {
            v
        }
    };
    let alias_prefix = {
        let v = get("aliasPrefix");
        if v.is_empty() {
            "_savfox_".to_string()
        } else {
            v
        }
    };

    json!({
        "id": appservice_id,
        "url": public_url,
        "as_token": appservice_token,
        "hs_token": homeserver_token,
        "sender_localpart": sender_localpart,
        "rate_limited": false,
        "namespaces": {
            "users": [
                {
                    "exclusive": true,
                    "regex": format!("@{}:{}$", sender_localpart, server_name)
                },
                {
                    "exclusive": true,
                    "regex": format!("@{}.*:{}$", user_prefix, server_name)
                }
            ],
            "aliases": [
                {
                    "exclusive": true,
                    "regex": format!("#{}.*:{}$", alias_prefix, server_name)
                }
            ],
            "rooms": []
        }
    })
}

fn is_matrix_channel(fields: &[ConfigField]) -> bool {
    fields.iter().any(|field| field.key == "mode")
        && fields.iter().any(|field| field.key == "homeserver")
}

fn is_arkret_channel(fields: &[ConfigField]) -> bool {
    fields.iter().any(|field| field.key == "mode")
        && fields.iter().any(|field| field.key == "appletId")
        && fields.iter().any(|field| field.key == "agentId")
        && fields.iter().any(|field| field.key == "keyRef")
}

fn current_matrix_mode(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> String {
    values
        .get(&field_value_key(channel_id, "mode"))
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value == "appservice")
        .unwrap_or_else(|| "user".to_string())
}

fn is_matrix_user_only_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "userId"
            | "accessToken"
            | "password"
            | "deviceName"
            | "encryption"
            | "dmPolicy"
            | "dmAllowFrom"
            | "groupPolicy"
            | "autoJoin"
            | "autoJoinAllowlist"
            | "allowedSenders"
    )
}

fn is_matrix_appservice_only_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "serverName"
            | "publicUrl"
            | "appserviceId"
            | "appserviceToken"
            | "homeserverToken"
            | "senderLocalpart"
            | "userPrefix"
            | "aliasPrefix"
    )
}

fn current_arkret_mode(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> String {
    values
        .get(&field_value_key(channel_id, "mode"))
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value == "applet")
        .unwrap_or_else(|| "agent".to_string())
}

fn arkret_advanced_enabled(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> bool {
    values
        .get(&field_value_key(channel_id, "advanced"))
        .map(|value| value == "true")
        .unwrap_or(false)
}

fn is_arkret_internal_field(field_key: &str) -> bool {
    matches!(field_key, "deviceId")
}

fn field_display_label(
    ch_id: &str,
    field: &ConfigField,
    values: &std::collections::HashMap<String, String>,
) -> String {
    if ch_id == "arkret" {
        let mode = current_arkret_mode(ch_id, values);
        match (field.key.as_str(), mode.as_str()) {
            ("baseUrl", "applet") => return "Applet URL".to_string(),
            ("baseUrl", _) => return "Arkret Base URL".to_string(),
            ("serviceId", "applet") => return "Applet Service DID".to_string(),
            ("serviceId", _) => return "Arkret Service DID".to_string(),
            _ => {}
        }
    }
    field.label.clone()
}

fn field_display_placeholder(
    ch_id: &str,
    field: &ConfigField,
    values: &std::collections::HashMap<String, String>,
) -> String {
    if ch_id == "arkret" {
        let mode = current_arkret_mode(ch_id, values);
        match (field.key.as_str(), mode.as_str()) {
            ("baseUrl", "applet") => {
                return "https://savfox.example/appservices/arkret/arkret-default".to_string();
            }
            ("baseUrl", _) => return "https://arkret.example.org".to_string(),
            ("serviceId", "applet") => return "ak:did_core:webvh:zServiceScid".to_string(),
            ("serviceId", _) => return "ak:did_core:web:arkret.example.org".to_string(),
            _ => {}
        }
    }
    field.placeholder.clone()
}

fn field_display_help(
    ch_id: &str,
    field: &ConfigField,
    values: &std::collections::HashMap<String, String>,
) -> String {
    if ch_id == "arkret" {
        let mode = current_arkret_mode(ch_id, values);
        match (field.key.as_str(), mode.as_str()) {
            ("baseUrl", "applet") => {
                return "Public HTTPS Applet address for discovery, identity authoring and completion. Group content requires an accepted Bot or Ghost Device."
                    .to_string();
            }
            ("baseUrl", _) => {
                return "Arkret server URL, normally parsed from the Inkson bootstrap.".to_string();
            }
            ("serviceId", "applet") => {
                return "Applet service DID registered with Arkret.".to_string();
            }
            ("serviceId", _) => {
                return "Arkret service DID used as the agent_key_proof audience.".to_string();
            }
            _ => {}
        }
    }
    field.help.to_string()
}

fn field_display_required(
    ch_id: &str,
    field: &ConfigField,
    values: &std::collections::HashMap<String, String>,
) -> bool {
    if ch_id == "arkret" {
        let mode = current_arkret_mode(ch_id, values);
        if field.key == "controllerPrincipalId" {
            return mode == "applet";
        }
        if matches!(
            field.key.as_str(),
            "serviceId"
                | "agentId"
                | "principalControlRealmId"
                | "controllerAccountId"
                | "authBaseUrl"
        ) {
            return mode != "applet";
        }
    }
    field.required
}

fn is_arkret_account_only_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "serviceId"
            | "agentId"
            | "principalControlRealmId"
            | "controllerAccountId"
            | "principalId"
            | "defaultRealmId"
            | "externalAiEndpointConfig"
            | "listen"
            | "send"
            | "requestedScope"
            | "authorizedEventRef"
            | "authBaseUrl"
            | "authorityCommitId"
            | "runtimeTarget"
            | "authorizationResult"
            | "runtimeKeyRequest"
            | "deliveryMode"
            | "unbind"
    )
}

fn is_arkret_agent_hidden_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "advanced"
            | "arkretServerDid"
            | "principalId"
            | "defaultRealmId"
            | "externalAiEndpointConfig"
            | "listen"
            | "send"
            | "requestedScope"
            | "keyRef"
            | "grantEventPath"
    )
}

fn is_arkret_applet_only_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "appletId"
            | "controllerPrincipalId"
            | "service_did"
            | "trust_domain"
            | "managed_actor_authoring"
            | "arkretServerUrl"
            | "protocols"
            | "requestedScopes"
            | "namespaceRealms"
            | "namespaceHandles"
            | "receiveEvents"
            | "receiveEphemeral"
            | "rateLimited"
            | "authorizationGrantId"
            | "registrationEpoch"
            | "trustedVerificationMethods"
    )
}

fn is_arkret_helper_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "advanced"
            | "namespaceRealms"
            | "namespaceHandles"
            | "runtimeTarget"
            | "authorizationResult"
            | "runtimeKeyRequest"
            | "unbind"
    )
}

fn is_arkret_advanced_field(field_key: &str, mode: &str) -> bool {
    matches!(field_key, "arkretServerDid")
        || (mode == "applet"
            && matches!(
                field_key,
                "requestedScopes"
                    | "receiveEvents"
                    | "receiveEphemeral"
                    | "rateLimited"
                    | "authorizationGrantId"
                    | "registrationEpoch"
                    | "trustedVerificationMethods"
                    | "verificationMethod"
                    | "grantEventPath"
                    | "keyRef"
            ))
}

fn should_skip_hidden_arkret_field(field_key: &str) -> bool {
    matches!(
        field_key,
        "deviceId" | "receiveEvents" | "receiveEphemeral" | "rateLimited" | "keyRef"
    )
}

fn field_is_visible(
    channel_id: &str,
    field: &ConfigField,
    values: &std::collections::HashMap<String, String>,
) -> bool {
    if channel_id == "matrix" {
        let matrix_mode = current_matrix_mode(channel_id, values);
        if is_matrix_user_only_field(&field.key) {
            return matrix_mode != "appservice";
        }
        if is_matrix_appservice_only_field(&field.key) {
            return matrix_mode == "appservice";
        }
    }
    if channel_id == "arkret" {
        let arkret_mode = current_arkret_mode(channel_id, values);
        if is_arkret_internal_field(&field.key) {
            return false;
        }
        if arkret_mode != "applet" && is_arkret_agent_hidden_field(&field.key) {
            return false;
        }
        if is_arkret_account_only_field(&field.key) && arkret_mode == "applet" {
            return false;
        }
        if is_arkret_applet_only_field(&field.key) && arkret_mode != "applet" {
            return false;
        }
        if is_arkret_advanced_field(&field.key, &arkret_mode) {
            return arkret_advanced_enabled(channel_id, values);
        }
    }
    true
}

fn build_channel_patch(
    channel_id: &str,
    fields: &[ConfigField],
    values: &std::collections::HashMap<String, String>,
) -> Result<Value, String> {
    if is_arkret_channel(fields) {
        return build_arkret_channel_patch(channel_id, fields, values);
    }

    let mut patch = json!({});
    let matrix_channel = is_matrix_channel(fields);
    for field in fields {
        if matrix_channel && !field_is_visible(channel_id, field, values) {
            patch[&field.key] = Value::Null;
            continue;
        }

        let key = field_value_key(channel_id, &field.key);
        if let Some(val) = values.get(&key) {
            if val.trim().is_empty() {
                if matrix_channel {
                    patch[&field.key] = Value::Null;
                }
                continue;
            }
            if matches!(field.field_type, FieldType::Toggle) {
                patch[&field.key] = json!(val == "true");
            } else {
                patch[&field.key] = json!(val);
            }
        }
    }
    Ok(patch)
}

fn build_arkret_channel_patch(
    channel_id: &str,
    fields: &[ConfigField],
    values: &std::collections::HashMap<String, String>,
) -> Result<Value, String> {
    let mut patch = json!({});
    let mode = current_arkret_mode(channel_id, values);
    let mut normalized = values.clone();
    if mode == "agent" {
        import_arkret_runtime_delivery(channel_id, &mut normalized)?;
    }
    let values = &normalized;
    patch["mode"] = json!(mode);

    for field in fields {
        if field.key == "mode" {
            continue;
        }

        if is_arkret_internal_field(&field.key) {
            continue;
        }

        if !field_is_visible(channel_id, field, values) {
            if !is_arkret_helper_field(&field.key) && !should_skip_hidden_arkret_field(&field.key) {
                patch[&field.key] = Value::Null;
            }
            continue;
        }

        if is_arkret_helper_field(&field.key) {
            continue;
        }

        let key = field_value_key(channel_id, &field.key);
        let value = values
            .get(&key)
            .map(|value| value.trim())
            .unwrap_or_default();
        if value.is_empty() {
            patch[&field.key] = Value::Null;
            continue;
        }

        match field.key.as_str() {
            "keyRef" => {
                let parsed = parse_json_config_field("Local Runtime Key", value)?;
                if !parsed.is_object() {
                    return Err("Local Runtime Key must be a JSON object.".to_string());
                }
                patch[&field.key] = parsed;
            }
            "controllerAccountId" => {
                let parsed = parse_json_config_field(&field.label, value)?;
                let account = serde_json::from_value::<arkret_wire::AccountId>(parsed)
                    .map_err(|error| format!("Controller Account ID is invalid: {error}"))?;
                account
                    .validate()
                    .map_err(|error| format!("Controller Account ID is invalid: {error}"))?;
                let parsed = serde_json::to_value(account)
                    .map_err(|error| format!("Controller Account ID is invalid: {error}"))?;
                patch[&field.key] = parsed;
            }
            "managed_actor_authoring" => {
                let parsed = parse_json_config_field("Managed Actor Custody", value)?;
                if !parsed.is_object() {
                    return Err("Managed Actor Custody must be a JSON object.".into());
                }
                patch[&field.key] = parsed;
            }
            "trustedVerificationMethods" => {
                let parsed = parse_json_config_field("Trusted Verification Methods JSON", value)?;
                if !parsed.is_array() {
                    return Err(
                        "Trusted Verification Methods JSON must be a JSON array.".to_string()
                    );
                }
                patch[&field.key] = parsed;
            }
            "requestedScopes" => {
                patch[&field.key] = json!(split_config_list(value));
            }
            _ if matches!(field.field_type, FieldType::Toggle) => {
                patch[&field.key] = json!(value == "true");
            }
            _ => {
                patch[&field.key] = json!(value);
            }
        }
    }

    if mode == "applet" {
        let realms = values
            .get(&field_value_key(channel_id, "namespaceRealms"))
            .map(|value| namespace_patterns_from_text(value, true))
            .unwrap_or_default();
        let handles = values
            .get(&field_value_key(channel_id, "namespaceHandles"))
            .map(|value| namespace_patterns_from_text(value, false))
            .unwrap_or_default();
        if realms.is_empty() && handles.is_empty() {
            patch["namespaces"] = Value::Null;
        } else {
            patch["namespaces"] = json!({
                "realms": realms,
                "handles": handles,
            });
        }
    } else {
        patch["namespaces"] = Value::Null;
        clear_arkret_agent_obsolete_fields(&mut patch);
        apply_arkret_hidden_agent_runtime_values(channel_id, values, &mut patch)?;
        if values.contains_key(&saved_channel_id_key(channel_id))
            && values
                .get(&saved_arkret_binding_key(channel_id))
                .is_none_or(|value| value != "false")
            && patch_value_empty(patch.get("requestedScope"))
        {
            return Err("Saved Arkret pairing has no requestedScope; recover its exact scope before editing.".to_owned());
        }
        apply_arkret_agent_target_defaults(&mut patch)?;
        validate_arkret_agent_runtime_request_inputs(
            &patch,
            values.contains_key(&saved_channel_id_key(channel_id))
                && arkret_agent_is_bound(channel_id, values),
        )?;
    }

    Ok(patch)
}

fn apply_arkret_hidden_agent_runtime_values(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
    patch: &mut Value,
) -> Result<(), String> {
    if let Some(raw) = values
        .get(&field_value_key(channel_id, "runtimeTarget"))
        .filter(|v| !v.trim().is_empty())
    {
        patch["runtimeTarget"] = parse_json_config_field("Runtime Target", raw)?;
    }
    if let Some(value) = values
        .get(&field_value_key(channel_id, "controllerAccountId"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let account: arkret_wire::AccountId = serde_json::from_str(value)
            .map_err(|error| format!("Controller Account ID is invalid: {error}"))?;
        account
            .validate()
            .map_err(|error| format!("Controller Account ID is invalid: {error}"))?;
        patch["controllerAccountId"] = serde_json::to_value(account)
            .map_err(|error| format!("Controller Account ID is invalid: {error}"))?;
    }
    if let Some(value) = values.get(&field_value_key(channel_id, "requestedScope")) {
        let actions: Vec<String> = serde_json::from_str(value).map_err(|_| {
            "Saved Arkret requestedScope must be an exact JSON string array; migrate the pairing instead of rewriting its authorization.".to_owned()
        })?;
        savfox_gateway_shared::arkret::validate_agent_runtime_scope(&actions)?;
        if actions.is_empty() {
            return Err(
                "Saved Arkret requestedScope is empty; authorization migration is required."
                    .to_owned(),
            );
        }
        patch["requestedScope"] = json!(actions);
    }
    if let Some(value) = values
        .get(&field_value_key(channel_id, "keyRef"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let parsed = parse_json_config_field("Local Runtime Key", value)?;
        if !parsed.is_object() {
            return Err("Local Runtime Key must be a JSON object.".to_string());
        }
        patch["keyRef"] = parsed;
    }

    if let Some(value) = values
        .get(&field_value_key(channel_id, "verificationMethod"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        patch["verificationMethod"] = json!(value);
    }

    if let Some(value) = values
        .get(&field_value_key(channel_id, "signerResolutionEvidenceRef"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        patch["signerResolutionEvidenceRef"] =
            parse_json_config_field("Signer Resolution Evidence Reference", value)?;
    }
    if let Some(value) = values
        .get(&field_value_key(channel_id, "currentSignerEvidence"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        patch["currentSignerEvidence"] = parse_json_config_field("Current Signer Evidence", value)?;
    }

    Ok(())
}

fn validate_arkret_agent_runtime_request_inputs(
    patch: &Value,
    preserve_saved_key: bool,
) -> Result<(), String> {
    if patch
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return Err("Arkret agent mode requires Arkret Base URL.".to_string());
    }
    if patch
        .get("serviceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return Err("Arkret agent mode requires Arkret Service Core ID.".to_string());
    }
    if patch
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return Err("Arkret agent mode requires Agent Core ID.".to_string());
    }
    if patch
        .get("principalControlRealmId")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return Err("Arkret agent mode requires Principal Control Realm ID.".to_string());
    }
    if patch
        .get("keyRef")
        .and_then(Value::as_object)
        .is_none_or(|object| object.is_empty())
    {
        return Err(
            "Arkret agent mode needs a generated local runtime key. Sign AgentRuntimeEnrollmentPackage so Savfox can generate it automatically."
                .to_string(),
        );
    }
    if patch
        .get("controllerAccountId")
        .and_then(Value::as_object)
        .is_none()
    {
        return Err(
            "Arkret agent mode requires an exact Controller Account ID object.".to_string(),
        );
    }
    if patch
        .pointer("/keyRef/kind")
        .and_then(Value::as_str)
        .is_none_or(|kind| {
            kind != "keyring"
                && !(preserve_saved_key && kind == CHANNEL_SECRET_REDACTION_PLACEHOLDER)
        })
    {
        return Err(
            "Arkret agent runtime keys must use the platform credential vault (kind='keyring'). Generate a new local runtime key before saving."
                .to_string(),
        );
    }
    if (preserve_saved_key || !patch_value_empty(patch.get("authorizedEventRef")))
        && patch
            .get("verificationMethod")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(
            "Arkret agent mode needs the complete runtime verification method DID URL (did:*#fragment) for this Agent."
                .to_string(),
        );
    }
    Ok(())
}

fn apply_arkret_agent_target_defaults(patch: &mut Value) -> Result<(), String> {
    if patch_value_empty(patch.get("requestedScope")) {
        if !patch_value_empty(patch.get("authorizedEventRef")) {
            return Err("Existing Arkret authorization has no saved requestedScope; recover its exact scope or provision a new Agent instead of adding defaults.".to_owned());
        }
        let mut scope = savfox_gateway_shared::arkret::default_agent_runtime_scope()?;
        // Only a new, explicit controller proposal may request private replies.
        let private = arkret_wire::CapabilityActionId::SIDECAR_WRITE;
        if patch
            .pointer("/runtimeTarget/proposed_key_scope/actions")
            .and_then(Value::as_array)
            .is_some_and(|actions| actions.iter().any(|a| a.as_str() == Some(private)))
        {
            scope.push(private.to_owned());
        }
        patch["requestedScope"] = json!(scope);
    }
    if let Some(agent_id) = patch
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let existing_verification_method = patch
            .get("verificationMethod")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(verification_method) = existing_verification_method
            && !arkret_verification_method_matches_agent(verification_method, agent_id)
        {
            return Err(
                "Runtime key DID URL must be a complete did:*#fragment whose controller projects to the configured Agent Core ID."
                    .to_owned(),
            );
        }
    }
    Ok(())
}

fn arkret_verification_method_matches_agent(verification_method: &str, agent_id: &str) -> bool {
    savfox_gateway_shared::arkret::agent_verification_method_matches_core_id(
        agent_id,
        verification_method,
    )
}

fn clear_arkret_agent_obsolete_fields(patch: &mut Value) {
    for key in [
        "inksonBootstrap",
        "arkretServerDid",
        "deviceId",
        "principalId",
        "defaultRealmId",
        "externalAiEndpointConfig",
        "listen",
        "send",
        "grantEventPath",
    ] {
        patch[key] = Value::Null;
    }
}

fn patch_value_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(map)) => map.is_empty(),
        Some(Value::Bool(_)) | Some(Value::Number(_)) => false,
    }
}

/// Strict, typed local deliveries. Do not search pasted text or nested JSON
/// for an authorization; an approved connection cannot choose its own target.
fn import_arkret_runtime_delivery(
    id: &str,
    values: &mut std::collections::HashMap<String, String>,
) -> Result<(), String> {
    use arkret_models_collaboration::agent_operations::{
        AgentRuntimeConnectionConfig, AgentRuntimeTargetConfig,
    };
    let read = |fields: &std::collections::HashMap<String, String>, name: &str| {
        fields
            .get(&field_value_key(id, name))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    if let Some(raw) = read(values, "runtimeTarget") {
        let target: AgentRuntimeTargetConfig =
            serde_json::from_str(&raw).map_err(|e| format!("Invalid controller target: {e}"))?;
        if read(values, "baseUrl").as_deref() != Some(&target.station_base_url)
            || read(values, "serviceId").as_deref()
                != Some(target.agent_account_id.station_id.as_str())
            || target.agent_account_id.station_id != target.controller_account_id.station_id
            || !target
                .agent_account_id
                .principal_id
                .as_str()
                .starts_with("ak:did_core:key:")
        {
            return Err("Select the matching trusted Station base and service ID before importing a target.".into());
        }
        for (name, value) in [
            ("agentId", target.agent_account_id.principal_id.to_string()),
            ("authBaseUrl", target.auth_base_url),
            (
                "principalControlRealmId",
                target.principal_control_realm_id.to_string(),
            ),
            (
                "controllerAccountId",
                json!(target.controller_account_id).to_string(),
            ),
        ] {
            if let Some(existing) = read(values, name) {
                if existing != value
                    && !(name == "controllerAccountId"
                        && serde_json::from_str::<arkret_wire::AccountId>(&existing)
                            .ok()
                            .as_ref()
                            == Some(&target.controller_account_id))
                {
                    return Err(format!("Target does not match the selected {name}."));
                }
            } else {
                values.insert(field_value_key(id, name), value);
            }
        }
    }
    if let Some(raw) = read(values, "authorizationResult") {
        let approved: AgentRuntimeConnectionConfig = serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid controller connection: {e}"))?;
        let target: AgentRuntimeTargetConfig = serde_json::from_str(
            &read(values, "runtimeTarget").ok_or("Missing signed enrollment target")?,
        )
        .map_err(|e| format!("Invalid enrollment target: {e}"))?;
        approved
            .require_target(&target)
            .map_err(|e| e.to_string())?;
        for (name, value) in [
            (
                "verificationMethod",
                approved.verification_method.to_string(),
            ),
            (
                "authorizedEventRef",
                approved.authorized_event_ref.to_string(),
            ),
            (
                "authorityCommitId",
                approved.authority_commit_id.to_string(),
            ),
        ] {
            if read(values, name).is_some_and(|known| known != value) {
                return Err(format!("Approved connection conflicts with {name}."));
            }
            values.insert(field_value_key(id, name), value);
        }
    }
    Ok(())
}

fn default_channel_values(
    channel_id: &str,
    fields: &[ConfigField],
) -> std::collections::HashMap<String, String> {
    let mut values = std::collections::HashMap::new();
    if is_arkret_channel(fields) {
        values.insert(field_value_key(channel_id, "mode"), "agent".to_string());
        values.insert(field_value_key(channel_id, "listen"), "true".to_string());
        values.insert(field_value_key(channel_id, "send"), "true".to_string());
        values.insert(
            field_value_key(channel_id, "deliveryMode"),
            "interactive_chat".to_string(),
        );
        values.insert(
            field_value_key(channel_id, "receiveEvents"),
            "true".to_string(),
        );
        values.insert(
            field_value_key(channel_id, "receiveEphemeral"),
            "false".to_string(),
        );
        values.insert(
            field_value_key(channel_id, "rateLimited"),
            "true".to_string(),
        );
    }
    values
}

fn arkret_runtime_error_key(reason: Option<&str>) -> &'static str {
    match reason {
        Some("capability_denied") => "arkret_runtime.permissions_denied",
        Some("proof_invalid") => "arkret_runtime.authentication_failed",
        Some("station_identity_changed") => "arkret_runtime.station_identity_changed",
        _ => "arkret_runtime.failed",
    }
}

fn arkret_agent_is_bound(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> bool {
    let has_authorization = values
        .get(&field_value_key(channel_id, "authorizedEventRef"))
        .is_some_and(|value| !value.trim().is_empty());
    let finalization_incomplete = values
        .get(&arkret_pairing_state_key(channel_id))
        .is_some_and(|state| matches!(state.as_str(), "finalizing" | "save_failed"));
    // A pasted event ref is a candidate until runtime_self has been verified
    // and the gateway has acknowledged persistence of the complete binding.
    has_authorization
        && !finalization_incomplete
        && values
            .get(&saved_arkret_binding_key(channel_id))
            .is_some_and(|saved| saved == "true")
}

fn arkret_runtime_enrollment_can_sign(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> bool {
    let mut fields = values.clone();
    if import_arkret_runtime_delivery(channel_id, &mut fields).is_err() {
        return false;
    }
    let values = &fields;
    [
        "runtimeTarget",
        "baseUrl",
        "authBaseUrl",
        "serviceId",
        "agentId",
        "principalControlRealmId",
        "controllerAccountId",
    ]
    .into_iter()
    .all(|field| {
        values
            .get(&field_value_key(channel_id, field))
            .map(|value| value.trim())
            .is_some_and(|value| !value.is_empty())
    })
}

fn arkret_runtime_self_can_verify(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> bool {
    let mut fields = values.clone();
    if import_arkret_runtime_delivery(channel_id, &mut fields).is_err() {
        return false;
    }
    let values = &fields;
    arkret_runtime_enrollment_can_sign(channel_id, values)
        && [
            "keyRef",
            "verificationMethod",
            "authorizedEventRef",
            "authorityCommitId",
        ]
        .into_iter()
        .all(|field| {
            values
                .get(&field_value_key(channel_id, field))
                .map(|value| value.trim())
                .is_some_and(|value| !value.is_empty())
        })
}

/// Build local keyring generation parameters from the configured target identity.
fn arkret_runtime_key_ref_generation_params(
    channel_id: &str,
    values: &std::collections::HashMap<String, String>,
) -> Value {
    let agent_id = values
        .get(&field_value_key(channel_id, "agentId"))
        .or_else(|| values.get(&field_value_key(channel_id, "principalId")))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let verification_method = agent_id.as_deref().and_then(|agent_id| {
        values
            .get(&field_value_key(channel_id, "verificationMethod"))
            .map(|value| value.trim())
            .filter(|value| arkret_verification_method_matches_agent(value, agent_id))
            .map(str::to_owned)
    });

    let mut params = serde_json::Map::new();
    params.insert("platform".to_owned(), json!("arkret"));
    if let Some(agent_id) = agent_id {
        params.insert("agent_id".to_owned(), json!(agent_id));
    }
    if let Some(verification_method) = verification_method {
        params.insert("verification_method".to_owned(), json!(verification_method));
    }
    if let Some(key_ref) = values
        .get(&field_value_key(channel_id, "keyRef"))
        .and_then(|value| serde_json::from_str::<Value>(value.trim()).ok())
        .filter(|value| {
            matches!(
                value.get("kind").and_then(Value::as_str),
                Some("file" | "env")
            )
        })
    {
        params.insert("key_ref".to_owned(), key_ref);
    }
    Value::Object(params)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn arkret_runtime_error_summary_uses_structured_reason() {
        assert_eq!(
            arkret_runtime_error_key(Some("capability_denied")),
            "arkret_runtime.permissions_denied"
        );
        assert_eq!(
            arkret_runtime_error_key(Some("proof_invalid")),
            "arkret_runtime.authentication_failed"
        );
        assert_eq!(arkret_runtime_error_key(None), "arkret_runtime.failed");
        assert_eq!(
            arkret_runtime_error_key(Some("station_identity_changed")),
            "arkret_runtime.station_identity_changed"
        );
    }

    #[test]
    fn arkret_agent_pairing_requests_authenticated_signal_presence() {
        let scope = savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap();
        assert!(
            scope
                .iter()
                .any(|action| action == "ak.self.signal.command.send.v1")
        );
    }

    fn agent_scope_form() -> (Vec<ConfigField>, std::collections::HashMap<String, String>) {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        insert_controller_account(&mut values);
        values.insert(
            field_value_key("arkret", "baseUrl"),
            "https://arkret.example.org".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "serviceId"),
            "ak:did_core:web:arkret.example.org".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "agentId"),
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "principalControlRealmId"),
            "ak:realm:01904100-0000-7000-8000-000000000001".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "keyRef"),
            json!({"kind":"keyring", "service":"savfox-arkret", "account":"runtime"}).to_string(),
        );
        values.insert(
            field_value_key("arkret", "verificationMethod"),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1".to_owned(),
        );
        (fields, values)
    }

    #[test]
    fn arkret_agent_scope_new_candidate_uses_registered_floor_without_retired_operations() {
        let (fields, values) = agent_scope_form();
        let patch = build_channel_patch("arkret", &fields, &values).unwrap();
        let expected = savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap();
        assert_eq!(patch["requestedScope"], json!(expected));
        assert!(
            expected
                .iter()
                .any(|action| action == "ak.self.committed_event.stream.subscribe.v1")
        );
        assert!(
            expected
                .iter()
                .any(|action| action == "ak.self.signal.command.send.v1")
        );
        assert!(
            !expected
                .iter()
                .any(|action| action == "ak.self.authorization_leases.command.issue.v1")
        );
    }

    #[test]
    fn arkret_agent_scope_existing_values_keep_exact_order_and_explicit_permissions() {
        let (fields, mut values) = agent_scope_form();
        let mut scope = savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap();
        scope.reverse();
        assert!(!scope.iter().any(
            |action| action == arkret_wire::ServiceOperationId::SELF_REALM_STREAM_READ_LIST_V1
        ));
        scope.push(arkret_wire::ServiceOperationId::SELF_REALM_STREAM_READ_LIST_V1.to_owned());
        values.insert(saved_channel_id_key("arkret"), "saved-agent".to_owned());
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(scope).to_string(),
        );
        let patch = build_channel_patch("arkret", &fields, &values).unwrap();
        assert_eq!(patch["requestedScope"], json!(scope));
        let restored = restore_channel_values("arkret", &fields, &json!({"config":patch}));
        assert_eq!(
            serde_json::from_str::<Value>(&restored[&field_value_key("arkret", "requestedScope")])
                .unwrap(),
            json!(scope)
        );
    }

    #[test]
    fn arkret_agent_scope_existing_missing_or_old_values_are_not_completed() {
        let (fields, mut values) = agent_scope_form();
        values.insert(saved_channel_id_key("arkret"), "saved-agent".to_owned());
        assert!(
            build_channel_patch("arkret", &fields, &values)
                .unwrap_err()
                .contains("no requestedScope")
        );
        for invalid in [
            json!(["ak.self.events.read.scan"]),
            json!(["ak.self.events.query.scan"]),
            json!(["ak.self.seals.read.frontier.v1"]),
            json!(["ak.self.authorization_leases.command.issue.v1"]),
            json!([]),
        ] {
            values.insert(
                field_value_key("arkret", "requestedScope"),
                invalid.to_string(),
            );
            let original = values.clone();
            assert!(build_channel_patch("arkret", &fields, &values).is_err());
            assert_eq!(values, original);
        }
        let mut incomplete = savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap();
        incomplete.retain(|action| action != "ak.self.committed_event.stream.subscribe.v1");
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(incomplete).to_string(),
        );
        assert!(
            build_channel_patch("arkret", &fields, &values)
                .unwrap_err()
                .contains("ak.self.committed_event.stream.subscribe.v1")
        );
    }

    #[test]
    fn arkret_agent_scope_unbound_slot_can_start_a_new_candidate_only_after_confirmation() {
        assert!(!arkret_unbind_confirmed(
            &json!({"ok":true,"unbound":false})
        ));
        assert!(!arkret_unbind_confirmed(&json!({"ok":true})));
        assert!(arkret_unbind_confirmed(&json!({"ok":true,"unbound":true})));
        let (fields, new_values) = agent_scope_form();
        let mut values = restore_channel_values(
            "arkret",
            &fields,
            &json!({"config":{
                "mode":"agent", "baseUrl":null, "serviceId":null, "agentId":null,
                "principalControlRealmId":null, "keyRef":null,
                "verificationMethod":null, "authorizedEventRef":null, "requestedScope":null
            }}),
        );
        assert!(!values.contains_key(&field_value_key("arkret", "requestedScope")));
        values.insert(
            saved_channel_id_key("arkret"),
            "existing-empty-slot".to_owned(),
        );
        values.extend(new_values);
        let patch = build_channel_patch("arkret", &fields, &values).unwrap();
        assert_eq!(
            patch["requestedScope"],
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
        );
    }

    #[test]
    fn approved_connection_cannot_change_the_claim_target_or_vault_reference() {
        let (fields, mut values) = agent_scope_form();
        let mut snapshot = values.clone();
        let mut request = build_channel_patch("arkret", &fields, &snapshot).unwrap();
        remember_arkret_scope_candidate("arkret", &request, &mut snapshot, &mut values).unwrap();
        request["authBaseUrl"] = json!("https://account.example.org/new");
        assert!(
            remember_arkret_scope_candidate("arkret", &request, &mut snapshot, &mut values)
                .is_err()
        );
        request["authBaseUrl"] = Value::Null;
        request["keyRef"]["account"] = json!("other-runtime");
        assert!(
            remember_arkret_scope_candidate("arkret", &request, &mut snapshot, &mut values)
                .is_err()
        );
    }

    #[test]
    fn arkret_agent_scope_approval_finalizes_the_exact_original_candidate() {
        let (fields, mut values) = agent_scope_form();
        let mut snapshot = values.clone();
        let request = build_channel_patch("arkret", &fields, &snapshot).unwrap();
        remember_arkret_scope_candidate("arkret", &request, &mut snapshot, &mut values).unwrap();
        assert_eq!(
            snapshot[&field_value_key("arkret", "requestedScope")],
            values[&field_value_key("arkret", "requestedScope")]
        );
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "accepted-key-authorization".to_owned(),
        );
        let finalized = build_channel_patch("arkret", &fields, &values).unwrap();
        assert_eq!(finalized["requestedScope"], request["requestedScope"]);
        assert_eq!(
            finalized["authorizedEventRef"],
            json!("accepted-key-authorization")
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(["ak.event.read"]).to_string(),
        );
        assert!(
            remember_arkret_scope_candidate("arkret", &request, &mut snapshot, &mut values)
                .is_err()
        );
    }

    fn arkret_fields() -> Vec<ConfigField> {
        build_channel_types()
            .into_iter()
            .find(|channel| channel.id == "arkret")
            .expect("arkret channel type")
            .config_fields
    }

    fn insert_controller_account(values: &mut std::collections::HashMap<String, String>) {
        values.insert(
            field_value_key("arkret", "controllerAccountId"),
            json!({
                "principal_id": "ak:did_core:webvh:zControllerScid",
                "station_id": "ak:did_core:web:station.example"
            })
            .to_string(),
        );
    }

    #[test]
    fn saved_channel_delivery_edit_preserves_identity_with_redacted_key() {
        let (fields, mut values) = agent_scope_form();
        values.insert(
            saved_channel_id_key("arkret"),
            "arkret-aa-runtime".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "keyRef"),
            json!({
                "kind":CHANNEL_SECRET_REDACTION_PLACEHOLDER,
                "service":CHANNEL_SECRET_REDACTION_PLACEHOLDER,
                "account":CHANNEL_SECRET_REDACTION_PLACEHOLDER
            })
            .to_string(),
        );
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "ak:event:AWgGCEbMHnelRQfzqg1C_onV9Ej_FdpdAZyM_JoFgAd3".to_owned(),
        );
        let scope = savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap();
        values.insert(
            field_value_key("arkret", "requestedScope"),
            serde_json::to_string(&scope).unwrap(),
        );
        values.insert(
            field_value_key("arkret", "deliveryMode"),
            "interactive_chat".to_owned(),
        );
        assert!(build_channel_patch("arkret", &fields, &values).is_err());
        values.insert(saved_arkret_binding_key("arkret"), "true".into());
        let patch = build_channel_patch("arkret", &fields, &values).unwrap();
        assert_eq!(patch["deliveryMode"], "interactive_chat");
        assert_eq!(patch["requestedScope"], json!(scope));
        assert_eq!(
            patch["authorizedEventRef"],
            values[&field_value_key("arkret", "authorizedEventRef")]
        );
    }

    #[test]
    fn configurable_channels_have_exactly_one_editor() {
        let forms = build_channel_types();
        for spec in savfox_gateway_shared::CHANNEL_CATALOG {
            assert_eq!(
                forms.iter().filter(|form| form.id == spec.platform).count(),
                usize::from(spec.configurable),
                "{}",
                spec.platform
            );
        }
    }

    #[test]
    fn channel_types_include_arkret() {
        let arkret = build_channel_types()
            .into_iter()
            .find(|channel| channel.id == "arkret")
            .expect("arkret channel type");

        assert_eq!(arkret.name, "Arkret");
        assert!(
            arkret
                .config_fields
                .iter()
                .any(|field| field.key == "keyRef")
        );
        assert!(
            arkret
                .config_fields
                .iter()
                .any(|field| field.key == "trustedVerificationMethods")
        );
        assert!(
            arkret
                .config_fields
                .iter()
                .any(|field| field.key == "advanced")
        );
        assert!(
            arkret
                .config_fields
                .iter()
                .any(|field| field.key == "runtimeKeyRequest")
        );
        assert!(
            arkret
                .config_fields
                .iter()
                .any(|field| field.key == "authorizationResult")
        );
        assert!(
            !arkret
                .config_fields
                .iter()
                .any(|field| field.key == "externalAiEndpointConfig")
        );
    }

    #[test]
    fn every_secret_form_field_is_covered_by_the_shared_server_schema() {
        for channel in build_channel_types() {
            for field in channel
                .config_fields
                .into_iter()
                .filter(|field| field.secret)
            {
                assert!(
                    savfox_gateway_shared::channel_config_key_is_sensitive(&field.key),
                    "{}.{} is marked secret in the UI but missing from the shared schema",
                    channel.id,
                    field.key
                );
            }
        }
    }

    #[test]
    fn saved_channel_summaries_preserve_same_kind_instances() {
        let configs = json!([
            {
                "kind": "arkret",
                "id": "arkret-support",
                "name": "Support",
                "enabled": true
            },
            {
                "kind": "arkret",
                "id": "arkret-sales",
                "name": "Sales",
                "enabled": false
            }
        ]);

        let summaries = saved_channel_summaries(Some(&configs));

        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].id, "arkret-support");
        assert_eq!(summaries[1].id, "arkret-sales");
        assert!(summaries[0].enabled);
        assert!(!summaries[1].enabled);
    }

    #[test]
    fn new_channel_name_does_not_reuse_an_existing_instance_id() {
        let configs = saved_channel_summaries(Some(&json!([
            {
                "kind": "arkret",
                "id": "arkret-arkret",
                "name": "Arkret"
            },
            {
                "kind": "arkret",
                "id": "arkret-arkret-2",
                "name": "Arkret 2"
            }
        ])));

        assert_eq!(
            next_available_channel_name("arkret", "Arkret", &configs),
            "Arkret 3"
        );
    }

    #[test]
    fn new_arkret_form_does_not_restore_an_existing_binding() {
        let fields = arkret_fields();
        let values = new_channel_form_values("arkret", &fields, "Arkret 2".to_owned());

        assert_eq!(
            values.get(&channel_name_key("arkret")).map(String::as_str),
            Some("Arkret 2")
        );
        assert!(!values.contains_key(&saved_channel_id_key("arkret")));
        assert!(
            values
                .get(&field_value_key("arkret", "authorizedEventRef"))
                .is_none_or(String::is_empty)
        );
    }

    #[test]
    fn editing_a_channel_preserves_its_exact_instance_id() {
        let mut values = std::collections::HashMap::new();
        values.insert(saved_channel_id_key("arkret"), "arkret-support".to_owned());

        assert_eq!(
            channel_form_id("arkret", "Renamed support", &values),
            "arkret-support"
        );
        assert_eq!(
            channel_form_id("arkret", "New support", &std::collections::HashMap::new()),
            "arkret-new-support"
        );
    }

    #[test]
    fn arkret_status_labels_separate_pairing_from_runtime() {
        assert_eq!(arkret_pairing_state_label("paired"), "Paired");
        assert_eq!(arkret_pairing_state_label("active"), "Paired");
        assert_eq!(arkret_runtime_phase_label("subscribing"), "Listening");
        assert_eq!(arkret_runtime_phase_label("retry_wait"), "Retrying");
    }

    #[test]
    fn arkret_bound_state_waits_for_local_finalization() {
        let mut values = std::collections::HashMap::new();
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "ak:event:01904100-0000-8000-8000-000000000099".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
                .to_string(),
        );

        assert!(!arkret_agent_is_bound("arkret", &values));
        values.insert(saved_arkret_binding_key("arkret"), "true".to_owned());
        assert!(arkret_agent_is_bound("arkret", &values));

        values.insert(arkret_pairing_state_key("arkret"), "finalizing".to_owned());
        assert!(!arkret_agent_is_bound("arkret", &values));

        values.insert(arkret_pairing_state_key("arkret"), "save_failed".to_owned());
        assert!(!arkret_agent_is_bound("arkret", &values));

        values.remove(&arkret_pairing_state_key("arkret"));
        assert!(arkret_agent_is_bound("arkret", &values));
    }

    #[test]
    fn arkret_simple_account_exposes_0940_target_fields_and_hides_low_level_fields() {
        let fields = arkret_fields();
        let values = default_channel_values("arkret", &fields);
        let visible = |key: &str| {
            fields
                .iter()
                .find(|field| field.key == key)
                .is_some_and(|field| field_is_visible("arkret", field, &values))
        };

        assert!(visible("baseUrl"));
        assert!(visible("serviceId"));
        assert!(visible("agentId"));
        assert!(visible("principalControlRealmId"));
        assert!(visible("controllerAccountId"));
        assert!(visible("verificationMethod"));
        assert!(visible("authorizedEventRef"));
        assert!(visible("runtimeKeyRequest"));
        assert!(visible("authorizationResult"));
        assert!(visible("runtimeTarget"));
        assert!(!visible("keyRef"));
        assert!(!visible("advanced"));
        assert!(!visible("arkretServerDid"));
        assert!(!visible("principalId"));
        assert!(!visible("externalAiEndpointConfig"));
        assert!(!visible("accessToken"));
        assert!(!visible("loginChallenge"));
        assert!(!visible("defaultRealmId"));
        assert!(!visible("listen"));
        assert!(!visible("send"));
        assert!(!visible("deviceId"));
        assert!(!visible("requestedScope"));
    }

    #[test]
    fn arkret_agent_hides_legacy_fields_even_when_advanced_is_set() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        insert_controller_account(&mut values);
        values.insert(field_value_key("arkret", "advanced"), "true".to_owned());
        let visible = |key: &str| {
            fields
                .iter()
                .find(|field| field.key == key)
                .is_some_and(|field| field_is_visible("arkret", field, &values))
        };

        assert!(!visible("advanced"));
        assert!(!visible("principalId"));
        assert!(!visible("defaultRealmId"));
        assert!(!visible("externalAiEndpointConfig"));
        assert!(!visible("requestedScope"));
        assert!(!visible("keyRef"));
        assert!(!visible("deviceId"));
        assert!(!visible("loginChallenge"));
    }

    #[test]
    fn typed_agent_import_keeps_the_pinned_target_and_rejects_nested_or_duplicate_fields() {
        let mut values = std::collections::HashMap::new();
        let id = "arkret";
        let station = "ak:did_core:web:station.example";
        values.insert(
            field_value_key(id, "baseUrl"),
            "https://station.example/a/".into(),
        );
        values.insert(field_value_key(id, "serviceId"), station.into());
        let mut approved = json!({
            "station_base_url": "https://station.example/a/",
            "account_authority_base_url": "https://auth.example/b/",
            "agent_account_id": {"principal_id":"ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG","station_id":station},
            "controller_account_id": {"principal_id":"ak:did_core:web:owner.example","station_id":station},
            "principal_control_realm_id":"ak:realm:Ac1aCK8aQdnkYImvdH3DFjq4jDCP198pXYWCGzGuVyj5"
        });
        let mut target = approved.clone();
        target["key_id"] = json!("runtime");
        target["controller_device_generation"] = json!(1);
        target["proposed_key_scope"] =
            json!({"actions":["ak.self.agent.resource.get.v1"],"resources":[]});
        values.insert(field_value_key(id, "runtimeTarget"), target.to_string());
        import_arkret_runtime_delivery(id, &mut values).unwrap();
        let fields = arkret_fields();
        values.insert(
            field_value_key(id, "keyRef"),
            json!({"kind":"keyring", "service":"savfox-arkret", "account":"runtime"}).to_string(),
        );
        let mut snapshot = values.clone();
        let request = build_channel_patch(id, &fields, &snapshot).unwrap();
        remember_arkret_scope_candidate(id, &request, &mut snapshot, &mut values).unwrap();
        approved["authorized_event_id"] =
            json!("ak:event:ARTzU1T6HTPffn8VGBicK6XWx4KIC4PXvv0NX-EMSj4G");
        approved["authority_commit_id"] = json!(arkret_wire::StreamCommitId::from_digest([9; 32]));
        approved["verification_method"] =
            json!("did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime");
        let key = field_value_key(id, "authorizationResult");
        values.insert(key.clone(), approved.to_string());
        import_arkret_runtime_delivery(id, &mut values).unwrap();
        let patch = build_channel_patch(id, &fields, &values).unwrap();
        assert_eq!(patch["requestedScope"], request["requestedScope"]);
        let mut result = json!({
            "authorized_event_ref": approved["authorized_event_id"],
            "verification_method": approved["verification_method"],
            "current_signer_evidence": {"authenticated_signer_evidence": {
                "signer_kind": "agent",
                "subject_id": approved["agent_account_id"]["principal_id"],
                "verification_method": approved["verification_method"],
                "authority_commit_id": approved["authority_commit_id"],
                "public_key_jwk": {"kty":"OKP","crv":"Ed25519","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"},
                "resolved_at": "2026-09-16T00:00:00.000Z"
            }}
        });
        let reference = arkret_runtime_signer_ref(&result, &patch).unwrap();
        let reference_str = reference.as_str().unwrap();
        assert!(arkret_wire::SignerEvidenceRef::new(reference_str).is_ok());
        assert!(
            reference_str
                .strip_prefix("ak:signer_evidence:")
                .is_some_and(|token| token.len() == 44)
        );
        values.insert(
            field_value_key(id, "signerResolutionEvidenceRef"),
            reference.to_string(),
        );
        values.insert(
            field_value_key(id, "currentSignerEvidence"),
            result["current_signer_evidence"].to_string(),
        );
        let saved = build_channel_patch(id, &fields, &values).unwrap();
        assert_eq!(saved["signerResolutionEvidenceRef"], reference);
        assert_eq!(
            saved["currentSignerEvidence"],
            result["current_signer_evidence"]
        );
        result["current_signer_evidence"]["signer_resolution_evidence_ref"] = reference;
        assert!(arkret_runtime_signer_ref(&result, &patch).is_err());
        result["current_signer_evidence"]
            .as_object_mut()
            .unwrap()
            .remove("signer_resolution_evidence_ref");
        result["current_signer_evidence"]["authenticated_signer_evidence"]["authority_commit_id"] =
            json!(arkret_wire::StreamCommitId::from_digest([10; 32]));
        assert!(arkret_runtime_signer_ref(&result, &patch).is_err());
        for invalid in [
            json!({"nested":approved}).to_string(),
            approved
                .to_string()
                .replace("authorized_event_id", "authorized_event_ref"),
            approved
                .to_string()
                .replace("account_authority_base_url", "auth_base_url"),
            approved.to_string().replacen(
                '{',
                r#"{"account_authority_base_url":"https://auth.example/b/","#,
                1,
            ),
            approved.to_string().replace("/b/", "/c/"),
        ] {
            values.insert(key.clone(), invalid);
            assert!(import_arkret_runtime_delivery(id, &mut values).is_err());
        }
    }

    #[test]
    fn arkret_agent_accepts_typed_controller_connection() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        insert_controller_account(&mut values);
        let field = fields
            .iter()
            .find(|field| field.key == "authorizationResult")
            .expect("authorizationResult");

        assert!(field_is_visible("arkret", field, &values));

        values.insert(
            field_value_key("arkret", "runtimeKeyRequest"),
            r#"{"pairing_request_id":"pair-123"}"#.to_owned(),
        );

        assert!(field_is_visible("arkret", field, &values));
    }

    #[test]
    fn arkret_new_channel_replies_by_default_and_preserves_explicit_task_delivery() {
        let fields = arkret_fields();
        let fresh = default_channel_values("arkret", &fields);
        assert_eq!(
            fresh
                .get(&field_value_key("arkret", "deliveryMode"))
                .map(String::as_str),
            Some("interactive_chat")
        );
        let saved = json!({"config": {"deliveryMode": "task_delivery"}});
        let restored = restore_channel_values("arkret", &fields, &saved);
        assert_eq!(
            restored
                .get(&field_value_key("arkret", "deliveryMode"))
                .map(String::as_str),
            Some("task_delivery")
        );
    }

    #[test]
    fn arkret_url_label_tracks_connection_type() {
        let fields = arkret_fields();
        let base_url_field = fields
            .iter()
            .find(|field| field.key == "baseUrl")
            .expect("baseUrl");
        let service_id_field = fields
            .iter()
            .find(|field| field.key == "serviceId")
            .expect("serviceId");
        let mut values = default_channel_values("arkret", &fields);
        insert_controller_account(&mut values);

        assert!(field_is_visible("arkret", base_url_field, &values));
        assert!(field_is_visible("arkret", service_id_field, &values));

        values.insert(field_value_key("arkret", "mode"), "applet".to_owned());
        assert_eq!(
            field_display_label("arkret", base_url_field, &values),
            "Applet URL"
        );
        assert_eq!(
            field_display_placeholder("arkret", base_url_field, &values),
            "https://savfox.example/appservices/arkret/arkret-default"
        );
        assert_eq!(
            field_display_label("arkret", service_id_field, &values),
            "Applet Service DID"
        );
        assert!(!field_display_required("arkret", service_id_field, &values));
    }

    #[test]
    fn arkret_saved_agent_config_does_not_restore_advanced_toggle() {
        let fields = arkret_fields();
        let saved = json!({
            "name": "Arkret",
            "config": {
                "mode": "agent",
                "baseUrl": "https://arkret.example.org",
                "serviceId": "ak:did_core:web:arkret.example.org",
                "agentId": "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                "principalControlRealmId": "ak:realm:01904100-0000-7000-8000-000000000001",
                "principalId": "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                "defaultRealmId": "ak:realm:abc",
                "keyRef": { "kind": "env", "var": "SAVFOX_ARKRET_AGENT_KEY" },
                "authorizedEventRef": "ak:event:01904100-0000-8000-8000-000000000099"
            }
        });

        let restored = restore_channel_values("arkret", &fields, &saved);

        assert!(!restored.contains_key(&field_value_key("arkret", "advanced")));
        assert_eq!(
            restored.get(&field_value_key("arkret", "keyRef")),
            Some(&"{\n  \"kind\": \"env\",\n  \"var\": \"SAVFOX_ARKRET_AGENT_KEY\"\n}".to_owned())
        );
    }

    #[test]
    fn arkret_runtime_enrollment_can_sign_from_target_config_without_authorization_fields() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);

        values.insert(
            field_value_key("arkret", "baseUrl"),
            "https://arkret.example.org".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "serviceId"),
            "ak:did_core:web:arkret.example.org".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "agentId"),
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "principalControlRealmId"),
            "ak:realm:Ac1aCK8aQdnkYImvdH3DFjq4jDCP198pXYWCGzGuVyj5".to_owned(),
        );
        assert!(!arkret_runtime_enrollment_can_sign("arkret", &values));
        values.insert(
            field_value_key("arkret", "authBaseUrl"),
            "https://auth.example/".into(),
        );
        values.insert(field_value_key("arkret","runtimeTarget"),json!({
            "agent_account_id":{"principal_id":"ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG","station_id":"ak:did_core:web:arkret.example.org"},
            "controller_account_id":{"principal_id":"ak:did_core:web:controller.example","station_id":"ak:did_core:web:arkret.example.org"},
            "station_base_url":"https://arkret.example.org",
            "account_authority_base_url":"https://auth.example/",
            "principal_control_realm_id":"ak:realm:Ac1aCK8aQdnkYImvdH3DFjq4jDCP198pXYWCGzGuVyj5",
            "key_id":"runtime-1","controller_device_generation":1,
            "proposed_key_scope":{"actions":["ak.self.agent.resource.get.v1"],"resources":[]}
        }).to_string());
        assert!(arkret_runtime_enrollment_can_sign("arkret", &values));
        assert!(!arkret_runtime_self_can_verify("arkret", &values));
        values.insert(
            field_value_key("arkret", "keyRef"),
            r#"{"kind":"keyring","service":"savfox-arkret","account":"runtime-support"}"#
                .to_owned(),
        );
        values.insert(
            field_value_key("arkret", "verificationMethod"),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "ak:event:01904100-0000-8000-8000-000000000099".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
                .to_string(),
        );
        assert!(!arkret_runtime_self_can_verify("arkret", &values));
        values.insert(
            field_value_key("arkret", "authorityCommitId"),
            arkret_wire::StreamCommitId::from_digest([9; 32]).to_string(),
        );
        assert!(arkret_runtime_self_can_verify("arkret", &values));
    }

    #[test]
    fn arkret_runtime_key_ref_generation_params_use_target_agent_id_and_verified_method() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        insert_controller_account(&mut values);
        values.insert(
            field_value_key("arkret", "agentId"),
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "principalId"),
            "did:webvh:example.org:agents:stale".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "verificationMethod"),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "keyRef"),
            r#"{"kind":"inline_seed_base64","value":"secret"}"#.to_owned(),
        );

        let params = arkret_runtime_key_ref_generation_params("arkret", &values);

        assert_eq!(params["platform"], "arkret");
        assert_eq!(
            params["agent_id"],
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG"
        );
        assert_eq!(
            params["verification_method"],
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1"
        );
        assert!(params.get("keyRef").is_none());
        assert!(params.get("value").is_none());
    }

    #[test]
    fn arkret_agent_patch_rejects_missing_key_ref() {
        let (fields, mut values) = agent_scope_form();
        values.remove(&field_value_key("arkret", "keyRef"));

        let err = build_channel_patch("arkret", &fields, &values).expect_err("missing keyRef");

        assert!(err.contains("local runtime key"));
    }

    #[test]
    fn arkret_account_patch_builds_flat_account_config() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        insert_controller_account(&mut values);
        values.insert(
            field_value_key("arkret", "baseUrl"),
            "https://arkret.example.org".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "serviceId"),
            "ak:did_core:web:arkret.example.org".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "agentId"),
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "principalControlRealmId"),
            "ak:realm:01904100-0000-7000-8000-000000000001".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "principalId"),
            "did:webvh:example.org:agents:stale".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "verificationMethod"),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "keyRef"),
            r#"{"kind":"keyring","service":"savfox-arkret","account":"runtime-support"}"#
                .to_owned(),
        );
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "ak:event:01904100-0000-8000-8000-000000000099".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            serde_json::to_string(
                &savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap(),
            )
            .unwrap(),
        );
        values.insert(
            field_value_key("arkret", "defaultRealmId"),
            "ak:realm:legacy".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "externalAiEndpointConfig"),
            r#"{"provider":"external","model":"agent-model","base_url":"https://ai.example/v1"}"#
                .to_owned(),
        );
        values.insert(
            field_value_key("arkret", "runtimeKeyRequest"),
            r#"{"must":"not be saved"}"#.to_owned(),
        );

        let patch = build_channel_patch("arkret", &fields, &values).expect("patch");

        assert_eq!(patch["mode"], json!("agent"));
        assert_eq!(
            patch["controllerAccountId"],
            json!({
                "principal_id": "ak:did_core:webvh:zControllerScid",
                "station_id": "ak:did_core:web:station.example"
            })
        );
        assert!(patch["listen"].is_null());
        assert!(patch["send"].is_null());
        assert!(patch["deviceId"].is_null());
        assert!(patch["defaultRealmId"].is_null());
        assert!(patch["inksonBootstrap"].is_null());
        assert_eq!(
            patch["requestedScope"],
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
        );
        assert_eq!(patch["baseUrl"], json!("https://arkret.example.org"));
        assert_eq!(
            patch["serviceId"],
            json!("ak:did_core:web:arkret.example.org")
        );
        assert_eq!(
            patch["agentId"],
            json!("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG")
        );
        assert_eq!(
            patch["principalControlRealmId"],
            json!("ak:realm:01904100-0000-7000-8000-000000000001")
        );
        assert_eq!(
            patch["keyRef"],
            json!({
                "kind": "keyring",
                "service": "savfox-arkret",
                "account": "runtime-support"
            })
        );
        assert!(patch["externalAiEndpointConfig"].is_null());
        assert!(patch["runtimeKeyRequest"].is_null());
        assert_eq!(
            patch["authorizedEventRef"],
            json!("ak:event:01904100-0000-8000-8000-000000000099")
        );
        assert!(patch["principalId"].is_null());
        assert!(patch["appletId"].is_null());
        assert!(patch["namespaces"].is_null());
    }

    #[test]
    fn arkret_agent_patch_rejects_principal_only_controller_value() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        values.insert(
            field_value_key("arkret", "controllerAccountId"),
            json!("ak:did_core:web:example.org:users:alice").to_string(),
        );

        let error = build_channel_patch("arkret", &fields, &values)
            .expect_err("controller authority must carry a complete AccountId");
        assert!(error.contains("invalid"));
    }

    #[test]
    fn arkret_account_patch_ignores_hidden_external_ai_endpoint_config() {
        let (fields, mut values) = agent_scope_form();
        values.insert(field_value_key("arkret", "advanced"), "true".to_owned());
        values.insert(
            field_value_key("arkret", "externalAiEndpointConfig"),
            r#""not-object""#.to_owned(),
        );

        let patch = build_channel_patch("arkret", &fields, &values).expect("patch");

        assert!(patch["externalAiEndpointConfig"].is_null());
    }

    #[test]
    fn arkret_agent_patch_rejects_legacy_runtime_key_sources() {
        let (fields, mut values) = agent_scope_form();
        values.insert(
            field_value_key("arkret", "keyRef"),
            r#"{"kind":"env","var":"SAVFOX_ARKRET_AGENT_KEY"}"#.to_owned(),
        );

        let error =
            build_channel_patch("arkret", &fields, &values).expect_err("legacy key must fail");

        assert!(error.contains("kind='keyring'"));
    }

    #[test]
    fn arkret_target_does_not_manufacture_runtime_verification_method() {
        let (fields, mut values) = agent_scope_form();
        values.remove(&field_value_key("arkret", "verificationMethod"));
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "ak:event:01904100-0000-8000-8000-000000000099".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
                .to_string(),
        );

        let error = build_channel_patch("arkret", &fields, &values)
            .expect_err("target core id cannot manufacture a complete DID URL");

        assert!(error.contains("complete runtime verification method DID URL"));
    }

    #[test]
    fn arkret_target_rejects_foreign_verification_method_without_clearing_authorization() {
        let (fields, mut values) = agent_scope_form();
        values.insert(
            field_value_key("arkret", "verificationMethod"),
            "did:webvh:example.org:agents:stale#runtime-1".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "authorizedEventRef"),
            "ak:event:01904100-0000-8000-8000-000000000099".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
                .to_string(),
        );
        values.insert(
            field_value_key("arkret", "requestedScope"),
            json!(savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap())
                .to_string(),
        );

        let error = build_channel_patch("arkret", &fields, &values)
            .expect_err("foreign method must fail closed");

        assert!(error.contains("controller projects to the configured Agent Core ID"));
    }

    #[test]
    fn arkret_applet_patch_builds_structured_namespaces() {
        let fields = arkret_fields();
        let mut values = default_channel_values("arkret", &fields);
        values.insert(field_value_key("arkret", "mode"), "applet".to_owned());
        values.insert(
            field_value_key("arkret", "baseUrl"),
            "https://savfox.example/appservices/arkret/arkret-default".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "serviceId"),
            "ak:did_core:web:slack-bridge.example".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "accessToken"),
            "applet-bearer-1".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "appletId"),
            "ak:applet:21532600-0000-7000-8000-000000000000".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "controllerPrincipalId"),
            "ak:did_core:webvh:zAdminScid".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "arkretServerUrl"),
            "https://arkret.example.org".to_owned(),
        );
        values.insert(field_value_key("arkret", "protocols"), "slack".to_owned());
        values.insert(
            field_value_key("arkret", "namespaceRealms"),
            "slack:team:*:channel:*".to_owned(),
        );
        values.insert(
            field_value_key("arkret", "namespaceHandles"),
            "slack.acme.example/*".to_owned(),
        );

        let patch = build_channel_patch("arkret", &fields, &values).expect("patch");

        assert_eq!(patch["mode"], json!("applet"));
        assert!(patch.get("accessToken").is_none());
        assert!(patch.get("loginChallenge").is_none());
        assert!(patch.get("ghostDidPrefix").is_none());
        assert!(patch.get("bot_account_id").is_none());
        assert!(patch.get("deviceId").is_none());
        assert!(!fields.iter().any(|field| field.key == "bot_account_id"));
        assert_eq!(
            patch["controllerPrincipalId"],
            json!("ak:did_core:webvh:zAdminScid")
        );
        assert!(patch["receiveEvents"].is_null());
        assert!(patch["principalId"].is_null());
        assert!(patch["namespaces"].get("actors").is_none());
        assert!(!fields.iter().any(|field| field.key == "namespaceActors"));
        assert_eq!(
            patch["namespaces"]["handles"][0],
            json!({
                "pattern": "slack.acme.example/*",
                "exclusive": false
            })
        );
    }
}
