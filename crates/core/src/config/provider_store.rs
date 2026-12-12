use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, Utc};
use savfox_app_server_protocol::AuthMode;
use savfox_utils::string::normalize_slug;
pub use savfox_utils::string::slugify_account_id;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model_provider_info::{ModelProviderInfo, built_in_model_providers};
use crate::token_data::TokenData;

pub const PROVIDER_STORE_FILE_VERSION: u32 = 2;
const PROVIDER_MODELS_DIR_NAME: &str = "models";

fn default_provider_file_version() -> u32 {
    PROVIDER_STORE_FILE_VERSION
}

fn default_auth_type() -> String {
    "api_key".to_owned()
}

/// Persisted provider store file under `SAVFOX_HOME/models/<id>.json`.
///
/// Each file represents a single provider account. The `id` is the unique
/// account identifier (e.g. `"openai-work"`) used as the filename stem and
/// as a synthetic provider id for model routing. The underlying `provider_id`
/// (e.g. `"openai"`) determines wire protocol, base URL defaults, etc.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct ProviderStoreFile {
    #[serde(default = "default_provider_file_version")]
    pub version: u32,
    /// Unique account identifier.
    #[serde(default)]
    pub id: String,
    /// Normalized slug derived from `name` (e.g. "work-account").
    /// `id` is `{provider_id}-{slug}` when slug is non-empty.
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub auth: Option<ProviderStoreAuth>,
    #[serde(default)]
    pub disabled_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<Value>,
    /// Timestamp of the last successful remote model fetch for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_fetched_at: Option<DateTime<Utc>>,
}

impl ProviderStoreFile {
    pub fn empty(provider_id: impl Into<String>) -> Self {
        let pid = provider_id.into();
        Self {
            id: pid.clone(),
            provider_id: pid,
            ..Self::default()
        }
    }

    /// Return the effective account id: the explicit `id` field if non-empty,
    /// otherwise fall back to `provider_id`.
    #[must_use]
    pub fn account_id(&self) -> &str {
        let id = self.id.trim();
        if id.is_empty() {
            self.provider_id.trim()
        } else {
            id
        }
    }

    /// Strip provider prefixes from each disabled-model entry and drop any
    /// empty / whitespace-only entries. Idempotent — safe to call on read,
    /// before write, and after a user mutation.
    pub fn normalize_disabled_models(&mut self) {
        self.disabled_models = self
            .disabled_models
            .iter()
            .filter_map(|raw| {
                let slug = match raw.trim().split_once('/') {
                    Some((prefix, slug))
                        if prefix.eq_ignore_ascii_case(self.account_id())
                            || prefix.eq_ignore_ascii_case(&self.provider_id) =>
                    {
                        slug
                    }
                    _ => raw,
                };
                trim_nonempty(slug)
            })
            .collect();
    }
}

