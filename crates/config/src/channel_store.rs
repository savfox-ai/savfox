use std::path::{Path, PathBuf};

use savfox_utils::string::normalize_slug;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

const CHANNELS_SUBDIR: &str = "channels";

fn default_router_agent_id() -> String {
    "default".to_owned()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RouteMatchType {
    #[default]
    Peer,
    ParentPeer,
    Guild,
    GuildRoles,
    Team,
    Account,
    Channel,
    Default,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteRule {
    #[serde(default = "default_wildcard_channel")]
    pub channel: String,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub sender: Option<String>,
    pub agent_id: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub role_ids: Vec<String>,
    #[serde(default)]
    pub match_type: RouteMatchType,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteRules {
    #[serde(default = "default_router_agent_id")]
    pub default_agent_id: String,
    #[serde(default)]
    pub rules: Vec<RouteRule>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Router {
    AgentId {
        agent_id: String,
    },
    RouteRules {
        #[serde(default = "default_router_agent_id")]
        default_agent_id: String,
        #[serde(default)]
        rules: Vec<RouteRule>,
    },
}

impl Router {
    #[must_use]
    pub fn from_agent_id(agent_id: impl Into<String>) -> Option<Self> {
        let agent_id = agent_id.into();
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            None
        } else {
            Some(Self::AgentId {
                agent_id: agent_id.to_owned(),
            })
        }
    }

    #[must_use]
    pub fn route_rules(&self) -> Option<RouteRules> {
        match self {
            Self::AgentId { .. } => None,
            Self::RouteRules {
                default_agent_id,
                rules,
            } => Some(RouteRules {
                default_agent_id: default_agent_id.clone(),
                rules: rules.clone(),
            }),
        }
    }
}

fn default_wildcard_channel() -> String {
    "*".to_owned()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessPolicyMode {
    #[default]
    Open,
    Allowlist,
    Denylist,
    Disabled,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelAccessPolicy {
    #[serde(default)]
    pub mode: AccessPolicyMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlist: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denylist: Vec<String>,
}

impl ChannelAccessPolicy {
    /// Check whether a given identifier is permitted by this policy.
    #[must_use]
    pub fn is_allowed(&self, id: &str) -> bool {
        let id = id.trim().to_ascii_lowercase();
        match self.mode {
            AccessPolicyMode::Open => true,
            AccessPolicyMode::Disabled => false,
            AccessPolicyMode::Allowlist => self
                .allowlist
                .iter()
                .any(|entry| entry.trim().to_ascii_lowercase() == id),
            AccessPolicyMode::Denylist => !self
                .denylist
                .iter()
                .any(|entry| entry.trim().to_ascii_lowercase() == id),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelConfig {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub slug: String,
    pub name: String,
    pub enabled: bool,
    pub config: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router: Option<Router>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dm_policy: Option<ChannelAccessPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_policy: Option<ChannelAccessPolicy>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

fn channels_dir(savfox_home: &Path) -> PathBuf {
    savfox_home.join(CHANNELS_SUBDIR)
}

fn is_json_file(path: &Path) -> bool {
    path.extension().map(|e| e == "json").unwrap_or(false)
}

fn normalize_channel_name(raw: &str) -> Option<String> {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let compact = compact.trim();
    if compact.is_empty() {
        None
    } else {
        Some(compact.to_owned())
    }
}

fn resolve_name(raw_name: &str) -> String {
    normalize_channel_name(raw_name).unwrap_or_else(|| "Default".to_owned())
}

fn resolve_slug(name: &str) -> String {
    normalize_slug(name).unwrap_or_else(|| "default".to_owned())
}

/// Canonical file key. A platform alone never identifies an instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelInstanceId(String);

impl ChannelInstanceId {
    pub fn parse(raw: &str) -> std::io::Result<Self> {
        let id = raw.trim().to_ascii_lowercase();
        if !id.contains('-') || normalize_slug(&id).as_ref() != Some(&id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected channel instance id <kind>-<slug>",
            ));
        }
        Ok(Self(id))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn path(&self, home: &Path) -> PathBuf {
        home.join(CHANNELS_SUBDIR).join(format!("{}.json", self.0))
    }

    pub fn check_kind(&self, kind: &str) -> std::io::Result<()> {
        if kind.is_empty()
            || !self
                .0
                .starts_with(&format!("{}-", kind.to_ascii_lowercase()))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "channel id does not match kind",
            ));
        }
        Ok(())
    }
}

fn parse_channel_config(content: &str, path: &Path) -> std::io::Result<ChannelConfig> {
    let config: ChannelConfig = serde_json::from_str(content)?;
    let id = ChannelInstanceId::parse(&config.id)?;
    id.check_kind(&config.kind)?;
    if config.id != id.as_str() || path.file_stem().and_then(|v| v.to_str()) != Some(id.as_str()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "channel id does not match file",
        ));
    }
    Ok(config)
}

pub async fn ensure_channels_dir(savfox_home: &Path) -> std::io::Result<()> {
    let dir = channels_dir(savfox_home);
    if !dir.exists() {
        tokio::fs::create_dir_all(&dir).await?;
        // The directory holds credential files; keep it owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await;
        }
        info!("Created channels directory: {}", dir.display());
    }
    Ok(())
}

pub async fn list_channel_configs(savfox_home: &PathBuf) -> std::io::Result<Vec<ChannelConfig>> {
    let dir = channels_dir(savfox_home);
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut configs = Vec::new();
    let mut entries = tokio::fs::read_dir(&dir).await?;

    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if is_json_file(&path) {
            match tokio::fs::read_to_string(&path).await {
                Ok(content) => match parse_channel_config(&content, &path) {
                    Ok(config) => {
                        configs.push(config);
                    }
                    Err(e) => {
                        warn!("Failed to parse channel config {}: {}", path.display(), e);
                    }
                },
                Err(e) => {
                    warn!("Failed to read channel config {}: {}", path.display(), e);
                }
            }
        }
    }

    configs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(configs)
}

pub async fn list_channel_configs_by_kind(
    home: &PathBuf,
    kind: &str,
) -> std::io::Result<Vec<ChannelConfig>> {
    let mut configs = list_channel_configs(home).await?;
    configs.retain(|config| config.kind.eq_ignore_ascii_case(kind));
    Ok(configs)
}

pub async fn get_channel_config(home: &Path, id: &str) -> std::io::Result<Option<ChannelConfig>> {
    let id = ChannelInstanceId::parse(id)?;
    load_instance(home, &id).await
}

pub async fn load_instance(
    home: &Path,
    id: &ChannelInstanceId,
) -> std::io::Result<Option<ChannelConfig>> {
    let path = id.path(home);
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => parse_channel_config(&content, &path).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

// Lock a stable sibling because atomic replacement changes the JSON file's inode.
// The lock, read, edit and commit live in one blocking task. Cancelling an async
// caller cannot release the lock before a dispatched rename has completed.
async fn edit_instance<T: Send + 'static>(
    home: &Path,
    id: ChannelInstanceId,
    edit: impl FnOnce(&Path, Option<ChannelConfig>) -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    ensure_channels_dir(home).await?;
    let path = id.path(home);
    tokio::task::spawn_blocking(move || {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let previous = match std::fs::read_to_string(&path) {
            Ok(content) => Some(parse_channel_config(&content, &path)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        edit(&path, previous)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Replace a complete instance. Use `merge_channel_config` for partial changes.
pub async fn save_channel_config(
    savfox_home: &PathBuf,
    config: &ChannelConfig,
) -> std::io::Result<()> {
    let id = ChannelInstanceId::parse(&config.id)?;
    id.check_kind(&config.kind)?;
    let mut config = config.clone();
    config.id = id.as_str().to_owned();
    edit_instance(savfox_home, id, move |path, previous| {
        check_previous_kind(previous.as_ref(), &config.kind)?;
        config.kind.make_ascii_lowercase();
        config.name = resolve_name(&config.name);
        config.slug = resolve_slug(&config.name);
        write_config(path, &config)
    })
    .await
}

fn check_previous_kind(previous: Option<&ChannelConfig>, kind: &str) -> std::io::Result<()> {
    if previous.is_some_and(|old| !old.kind.eq_ignore_ascii_case(kind)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot change channel kind",
        ));
    }
    Ok(())
}

fn write_config(target_path: &Path, config: &ChannelConfig) -> std::io::Result<()> {
    let content = serde_json::to_vec_pretty(config)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    // Channel configs hold credentials (bot_token / access_token / app_secret /
    // password). Write atomically with owner-only (0600) permissions so they are
    // not world-readable like a plain `fs::write` (default umask) would leave them.
    savfox_utils::fs::write_atomically(target_path, &content, Some(0o600))?;

    info!("Saved channel config: {}", target_path.display());
    Ok(())
}

pub async fn delete_channel_config(home: &Path, id: &ChannelInstanceId) -> std::io::Result<bool> {
    if !home.join(CHANNELS_SUBDIR).try_exists()? {
        return Ok(false);
    }
    edit_instance(home, id.clone(), |path, previous| {
        if previous.is_none() {
            return Ok(false);
        }
        std::fs::remove_file(path)?;
        info!("Deleted channel config: {}", path.display());
        Ok(true)
    })
    .await
}

/// A non-binding preview. Persist the original patch with `merge_channel_config`.
pub async fn preview_merged_channel_config(
    savfox_home: &PathBuf,
    channel_kind: &str,
    channel_name: &str,
    patch: &Value,
) -> std::io::Result<ChannelConfig> {
    let kind = channel_kind.to_ascii_lowercase();
    let id = ChannelInstanceId::parse(patch.get("id").and_then(Value::as_str).unwrap_or_default())?;
    id.check_kind(&kind)?;
    let existing = load_instance(savfox_home, &id).await?;
    merge_config(existing, id, kind, channel_name, patch)
}

fn merge_config(
    existing: Option<ChannelConfig>,
    id: ChannelInstanceId,
    kind: String,
    channel_name: &str,
    patch: &Value,
) -> std::io::Result<ChannelConfig> {
    check_previous_kind(existing.as_ref(), &kind)?;
    let now = arkret_canonical::Timestamp::now().as_second();

    let initial_name = resolve_name(channel_name);
    let initial_slug = resolve_slug(&initial_name);
    let mut config = existing.unwrap_or(ChannelConfig {
        id: id.0,
        kind: kind.clone(),
        slug: initial_slug,
        name: initial_name,
        enabled: true,
        config: Value::Object(serde_json::Map::new()),
        router: None,
        dm_policy: None,
        group_policy: None,
        created_at: Some(now),
        updated_at: Some(now),
    });

    config.kind = kind;

    if !config.config.is_object() {
        config.config = Value::Object(serde_json::Map::new());
    }

    if let Some(obj) = patch.as_object()
        && let Some(config_obj) = config.config.as_object_mut()
    {
        for (key, value) in obj {
            if key == "agent_id"
                || key == "name"
                || key == "enabled"
                || key == "id"
                || key == "kind"
                || key == "router"
                || key == "dm_policy"
                || key == "group_policy"
            {
                continue;
            }
            if value.is_null() {
                config_obj.remove(key);
            } else {
                config_obj.insert(key.clone(), value.clone());
            }
        }
    }

    if let Some(name) = patch.get("name").and_then(|v| v.as_str()) {
        config.name = name.to_owned();
    } else if config.name.trim().is_empty() {
        config.name = channel_name.to_owned();
    }
    if let Some(enabled) = patch.get("enabled").and_then(|v| v.as_bool()) {
        config.enabled = enabled;
    }
    if let Some(router_value) = patch.get("router") {
        if router_value.is_null() {
            config.router = None;
        } else {
            config.router = Some(
                serde_json::from_value::<Router>(router_value.clone()).map_err(|err| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("invalid channel router payload: {err}"),
                    )
                })?,
            );
        }
    } else if let Some(agent_id) = patch.get("agent_id").and_then(|v| v.as_str()) {
        config.router = Router::from_agent_id(agent_id);
    }
    if let Some(dm_policy_value) = patch.get("dm_policy") {
        if dm_policy_value.is_null() {
            config.dm_policy = None;
        } else {
            config.dm_policy = Some(
                serde_json::from_value::<ChannelAccessPolicy>(dm_policy_value.clone()).map_err(
                    |err| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid dm_policy payload: {err}"),
                        )
                    },
                )?,
            );
        }
    }
    if let Some(group_policy_value) = patch.get("group_policy") {
        if group_policy_value.is_null() {
            config.group_policy = None;
        } else {
            config.group_policy = Some(
                serde_json::from_value::<ChannelAccessPolicy>(group_policy_value.clone()).map_err(
                    |err| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid group_policy payload: {err}"),
                        )
                    },
                )?,
            );
        }
    }
    config.name = resolve_name(&config.name);
    config.slug = resolve_slug(&config.name);

    if config.created_at.is_none() {
        config.created_at = Some(now);
    }
    config.updated_at = Some(now);

    Ok(config)
}

pub async fn merge_channel_config(
    savfox_home: &PathBuf,
    channel_kind: &str,
    channel_name: &str,
    patch: &Value,
) -> std::io::Result<ChannelConfig> {
    merge_channel_config_checked(savfox_home, channel_kind, channel_name, patch, |_| true).await
}

/// Commit a patch prepared from a particular snapshot. Recheck all fields
/// under the write lock because updated_at has only second precision.
/// A missing snapshot means creation must fail if another writer won.
pub async fn merge_channel_config_if_unchanged(
    savfox_home: &Path,
    channel_kind: &str,
    channel_name: &str,
    patch: &Value,
    snapshot: Option<&ChannelConfig>,
) -> std::io::Result<ChannelConfig> {
    let expected = snapshot.cloned();
    merge_channel_config_checked(
        savfox_home,
        channel_kind,
        channel_name,
        patch,
        move |current| current == expected.as_ref(),
    )
    .await
}

async fn merge_channel_config_checked(
    savfox_home: &Path,
    channel_kind: &str,
    channel_name: &str,
    patch: &Value,
    matches_snapshot: impl FnOnce(Option<&ChannelConfig>) -> bool + Send + 'static,
) -> std::io::Result<ChannelConfig> {
    let kind = channel_kind.to_ascii_lowercase();
    let id = ChannelInstanceId::parse(patch.get("id").and_then(Value::as_str).unwrap_or_default())?;
    id.check_kind(&kind)?;
    let patch = patch.clone();
    let channel_name = channel_name.to_owned();
    edit_instance(savfox_home, id.clone(), move |path, previous| {
        if !matches_snapshot(previous.as_ref()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "channel changed while preparing the update. Reload the channel and retry",
            ));
        }
        let config = merge_config(previous, id, kind, &channel_name, &patch)?;
        write_config(path, &config)?;
        Ok(config)
    })
    .await
}