impl Default for ProviderStoreFile {
    fn default() -> Self {
        Self {
            version: PROVIDER_STORE_FILE_VERSION,
            id: String::new(),
            provider_id: String::new(),
            name: String::new(),
            slug: String::new(),
            auth: None,
            disabled_models: Vec::new(),
            models: Vec::new(),
            models_fetched_at: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct ProviderStoreAuth {
    #[serde(rename = "type", default = "default_auth_type")]
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,
}

impl Default for ProviderStoreAuth {
    fn default() -> Self {
        Self {
            auth_type: default_auth_type(),
            env_key: None,
            api_key: None,
            auth_mode: None,
            tokens: None,
            last_refresh: None,
        }
    }
}

fn trim_nonempty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn env_var_looks_like_secret(env_var: &str) -> bool {
    let env_var = env_var.to_ascii_uppercase();
    env_var.contains("API_KEY") || env_var.contains("TOKEN") || env_var.ends_with("_KEY")
}

#[must_use]
pub fn provider_models_store_dir(savfox_home: &Path) -> PathBuf {
    savfox_home.join(PROVIDER_MODELS_DIR_NAME)
}

/// Defense-in-depth: account ids are used directly as filenames, and some flow
/// from untrusted RPC input (`provider_id` on model import). Collapse to the
/// final path component and keep only filename-safe chars so a value like
/// `../../etc/foo` can never escape the models directory.
fn sanitize_account_component(account_id: &str) -> String {
    let last = Path::new(account_id.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let safe: String = last
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let safe = safe.trim_matches('.');
    if safe.is_empty() {
        "_invalid".to_owned()
    } else {
        safe.to_owned()
    }
}

#[must_use]
pub fn provider_store_path(savfox_home: &Path, account_id: &str) -> PathBuf {
    let component = sanitize_account_component(account_id);
    provider_models_store_dir(savfox_home).join(format!("{component}.json"))
}

/// Normalize a human-readable name into a URL/filename-safe slug.
///
/// Lowercases, replaces non-alphanumeric chars with hyphens, collapses
/// consecutive hyphens, and trims leading/trailing hyphens.
/// Check whether an account id already has a corresponding store file on disk.
#[must_use]
pub fn account_id_exists(savfox_home: &Path, account_id: &str) -> bool {
    provider_store_path(savfox_home, account_id).exists()
}

/// List all provider store files found in `SAVFOX_HOME/models/*.json`.
pub fn list_provider_store_files(savfox_home: &Path) -> Vec<ProviderStoreFile> {
    let dir = provider_models_store_dir(savfox_home);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let id_from_filename = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .unwrap_or("");
        if id_from_filename.is_empty() {
            continue;
        }
        if let Ok(Some(file)) = load_provider_store_file(savfox_home, id_from_filename) {
            files.push(file);
        }
    }
    files
}

/// Only a missing file is an absent account. A damaged or incompatible file
/// must never become the starting point for a new account.
pub fn load_provider_store_file(
    savfox_home: &Path,
    account_id: &str,
) -> io::Result<Option<ProviderStoreFile>> {
    if sanitize_account_component(account_id) != account_id {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid account id",
        ));
    }
    let data = match std::fs::read_to_string(provider_store_path(savfox_home, account_id)) {
        Ok(data) => data,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    // Avoid echoing credential fields from serde diagnostics back to RPC callers.
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid provider account file");
    if !data.trim_start().starts_with('{') {
        return Err(invalid());
    }
    let mut file: ProviderStoreFile = serde_json::from_str(&data).map_err(|_| invalid())?;
    if file.version != PROVIDER_STORE_FILE_VERSION
        || !file.account_id().eq_ignore_ascii_case(account_id)
    {
        return Err(invalid());
    }
    file.normalize_disabled_models();
    Ok(Some(file))
}

/// Per-account-id lock serializing the load→mutate→save critical section so
/// concurrent writers within this process (e.g. two `models.import` RPC calls)
/// don't lose each other's updates. NOTE: this is intra-process only; a separate
/// process (e.g. the TUI) writing the same account concurrently would still need
/// an OS file lock — acceptable since the gateway server is the primary writer.
fn provider_store_lock(account_id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(sanitize_account_component(account_id).to_ascii_lowercase())
            .or_default(),
    )
}

/// Serialize all account changes, including credential refreshes, with the
/// same lock and atomic writer. Taking an existing account removes its file.
pub(crate) fn modify_provider_store_file<T>(
    savfox_home: &Path,
    account_id: &str,
    modify: impl FnOnce(&mut Option<ProviderStoreFile>) -> io::Result<T>,
) -> io::Result<T> {
    let lock = provider_store_lock(account_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut account = load_provider_store_file(savfox_home, account_id)?;
    let existed = account.is_some();
    let result = modify(&mut account)?;
    let Some(file) = account else {
        if existed {
            std::fs::remove_file(provider_store_path(savfox_home, account_id))?;
        }
        return Ok(result);
    };
    let dir = provider_models_store_dir(savfox_home);
    std::fs::create_dir_all(&dir)?;
    let path = provider_store_path(savfox_home, account_id);
    let data = serde_json::to_string_pretty(&file).map_err(std::io::Error::other)?;
    // Credentials (API keys / OAuth tokens) live in this file — write atomically
    // with 0600 so they are never world-readable, matching `auth/storage.rs`.
    savfox_utils::fs::write_atomically(&path, data.as_bytes(), Some(0o600))?;
    Ok(result)
}

/// Return the removed account so runtime credentials can be invalidated after commit.
pub fn remove_provider_account(
    savfox_home: &Path,
    account_id: &str,
) -> io::Result<Option<ProviderStoreFile>> {
    modify_provider_store_file(savfox_home, account_id, |account| Ok(account.take()))
}

#[must_use]
pub fn read_provider_store_api_key(savfox_home: &Path, provider_id: &str) -> Option<String> {
    load_provider_store_file(savfox_home, provider_id)
        .ok()??
        .auth
        .and_then(|auth| auth.api_key)
        .and_then(|api_key| trim_nonempty(&api_key))
}

#[must_use]
pub fn has_provider_store_configuration(savfox_home: &Path) -> bool {
    let dir = provider_models_store_dir(savfox_home);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };

    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            return false;
        }