#[must_use]
pub fn channel_config_to_json(config: &ChannelConfig) -> Value {
    serde_json::to_value(config).unwrap_or(Value::Null)
}

#[must_use]
pub fn channel_configs_to_json(configs: &[ChannelConfig]) -> Value {
    serde_json::to_value(configs).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn list_json_files(dir: &PathBuf) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
            return out;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if is_json_file(&path) {
                out.push(path);
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn snapshot_save_cannot_restore_a_rotated_secret_or_recreate_a_deleted_channel() {
        let home = std::env::temp_dir().join(format!("savfox-snapshot-{}", uuid::Uuid::new_v4()));
        let patch = json!({"id":"matrix-a","token":"old"});
        let initial = merge_channel_config_if_unchanged(&home, "matrix", "Original", &patch, None)
            .await
            .unwrap();
        let mut rotated = initial.clone();
        rotated.config["token"] = json!("new");
        save_channel_config(&home, &rotated).await.unwrap();

        for expected in [None, Some(&initial)] {
            let err =
                merge_channel_config_if_unchanged(&home, "matrix", "Original", &patch, expected)
                    .await
                    .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        }
        let current = get_channel_config(&home, "matrix-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.config["token"], "new");
        let change = json!({"id":"matrix-a", "enabled":false});
        let updated =
            merge_channel_config_if_unchanged(&home, "matrix", "Original", &change, Some(&current))
                .await
                .unwrap();
        assert!(!updated.enabled);
        let id = ChannelInstanceId::parse("matrix-a").unwrap();
        assert!(delete_channel_config(&home, &id).await.unwrap());
        let err =
            merge_channel_config_if_unchanged(&home, "matrix", "Original", &patch, Some(&updated))
                .await
                .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(load_instance(&home, &id).await.unwrap().is_none());
        tokio::fs::remove_dir_all(home).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_changes_keep_disjoint_fields() {
        let home = std::env::temp_dir().join(format!("savfox-merge-{}", uuid::Uuid::new_v4()));
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..16 {
            let home = home.clone();
            tasks.spawn(async move {
                let patch = json!({"id":"matrix-a", format!("field{i}"): i});
                merge_channel_config(&home, "matrix", "Original", &patch).await
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap().unwrap();
        }
        let config = get_channel_config(&home, "matrix-a")
            .await
            .unwrap()
            .unwrap();
        for i in 0..16 {
            assert_eq!(config.config[format!("field{i}")], i);
        }
        tokio::fs::remove_dir_all(home).await.unwrap();
    }

    #[tokio::test]
    async fn mutations_require_an_exact_instance_in_either_creation_order() {
        for order in [["matrix-a", "matrix-b"], ["matrix-b", "matrix-a"]] {
            let home =
                std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
            for id in order {
                merge_channel_config(&home, "matrix", "Same", &json!({"id":id}))
                    .await
                    .unwrap();
            }
            for invalid in ["matrix", "", "../matrix-a", "matrix/a"] {
                assert!(ChannelInstanceId::parse(invalid).is_err());
                assert!(
                    merge_channel_config(&home, "matrix", "Same", &json!({"id":invalid}))
                        .await
                        .is_err()
                );
            }
            assert_eq!(
                list_channel_configs_by_kind(&home, "matrix")
                    .await
                    .unwrap()
                    .len(),
                2
            );
            let id = ChannelInstanceId::parse(" MATRIX-A ").unwrap();
            assert!(delete_channel_config(&home, &id).await.unwrap());
            assert!(!delete_channel_config(&home, &id).await.unwrap());
            let other = get_channel_config(&home, "matrix-b")
                .await
                .unwrap()
                .unwrap();
            tokio::fs::copy(home.join("channels/matrix-b.json"), id.path(&home))
                .await
                .unwrap();
            assert!(load_instance(&home, &id).await.is_err());
            assert!(delete_channel_config(&home, &id).await.is_err());
            assert!(
                save_channel_config(
                    &home,
                    &ChannelConfig {
                        id: "matrix-a".into(),
                        ..other
                    }
                )
                .await
                .is_err()
            );
            assert_eq!(list_channel_configs(&home).await.unwrap().len(), 1);
            tokio::fs::remove_dir_all(home).await.unwrap();
        }
    }

    #[tokio::test]
    async fn channel_files_use_id_names_and_lookup_by_id() {
        let home =
            std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
        let config = ChannelConfig {
            id: "matrix-matrix".to_owned(),
            kind: "matrix".to_owned(),
            slug: String::new(),
            name: "Matrix".to_owned(),
            enabled: true,
            config: json!({
                "homeserver": "http://127.0.0.1:6006",
                "userId": "@bot:127.0.0.1:6006"
            }),
            router: None,
            dm_policy: None,
            group_policy: None,
            created_at: Some(1),
            updated_at: Some(1),
        };

        save_channel_config(&home, &config).await.expect("save");
        let channels = home.join(CHANNELS_SUBDIR);
        let files = list_json_files(&channels).await;
        assert_eq!(files.len(), 1);
        let file_name = files[0]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(file_name, "matrix-matrix.json");

        let loaded = get_channel_config(&home, "matrix-matrix")
            .await
            .expect("lookup")
            .expect("exists");
        assert_eq!(loaded.id, "matrix-matrix");
        assert_eq!(loaded.kind, "matrix");
        assert_eq!(
            loaded
                .config
                .get("homeserver")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
            "http://127.0.0.1:6006"
        );

        let deleted = delete_channel_config(&home, &ChannelInstanceId::parse(&loaded.id).unwrap())
            .await
            .expect("delete");
        assert!(deleted);
        let files_after = list_json_files(&channels).await;
        assert!(files_after.is_empty());

        let _ = tokio::fs::remove_dir_all(&home).await;
    }

    #[tokio::test]
    async fn save_channel_preserves_instance_id_when_name_changes() {
        let home =
            std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
        let channels = home.join(CHANNELS_SUBDIR);

        let first = ChannelConfig {
            id: "matrix-primary-matrix".to_owned(),
            kind: "matrix".to_owned(),
            slug: String::new(),
            name: "Primary Matrix".to_owned(),
            enabled: true,
            config: json!({ "homeserver": "http://127.0.0.1:6006" }),
            router: None,
            dm_policy: None,
            group_policy: None,
            created_at: Some(1),
            updated_at: Some(1),
        };
        save_channel_config(&home, &first)
            .await
            .expect("save first");

        let mut files = list_json_files(&channels).await;
        assert_eq!(files.len(), 1);
        let first_name = files[0]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(first_name, "matrix-primary-matrix.json");

        let second = ChannelConfig {
            id: "matrix-primary-matrix".to_owned(),
            kind: "matrix".to_owned(),
            slug: String::new(),
            name: "Renamed Matrix".to_owned(),
            enabled: true,
            config: json!({ "homeserver": "http://127.0.0.1:6006" }),
            router: None,
            dm_policy: None,
            group_policy: None,
            created_at: Some(1),
            updated_at: Some(2),
        };
        save_channel_config(&home, &second)
            .await
            .expect("save second");

        files = list_json_files(&channels).await;
        assert_eq!(files.len(), 1);
        let second_name = files[0]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(second_name, "matrix-primary-matrix.json");

        let loaded = get_channel_config(&home, &second.id)
            .await
            .expect("lookup by id")
            .expect("config should exist");
        assert_eq!(loaded.id, "matrix-primary-matrix");
        assert_eq!(loaded.name, "Renamed Matrix");

        let _ = tokio::fs::remove_dir_all(&home).await;
    }

    #[tokio::test]
    async fn merge_channel_preserves_instance_id_when_name_changes() {
        let home =
            std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
        let first = merge_channel_config(
            &home,
            "Matrix",
            "Primary Matrix",
            &json!({ "id": "matrix-primary-matrix", "homeserver": "http://127.0.0.1:6006" }),
        )
        .await
        .expect("merge first");

        let renamed = merge_channel_config(
            &home,
            "Matrix",
            "Renamed Matrix",
            &json!({
                "id": first.id,
                "name": "Renamed Matrix",
                "homeserver": "http://127.0.0.1:6006"
            }),
        )
        .await
        .expect("merge rename");

        assert_eq!(renamed.id, "matrix-primary-matrix");
        assert_eq!(renamed.slug, "renamed-matrix");
        assert_eq!(renamed.name, "Renamed Matrix");
        let files = list_json_files(&home.join(CHANNELS_SUBDIR)).await;
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].file_name().and_then(|name| name.to_str()),
            Some("matrix-primary-matrix.json")
        );

        let _ = tokio::fs::remove_dir_all(&home).await;
    }

    #[tokio::test]
    async fn merge_channel_keeps_explicit_id_and_lists_by_kind() {
        let home =
            std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
        let merged = merge_channel_config(
            &home,
            "Matrix",
            "My Matrix Home",
            &json!({ "id": "matrix-my-matrix-home", "homeserver": "http://127.0.0.1:6006" }),
        )
        .await
        .expect("merge");

        assert_eq!(merged.kind, "matrix");
        assert_eq!(merged.id, "matrix-my-matrix-home");
        assert_eq!(merged.name, "My Matrix Home");

        let by_kind = list_channel_configs_by_kind(&home, "matrix").await.unwrap();
        assert_eq!(by_kind.len(), 1);
        assert_eq!(by_kind[0].id, "matrix-my-matrix-home");

        let by_id = get_channel_config(&home, "matrix-my-matrix-home")
            .await
            .expect("lookup by id")
            .expect("config should exist");
        assert_eq!(by_id.kind, "matrix");

        let _ = tokio::fs::remove_dir_all(&home).await;
    }

    #[tokio::test]
    async fn merge_channel_allows_multiple_configs_for_same_kind() {
        let home =
            std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
        let channels = home.join(CHANNELS_SUBDIR);

        let first = merge_channel_config(
            &home,
            "Matrix",
            "Primary Matrix",
            &json!({ "id":"matrix-primary-matrix", "homeserver": "http://127.0.0.1:6006", "groups": "!room-a:example.org" }),
        )
        .await
        .expect("merge first");
        let second = merge_channel_config(
            &home,
            "Matrix",
            "Backup Matrix",
            &json!({ "id": "matrix-backup-matrix", "homeserver": "http://127.0.0.1:7007", "groups": "!room-b:example.org" }),
        )
        .await
        .expect("merge second");

        assert_ne!(first.id, second.id);

        let files = list_json_files(&channels).await;
        assert_eq!(files.len(), 2);

        let loaded_first = get_channel_config(&home, &first.id)
            .await
            .expect("get first")
            .expect("first exists");
        let loaded_second = get_channel_config(&home, &second.id)
            .await
            .expect("get second")
            .expect("second exists");
        assert_eq!(loaded_first.kind, "matrix");
        assert_eq!(loaded_second.kind, "matrix");

        let _ = tokio::fs::remove_dir_all(&home).await;
    }

    #[test]
    fn access_policy_open_allows_everything() {
        let policy = ChannelAccessPolicy {
            mode: AccessPolicyMode::Open,
            allowlist: vec![],
            denylist: vec![],
        };
        assert!(policy.is_allowed("anyone"));
        assert!(policy.is_allowed(""));
    }

    #[test]
    fn access_policy_disabled_blocks_everything() {
        let policy = ChannelAccessPolicy {
            mode: AccessPolicyMode::Disabled,
            allowlist: vec![],
            denylist: vec![],
        };
        assert!(!policy.is_allowed("anyone"));
    }

    #[test]
    fn access_policy_allowlist_permits_only_listed() {
        let policy = ChannelAccessPolicy {
            mode: AccessPolicyMode::Allowlist,
            allowlist: vec!["Alice".to_owned(), "bob".to_owned()],
            denylist: vec![],
        };
        assert!(policy.is_allowed("alice"));
        assert!(policy.is_allowed("Bob"));
        assert!(!policy.is_allowed("charlie"));
    }

    #[test]
    fn access_policy_denylist_blocks_listed() {
        let policy = ChannelAccessPolicy {
            mode: AccessPolicyMode::Denylist,
            allowlist: vec![],
            denylist: vec!["spammer".to_owned()],
        };
        assert!(!policy.is_allowed("Spammer"));
        assert!(policy.is_allowed("normal_user"));
    }

    #[tokio::test]
    async fn merge_channel_config_persists_policies() {
        let home =
            std::env::temp_dir().join(format!("savfox-channel-store-{}", uuid::Uuid::new_v4()));
        let merged = merge_channel_config(
            &home,
            "telegram",
            "My Telegram",
            &json!({ "id": "telegram-my-telegram",
                "bot_token": "123:ABC",
                "dm_policy": {
                    "mode": "allowlist",
                    "allowlist": ["user_a", "user_b"]
                },
                "group_policy": {
                    "mode": "disabled"
                }
            }),
        )
        .await
        .expect("merge");

        assert!(merged.dm_policy.is_some());
        let dm = merged.dm_policy.unwrap();
        assert_eq!(dm.mode, AccessPolicyMode::Allowlist);
        assert_eq!(dm.allowlist, vec!["user_a", "user_b"]);

        assert!(merged.group_policy.is_some());
        let grp = merged.group_policy.unwrap();
        assert_eq!(grp.mode, AccessPolicyMode::Disabled);

        let loaded = get_channel_config(&home, &merged.id)
            .await
            .expect("lookup")
            .expect("exists");
        assert!(loaded.dm_policy.is_some());
        assert!(loaded.group_policy.is_some());

        let _ = tokio::fs::remove_dir_all(&home).await;
    }
}