        // Onboarding only needs to detect existing setup, including an
        // expired or incomplete credential that the user may need to repair.
        let Some(json) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|data| serde_json::from_str::<Value>(&data).ok())
        else {
            return false;
        };
        json.get("models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty())
            || json
                .get("auth")
                .and_then(Value::as_object)
                .is_some_and(|auth| !auth.is_empty())
    })
}

pub fn provider_env_key_for_store(
    provider_id: &str,
    provider: &ModelProviderInfo,
) -> Option<String> {
    if let Some(env_key) = provider.env_key.as_deref().and_then(trim_nonempty) {
        return Some(env_key);
    }

    if let Some(env_headers) = &provider.env_http_headers {
        let mut env_keys: Vec<String> = env_headers
            .values()
            .filter_map(|env_key| trim_nonempty(env_key))
            .collect();
        env_keys.sort();
        env_keys.dedup();

        if let Some(env_key) = env_keys
            .iter()
            .find(|env_key| env_var_looks_like_secret(env_key))
        {
            return Some(env_key.clone());
        }
        if let Some(env_key) = env_keys.first() {
            return Some(env_key.clone());
        }
    }

    match provider_id.trim().to_ascii_lowercase().as_str() {
        "openai" => Some("OPENAI_API_KEY".to_owned()),
        "anthropic" => Some("ANTHROPIC_API_KEY".to_owned()),
        _ => None,
    }
}

/// Refresh the store for the connection used for discovery, if it exists.
/// Other accounts on the same provider can have a different model entitlement.
pub fn update_provider_store_models(
    savfox_home: &Path,
    account_id: &str,
    models: &[Value],
) -> std::io::Result<()> {
    modify_provider_store_file(savfox_home, account_id, |account| {
        if let Some(file) = account {
            file.models = models.to_vec();
            file.models_fetched_at = Some(Utc::now());
        }
        Ok(())
    })
}

/// Replace one account's snapshot. Returns whether an existing account was replaced.
pub fn persist_provider_connection(
    savfox_home: &Path,
    account_id: &str,
    provider_id: &str,
    account_name: &str,
    models: &[Value],
    env_key: Option<&str>,
    api_key: Option<&str>,
) -> io::Result<bool> {
    modify_provider_store_file(savfox_home, account_id, |account| {
        let overwriting = account.is_some();
        let file = account.get_or_insert_with(|| ProviderStoreFile::empty(provider_id));
        if !file.provider_id.is_empty() && !file.provider_id.eq_ignore_ascii_case(provider_id) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "account belongs to another provider",
            ));
        }
        file.version = PROVIDER_STORE_FILE_VERSION;
        file.id = account_id.to_owned();
        file.provider_id = provider_id.to_owned();
        file.name = if account_name.trim().is_empty() {
            provider_id.to_owned()
        } else {
            account_name.trim().to_owned()
        };
        // slug = normalized(name), always derived from the effective name
        file.slug = normalize_slug(&file.name).unwrap_or_default();
        file.models = models.to_vec();
        file.models_fetched_at = (!models.is_empty()).then(Utc::now);

        if let Some(api_key) = api_key.and_then(trim_nonempty) {
            file.auth = Some(ProviderStoreAuth {
                auth_type: "api_key".to_owned(),
                env_key: env_key.and_then(trim_nonempty),
                api_key: Some(api_key),
                ..ProviderStoreAuth::default()
            });
        }

        Ok(overwriting)
    })
}

/// When `removed_account_id` was the active default provider, pick another
/// available provider and persist the change to `config.toml`.
///
/// Preference order for the replacement:
/// 1. Store-based providers (they have auth / models on disk).
/// 2. Built-in providers.
///
/// This is a best-effort operation: if the config cannot be read or the
/// removed provider was not the default, this is a no-op.
pub fn fallback_default_provider_if_removed(savfox_home: &Path, removed_account_id: &str) {
    use savfox_config::CONFIG_TOML_FILE;

    // 1. Read config.toml to see if the removed provider is actually the default.
    let config_path = savfox_home.join(CONFIG_TOML_FILE);
    let contents = match std::fs::read_to_string(&config_path) {
        Ok(c) => c,
        Err(_) => return, // No config file — nothing to fix.
    };
    let cfg: crate::config::ConfigToml = match toml::from_str(&contents) {
        Ok(c) => c,
        Err(_) => return,
    };

    // Determine the currently configured provider id.
    let effective_provider: Option<String> = cfg
        .model_provider
        .clone()
        .or_else(|| cfg.model.as_ref().and_then(|m| m.normalized_provider()));

    // If no provider is configured explicitly, there is nothing stale to fix.
    let effective_provider = match effective_provider {
        Some(p) => p,
        None => return,
    };

    if !effective_provider.eq_ignore_ascii_case(removed_account_id) {
        return; // The removed provider is not the default — nothing to do.
    }

    // 2. Collect available providers and pick a replacement. Prefer store-based providers (they
    //    have auth) over bare built-ins.
    let store_files = list_provider_store_files(savfox_home);
    for file in &store_files {
        if !file.id.eq_ignore_ascii_case(removed_account_id)
            && (!file.models.is_empty() || file.auth.is_some())
        {
            apply_provider_fallback(savfox_home, &file.id);
            return;
        }
    }

    // Fallback to any built-in provider that isn't the removed one.
    let builtins = built_in_model_providers();
    for key in builtins.keys() {
        if !key.eq_ignore_ascii_case(removed_account_id) {
            apply_provider_fallback(savfox_home, key);
            return;
        }
    }

    // No providers left — clear config so next load picks whatever is
    // available at that point.
    let edits = vec![
        crate::config::edit::ConfigEdit::ClearPath {
            segments: vec!["model_provider".to_owned()],
        },
        crate::config::edit::ConfigEdit::ClearPath {
            segments: vec!["model".to_owned()],
        },
    ];
    let _ = crate::config::edit::ConfigEditsBuilder::new(savfox_home)
        .with_edits(edits)
        .apply_blocking();
}

/// Write a new default provider (and clear the model selection) to config.toml.
fn apply_provider_fallback(savfox_home: &Path, new_provider_id: &str) {
    use toml_edit::value;

    let edits = vec![
        crate::config::edit::ConfigEdit::SetPath {
            segments: vec!["model_provider".to_owned()],
            value: value(new_provider_id),
        },
        // Clear the model selection so the system can pick the default
        // model for the new provider on next load.
        crate::config::edit::ConfigEdit::ClearPath {
            segments: vec!["model".to_owned()],
        },
    ];
    let _ = crate::config::edit::ConfigEditsBuilder::new(savfox_home)
        .with_edits(edits)
        .apply_blocking();
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn provider_store_path_cannot_escape_models_dir() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        let models_dir = provider_models_store_dir(savfox_home);

        // Traversal / absolute-path attempts must stay inside the models dir.
        for malicious in [
            "../../etc/passwd",
            "..\\..\\windows\\system32\\foo",
            "/etc/cron.d/evil",
            "a/b/c",
            "..",
            "",
        ] {
            let path = provider_store_path(savfox_home, malicious);
            assert_eq!(
                path.parent(),
                Some(models_dir.as_path()),
                "{malicious:?} escaped the models dir: {path:?}"
            );
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some("json"));
        }

        // Normal account ids are preserved verbatim.
        assert_eq!(
            provider_store_path(savfox_home, "openai-work"),
            models_dir.join("openai-work.json")
        );
    }

    #[test]
    fn account_id_exists_check() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        assert!(!account_id_exists(savfox_home, "openai-work"));

        let dir = provider_models_store_dir(savfox_home);
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(dir.join("openai-work.json"), "{}").expect("write file");
        assert!(account_id_exists(savfox_home, "openai-work"));
    }

    #[test]
    fn only_missing_accounts_can_be_created() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let path = provider_store_path(home.path(), "openai");
        assert!(load_provider_store_file(home.path(), "openai")?.is_none());
        update_provider_store_models(home.path(), "openai", &[json!({"id":"test"})])?;
        assert!(!path.exists());

        let import = || {
            persist_provider_connection(home.path(), "openai", "openai", "OpenAI", &[], None, None)
        };
        std::fs::create_dir_all(&path)?;
        assert!(import().is_err());
        assert!(path.is_dir());
        std::fs::remove_dir(&path)?;
        for damaged in [
            "{",
            "[]",
            "{}",
            r#"{"version":99,"id":"openai"}"#,
            r#"{"id":"different-account","provider_id":"openai"}"#,
            r#"{"id":"openai","provider_id":"openai","auth":{"api_key":123}}"#,
        ] {
            std::fs::write(&path, damaged)?;
            assert_eq!(import().unwrap_err().kind(), ErrorKind::InvalidData);
            assert!(update_provider_store_models(home.path(), "openai", &[]).is_err());
            assert!(remove_provider_account(home.path(), "openai").is_err());
            assert_eq!(std::fs::read_to_string(&path)?, damaged);
            assert!(list_provider_store_files(home.path()).is_empty());
        }
        Ok(())
    }

    #[test]
    fn replacing_and_refreshing_models_keeps_account_credentials_and_disabled_slugs()
    -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let account = "openai-work";
        let initial = [json!({"id":"a"}), json!({"id":"b"})];
        assert!(!persist_provider_connection(
            home.path(),
            account,
            "openai",
            "Work",
            &initial,
            Some("TEST_KEY"),
            Some("secret")
        )?);
        modify_provider_store_file(home.path(), account, |account| {
            account.as_mut().unwrap().disabled_models =
                vec!["openai-work/b".into(), "vendor/model".into()];
            Ok(())
        })?;
        let before = load_provider_store_file(home.path(), account)?.unwrap();
        assert_eq!(before.disabled_models, ["b", "vendor/model"]);
        assert!(persist_provider_connection(
            home.path(),
            account,
            "openai",
            "Work",
            &initial[..1],
            None,
            None
        )?);
        let saved = load_provider_store_file(home.path(), account)?.unwrap();
        assert_eq!(saved.models, initial[..1]);
        assert_eq!(saved.auth, before.auth);
        assert_eq!(saved.disabled_models, before.disabled_models);
        update_provider_store_models(home.path(), account, &initial)?;
        let refreshed = load_provider_store_file(home.path(), account)?.unwrap();
        assert_eq!(refreshed.models, initial);
        assert_eq!(refreshed.auth, before.auth);
        assert_eq!(refreshed.disabled_models, before.disabled_models);
        assert!(refreshed.models_fetched_at.is_some());
        Ok(())
    }

    #[test]
    fn persist_provider_connection_marks_imported_models_fresh() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let models = vec![json!({
            "id": "anthropic/claude-test",
            "name": "Claude Test",
        })];

        persist_provider_connection(
            tmp.path(),
            "anthropic",
            "anthropic",
            "Anthropic",
            &models,
            Some("ANTHROPIC_API_KEY"),
            Some("test-key"),
        )
        .expect("persist provider connection");

        let stored = load_provider_store_file(tmp.path(), "anthropic")
            .unwrap()
            .unwrap();
        assert_eq!(stored.models, models);
        assert!(
            stored.models_fetched_at.is_some(),
            "a successful connection import should be a fresh catalog source"
        );
    }

    #[test]
    fn list_provider_store_files_returns_all() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        let dir = provider_models_store_dir(savfox_home);
        std::fs::create_dir_all(&dir).expect("create dir");

        std::fs::write(
            dir.join("openai.json"),
            r#"{"version":2,"provider_id":"openai","name":"OpenAI","disabled_models":[]}"#,
        )
        .expect("write");
        std::fs::write(
            dir.join("openai-work.json"),
            r#"{"version":2,"id":"openai-work","provider_id":"openai","name":"Work","disabled_models":[]}"#,
        )
        .expect("write");

        let files = list_provider_store_files(savfox_home);
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn fallback_noop_when_removed_provider_is_not_default() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        std::fs::write(
            savfox_home.join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .expect("write config");

        // Removing "anthropic" should not change config since default is "openai".
        fallback_default_provider_if_removed(savfox_home, "anthropic");

        let contents = std::fs::read_to_string(savfox_home.join("config.toml")).expect("read");
        assert!(
            contents.contains("model_provider = \"openai\""),
            "config should remain unchanged"
        );
    }

    #[test]
    fn fallback_prefers_store_provider_over_builtin() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        std::fs::write(
            savfox_home.join("config.toml"),
            "model_provider = \"openai-lucas\"\n",
        )
        .expect("write config");

        // Create another store-based provider so it can be picked.
        let dir = provider_models_store_dir(savfox_home);
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(
            dir.join("openai-work.json"),
            r#"{"version":2,"id":"openai-work","provider_id":"openai","name":"Work","auth":{"type":"api_key","api_key":"sk-test"},"disabled_models":[],"models":[]}"#,
        )
        .expect("write store");

        fallback_default_provider_if_removed(savfox_home, "openai-lucas");

        let contents = std::fs::read_to_string(savfox_home.join("config.toml")).expect("read");
        assert!(
            contents.contains("model_provider = \"openai-work\""),
            "should fall back to store-based provider, got: {contents}"
        );
    }

    #[test]
    fn fallback_uses_builtin_when_no_store_providers() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        std::fs::write(
            savfox_home.join("config.toml"),
            "model_provider = \"openai-lucas\"\n",
        )
        .expect("write config");

        // No store files — should fall back to a built-in provider.
        fallback_default_provider_if_removed(savfox_home, "openai-lucas");

        let contents = std::fs::read_to_string(savfox_home.join("config.toml")).expect("read");
        // Should pick some built-in; must not be the removed one.
        assert!(
            !contents.contains("openai-lucas"),
            "should not keep removed provider, got: {contents}"
        );
        assert!(
            contents.contains("model_provider"),
            "should set a new model_provider, got: {contents}"
        );
    }

    #[test]
    fn fallback_picks_store_provider_when_default_removed() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();
        std::fs::write(
            savfox_home.join("config.toml"),
            "model_provider = \"openai-lucas\"\n",
        )
        .expect("write config");

        // Create a remaining provider store file.
        let dir = provider_models_store_dir(savfox_home);
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(
            dir.join("anthropic-work.json"),
            r#"{"version":2,"id":"anthropic-work","provider_id":"anthropic","name":"Work","auth":{"type":"api_key","api_key":"sk-test"},"disabled_models":[],"models":[]}"#,
        )
        .expect("write store");

        fallback_default_provider_if_removed(savfox_home, "openai-lucas");

        let contents = std::fs::read_to_string(savfox_home.join("config.toml")).expect("read");
        assert!(
            contents.contains("model_provider = \"anthropic-work\""),
            "should fall back to remaining store provider, got: {contents}"
        );
    }

    #[test]
    fn fallback_clears_model_selection() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let savfox_home = tmp.path();

        // Create a store provider to fall back to.
        let dir = provider_models_store_dir(savfox_home);
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(
            dir.join("openai-work.json"),
            r#"{"version":2,"id":"openai-work","provider_id":"openai","name":"Work","auth":{"type":"api_key","api_key":"sk-test"},"disabled_models":[],"models":[]}"#,
        )
        .expect("write store");

        std::fs::write(
            savfox_home.join("config.toml"),
            concat!(
                "model_provider = \"openai-lucas\"\n",
                "\n",
                "[model]\n",
                "slug = \"gpt-4\"\n",
                "provider = \"openai-lucas\"\n",
            ),
        )
        .expect("write config");

        fallback_default_provider_if_removed(savfox_home, "openai-lucas");

        let contents = std::fs::read_to_string(savfox_home.join("config.toml")).expect("read");
        assert!(
            contents.contains("model_provider = \"openai-work\""),
            "should fall back to store provider, got: {contents}"
        );
        // The [model] table should be cleared since the old model belonged
        // to the removed provider.
        assert!(
            !contents.contains("slug = \"gpt-4\""),
            "model selection should be cleared, got: {contents}"
        );
    }
}
