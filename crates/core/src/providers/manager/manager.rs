use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use http::HeaderMap;
use savfox_llm_client::{ModelsClient, ReqwestTransport};
use savfox_protocol::config_types::CollaborationModeMask;
use savfox_protocol::openai_models::{ModelInfo, ModelPreset};
use serde_json::Value;
use tokio::sync::{RwLock, TryLockError};
use tokio::time::timeout;
use tracing::{debug, error, warn};

use super::cache::ModelsCacheManager;
use crate::api_bridge::{auth_provider_from_auth, map_api_error};
use crate::auth::{AuthManager, AuthMode};
use crate::config::Config;
use crate::default_client::build_reqwest_client;
use crate::error::{Result as CoreResult, SavfoxError};
use crate::features::Feature;
use crate::model_provider_info::ModelProviderInfo;
use crate::models_manager::collaboration_mode_presets::builtin_collaboration_mode_presets;
use crate::models_manager::model_info;

const MODEL_CACHE_FILE: &str = "models_cache.json";
const DEFAULT_MODEL_CACHE_TTL: Duration = Duration::from_secs(300);
const MODELS_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// Stand-in model for tests that must name one but do not depend on which.
#[cfg(any(test, feature = "test-support"))]
const OFFLINE_TEST_MODEL: &str = "test-model";

/// Strategy for refreshing available models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshStrategy {
    /// Always fetch from the network, ignoring cache.
    Online,
    /// Only use cached data, never fetch from the network.
    Offline,
    /// Use cache if available and fresh, otherwise fetch from the network.
    OnlineIfUncached,
}

#[derive(Debug)]
struct CatalogEntry {
    account: String,
    info: ModelInfo,
}

impl CatalogEntry {
    fn matches(&self, account: &str, model: &str) -> bool {
        self.account.eq_ignore_ascii_case(account)
            && (self.info.slug == model
                || crate::request_model_for_provider(&self.info.slug, account)
                    == crate::request_model_for_provider(model, account))
    }
}

/// Coordinates remote model discovery plus cached metadata on disk.
#[derive(Debug)]
pub struct ModelsManager {
    savfox_home: PathBuf,
    remote_models: RwLock<Vec<CatalogEntry>>,
    auth_manager: Arc<AuthManager>,
    etag: RwLock<Option<String>>,
    cache_manager: ModelsCacheManager,
    provider: ModelProviderInfo,
}

impl ModelsManager {
    /// Construct a manager scoped to the provided `AuthManager`.
    ///
    /// Uses `savfox_home` to store cached model metadata and initializes with built-in presets.
    pub fn new(savfox_home: PathBuf, auth_manager: Arc<AuthManager>) -> Self {
        let cache_path = savfox_home.join(MODEL_CACHE_FILE);
        let cache_manager = ModelsCacheManager::new(cache_path, DEFAULT_MODEL_CACHE_TTL);
        Self {
            savfox_home,
            remote_models: RwLock::new(Vec::new()),
            auth_manager,
            etag: RwLock::new(None),
            cache_manager,
            provider: ModelProviderInfo::create_openai_provider(),
        }
    }

    /// List all available models, refreshing according to the specified strategy.
    ///
    /// Returns model presets sorted by priority and filtered by auth mode and visibility.
    pub async fn list_models(
        &self,
        config: &Config,
        refresh_strategy: RefreshStrategy,
    ) -> Vec<ModelPreset> {
        if let Err(err) = self
            .refresh_available_models(config, refresh_strategy)
            .await
        {
            error!("failed to refresh available models: {err}");
        }
        self.build_available_models(&self.remote_models.read().await, &config.model_provider_id)
    }

    /// List collaboration mode presets.
    ///
    /// Returns a static set of presets seeded with the configured model.
    pub fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask> {
        builtin_collaboration_mode_presets()
    }

    /// Attempt to list models without blocking, using the current cached state.
    ///
    /// Returns an error if the internal lock cannot be acquired.
    pub fn try_list_models(&self, config: &Config) -> Result<Vec<ModelPreset>, TryLockError> {
        let catalog = self.remote_models.try_read()?;
        Ok(self.build_available_models(&catalog, &config.model_provider_id))
    }

    // todo(aibrahim): should be visible to core only and sent on session_configured event
    /// Get the model identifier to use, refreshing according to the specified strategy.
    ///
    /// If `model` is provided, returns it directly. Otherwise selects the default
    /// from the catalog. Fails when the catalog is empty rather than returning an
    /// empty string: with no bundled model list there is nothing to fall back on,
    /// and an unnamed model would otherwise go out on the wire.
    pub async fn get_default_model(
        &self,
        model: &Option<String>,
        config: &Config,
        refresh_strategy: RefreshStrategy,
    ) -> CoreResult<String> {
        if let Some(model) = model.as_ref() {
            return Ok(model.clone());
        }
        self.list_models(config, refresh_strategy)
            .await
            .into_iter()
            .find(|model| model.is_default)
            .map(|model| model.slug.clone())
            .ok_or_else(|| {
                SavfoxError::Fatal(
                    "no models are available: sign in to a provider, or set `model` in \
                     config.toml to name one explicitly"
                        .to_owned(),
                )
            })
    }

    // todo(aibrahim): look if we can tighten it to pub(crate)
    /// Look up model metadata, applying remote overrides and config adjustments.
    pub async fn get_model_info(&self, model: &str, config: &Config) -> ModelInfo {
        let remote = Self::catalog_model(&self.remote_models.read().await, model, config);
        let model = if let Some(remote) = remote {
            remote
        } else {
            warn!(
                model,
                "model is absent from the active catalog; using conservative fallback metadata"
            );
            model_info::find_model_info_for_slug(model)
        };
        model_info::with_config_overrides(model, config)
    }

    /// Attempts to read model metadata from the catalog already held in
    /// memory, without refreshing or manufacturing fallback metadata.
    pub fn try_get_catalog_model_info(
        &self,
        model: &str,
        config: &Config,
    ) -> Result<Option<ModelInfo>, TryLockError> {
        let catalog = self.remote_models.try_read()?;
        let found = Self::catalog_model(&catalog, model, config).or_else(|| {
            // The picker also previews fully qualified entries from other accounts.
            catalog
                .iter()
                .find(|entry| entry.info.slug == model && model.contains('/'))
                .map(|entry| entry.info.clone())
        });
        Ok(found.map(|info| model_info::with_config_overrides(info, config)))
    }

    fn catalog_model(catalog: &[CatalogEntry], model: &str, config: &Config) -> Option<ModelInfo> {
        let entry = catalog
            .iter()
            .find(|entry| entry.matches(&config.model_provider_id, model))?;
        let mut info = entry.info.clone();
        // Capability lookup must preserve the caller's model identifier on the wire.
        info.slug = model.to_owned();
        Some(info)
    }

    /// Refresh models if the provided ETag differs from the cached ETag.
    ///
    /// Uses `Online` strategy to fetch latest models when ETags differ.
    pub(crate) async fn refresh_if_new_etag(&self, etag: String, config: &Config) {
        let current_etag = self.get_etag().await;
        if current_etag.clone().is_some() && current_etag.as_deref() == Some(etag.as_str()) {
            if let Err(err) = self.cache_manager.renew_cache_ttl().await {
                error!("failed to renew cache TTL: {err}");
            }
            return;
        }
        if let Err(err) = self
            .refresh_available_models(config, RefreshStrategy::Online)
            .await
        {
            error!("failed to refresh available models: {err}");
        }
    }

    /// Refresh available models according to the specified strategy.
    async fn refresh_available_models(
        &self,
        config: &Config,
        refresh_strategy: RefreshStrategy,
    ) -> CoreResult<()> {
        if !config.features.enabled(Feature::RemoteModels) {
            // This flag disables network discovery. Disk cache and provider
            // stores are local catalog data and must remain available in
            // offline or locked-down configurations.
            if self.try_load_cache().await {
                self.merge_from_provider_store().await;
            } else {
                self.replace_from_provider_store(None).await;
            }
            return Ok(());
        }

        match refresh_strategy {
            RefreshStrategy::Offline => {
                // The remote cache and per-account provider stores are independent
                // catalog sources. Keep both when they are available.
                if self.try_load_cache().await {
                    self.merge_from_provider_store().await;
                } else {
                    self.replace_from_provider_store(None).await;
                }
                Ok(())
            }
            RefreshStrategy::OnlineIfUncached => {
                // Try cache first, then fresh provider store, then online.
                if self.try_load_cache().await {
                    self.merge_from_provider_store().await;
                    return Ok(());
                }
                if self
                    .replace_from_provider_store(Some(&config.model_provider_id))
                    .await
                {
                    return Ok(());
                }
                if let Err(err) = self.fetch_and_update_models(config).await {
                    debug!("remote fetch failed, falling back to provider store: {err}");
                }
                self.merge_from_provider_store().await;
                Ok(())
            }
            RefreshStrategy::Online => {
                // Always fetch from network, fall back to provider store on failure.
                if let Err(err) = self.fetch_and_update_models(config).await {
                    debug!("remote fetch failed, falling back to provider store: {err}");
                }
                self.merge_from_provider_store().await;
                Ok(())
            }
        }
    }

    async fn fetch_and_update_models(&self, config: &Config) -> CoreResult<()> {
        let _timer =
            savfox_otel::start_global_timer("savfox.remote_models.fetch_update.duration_ms", &[]);
        let auth = self.auth_manager.auth().await;
        let auth_mode = self.auth_manager.get_internal_auth_mode();
        let api_provider = self.provider.to_api_provider(
            Some("openai"),
            auth_mode,
            Some(config.chatgpt_base_url.as_str()),
        )?;
        let api_auth = auth_provider_from_auth(auth.clone(), &self.provider, "openai")?;
        let provider_id = api_provider.id.clone();
        let models_url = api_provider.url_for_path("models");
        let has_bearer_token = api_auth.has_bearer_token();
        let has_account_id = api_auth.has_account_id();
        if self.provider.requires_openai_auth && !has_bearer_token && !has_account_id {
            debug!(
                provider = %provider_id,
                url = %models_url,
                auth_mode = ?auth_mode,
                has_bearer_token,
                has_account_id,
                "skipping remote model refresh because provider requires auth but no credentials are available"
            );
            return Ok(());
        }
        let transport = ReqwestTransport::new(build_reqwest_client());
        let client = ModelsClient::new(transport, api_provider, api_auth);

        let client_version = crate::models_manager::client_version_to_whole();
        debug!(
            provider = %provider_id,
            url = %models_url,
            auth_mode = ?auth_mode,
            has_bearer_token,
            has_account_id,
            client_version,
            "refreshing remote models"
        );

        let list_result = timeout(
            MODELS_REFRESH_TIMEOUT,
            client.list_models(&client_version, HeaderMap::new()),
        )
        .await
        .map_err(|_| SavfoxError::Timeout)?;
        let (models, etag) = match list_result {
            Ok(data) => data,
            Err(err) => {
                let mapped = map_api_error(err);
                error!(
                    provider = %provider_id,
                    url = %models_url,
                    auth_mode = ?auth_mode,
                    has_bearer_token,
                    has_account_id,
                    client_version,
                    error = %mapped,
                    "remote model refresh request failed"
                );
                return Err(mapped);
            }
        };

        self.apply_remote_models(models.clone()).await;
        *self.etag.write().await = etag.clone();
        self.cache_manager
            .persist_cache(&models, etag, client_version)
            .await;

        // Persist fetched models into provider store files so they serve as a
        // long-term cache (survives cache invalidation / version bumps).
        let model_values: Vec<serde_json::Value> = models
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        if let Err(err) = crate::config::provider_store::update_provider_store_models(
            &self.savfox_home,
            &provider_id,
            &model_values,
        ) {
            error!("failed to update provider store with fetched models: {err}");
        }
        Ok(())
    }

    async fn get_etag(&self) -> Option<String> {
        self.etag.read().await.clone()
    }

    /// Replace the cached remote models.
    async fn apply_remote_models(&self, models: Vec<ModelInfo>) {
        *self.remote_models.write().await = models
            .into_iter()
            .map(|info| CatalogEntry {
                account: self.provider.id.clone(),
                info,
            })
            .collect();
    }

    /// Load models from provider store files (`~/.savfox/models/*.json`).
    ///
    /// A fresh store can satisfy automatic discovery only for its own account.
    /// Keep all other accounts visible in the picker, including offline entries.
    fn load_models_from_provider_store(
        savfox_home: &std::path::Path,
        fresh_account: Option<&str>,
    ) -> Vec<CatalogEntry> {
        use crate::config::provider_store::list_provider_store_files;

        let mut files = list_provider_store_files(savfox_home);
        files.sort_by(|a, b| a.account_id().cmp(b.account_id()));
        let mut all_models = Vec::new();
        let now = arkret_canonical::Timestamp::now();
        let ttl = jiff::SignedDuration::try_from(DEFAULT_MODEL_CACHE_TTL).unwrap_or_default();
        let mut satisfied = fresh_account.is_none();
        for file in files {
            let before = all_models.len();
            all_models.extend(
                file.models
                    .iter()
                    .filter_map(|value| Self::model_info_from_provider_store(&file, value))
                    .map(|info| CatalogEntry {
                        account: file.account_id().into(),
                        info,
                    }),
            );
            if all_models.len() > before
                && fresh_account
                    .is_some_and(|account| file.account_id().eq_ignore_ascii_case(account))
                && file
                    .models_fetched_at
                    .is_some_and(|time| now.duration_since(time) <= ttl)
            {
                satisfied = true;
            }
        }
        if satisfied { all_models } else { Vec::new() }
    }

    /// Convert the provider connection format (`id` / `model_slug`) into the
    /// protocol catalog format (`slug`). Exact capability fields are preserved;
    /// missing fields retain `ModelInfo`'s neutral defaults.
    fn model_info_from_provider_store(
        file: &crate::config::provider_store::ProviderStoreFile,
        model_value: &Value,
    ) -> Option<ModelInfo> {
        let mut normalized = model_value.clone();
        let model = normalized.as_object_mut()?;

        let slug = ["slug", "id", "model", "model_slug"]
            .into_iter()
            .find_map(|key| {
                model
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })?;
        let account = file.account_id();
        // Keep native namespaced IDs intact (for example anthropic/model on OpenRouter).
        // Rebind simple provider IDs from imports to the account that owns the record.
        let slug = match crate::parse_provider_prefixed_model(&slug) {
            Some((prefix, wire)) if prefix.eq_ignore_ascii_case(&file.provider_id) => {
                format!("{account}/{wire}")
            }
            Some(_) => slug,
            None => format!("{account}/{slug}"),
        };
        model.insert("slug".to_owned(), Value::String(slug.clone()));

        if !model
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.trim().is_empty())
        {
            let fallback_name = model
                .get("model_slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| slug.clone());
            model.insert("name".to_owned(), Value::String(fallback_name));
        }

        if !model.contains_key("default_reasoning_level")
            && let Some(value) = model
                .get("default_reasoning_effort")
                .or_else(|| model.get("defaultReasoningEffort"))
                .or_else(|| model.get("defaultReasoningLevel"))
                .cloned()
        {
            model.insert("default_reasoning_level".to_owned(), value);
        }

        let bare_slug = slug
            .split_once('/')
            .filter(|(prefix, _)| prefix.eq_ignore_ascii_case(account))
            .map_or(slug.as_str(), |(_, native_slug)| native_slug);
        let disabled = file
            .disabled_models
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(bare_slug))
            || model
                .get("is_disabled")
                .or_else(|| model.get("disabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if disabled {
            model.insert("visibility".to_owned(), Value::String("hide".to_owned()));
        } else if !model.contains_key("visibility") {
            model.insert("visibility".to_owned(), Value::String("list".to_owned()));
        }

        if !model.contains_key("priority")
            && model
                .get("is_default")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            model.insert("priority".to_owned(), Value::Number(0.into()));
        }

        serde_json::from_value(normalized).ok()
    }

    /// Attempt to satisfy the refresh from the cache when it matches the provider and TTL.
    async fn try_load_cache(&self) -> bool {
        let _timer =
            savfox_otel::start_global_timer("savfox.remote_models.load_cache.duration_ms", &[]);
        let client_version = crate::models_manager::client_version_to_whole();
        let cache = match self.cache_manager.load_fresh(&client_version).await {
            Some(cache) => cache,
            None => return false,
        };
        let models = cache.models.clone();
        *self.etag.write().await = cache.etag.clone();
        self.apply_remote_models(models).await;
        true
    }

    /// Replace the in-memory catalog with provider store entries.
    async fn replace_from_provider_store(&self, fresh_account: Option<&str>) -> bool {
        let models = Self::load_models_from_provider_store(&self.savfox_home, fresh_account);
        if models.is_empty() {
            return false;
        }
        debug!(
            count = models.len(),
            ?fresh_account,
            "loaded models from provider store files"
        );
        *self.remote_models.write().await = models;
        true
    }

    /// Merge provider store entries into an already-loaded remote catalog.
    async fn merge_from_provider_store(&self) -> bool {
        let stored = Self::load_models_from_provider_store(&self.savfox_home, None);
        if stored.is_empty() {
            return false;
        }

        let mut models = self.remote_models.write().await;
        let mut added = 0usize;
        for model in stored {
            if models
                .iter()
                .any(|existing| existing.matches(&model.account, &model.info.slug))
            {
                continue;
            }
            models.push(model);
            added += 1;
        }
        debug!(added, "merged models from provider store files");
        true
    }

    /// Project discovered model metadata onto picker-ready presets.
    ///
    /// The catalog is the only source: there is no bundled model list to merge
    /// against. Savfox speaks to a dozen providers, so shipping one vendor's
    /// models as a built-in baseline would put the wrong entries in front of
    /// everyone else.
    fn build_available_models(&self, catalog: &[CatalogEntry], account: &str) -> Vec<ModelPreset> {
        let mut entries: Vec<_> = catalog.iter().collect();
        entries.sort_by_key(|entry| entry.info.priority);
        let presets = entries
            .into_iter()
            .map(|entry| {
                let mut preset = ModelPreset::from(entry.info.clone());
                preset.is_default = entry.account.eq_ignore_ascii_case(account);
                preset
            })
            .collect();
        let chatgpt_mode = matches!(
            self.auth_manager.get_internal_auth_mode(),
            Some(AuthMode::Chatgpt)
        );
        let mut available = ModelPreset::filter_by_auth(presets, chatgpt_mode);
        let default = available
            .iter()
            .position(|model| model.is_default && model.show_in_picker)
            .or_else(|| available.iter().position(|model| model.is_default));
        for (index, model) in available.iter_mut().enumerate() {
            model.is_default = Some(index) == default;
        }
        available
    }

    #[cfg(test)]
    async fn get_remote_models(&self) -> Vec<ModelInfo> {
        self.remote_models
            .read()
            .await
            .iter()
            .map(|entry| entry.info.clone())
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Construct a manager with a specific provider for testing.
    pub fn with_provider(
        savfox_home: PathBuf,
        auth_manager: Arc<AuthManager>,
        provider: ModelProviderInfo,
    ) -> Self {
        let cache_path = savfox_home.join(MODEL_CACHE_FILE);
        let cache_manager = ModelsCacheManager::new(cache_path, DEFAULT_MODEL_CACHE_TTL);
        Self {
            savfox_home,
            remote_models: RwLock::new(Vec::new()),
            auth_manager,
            etag: RwLock::new(None),
            cache_manager,
            provider,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Replaces the in-memory catalog for a test that needs explicit model
    /// capabilities without relying on a model slug.
    pub async fn replace_catalog_for_test(&self, models: Vec<ModelInfo>) {
        self.apply_remote_models(models).await;
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Get model identifier without consulting remote state or cache.
    ///
    /// With no bundled catalog there is nothing to pick a default from, so an
    /// unset `config.model` resolves to an explicit placeholder. A test that
    /// cares which model it runs as sets one.
    #[must_use]
    pub fn get_model_offline(model: Option<&str>) -> String {
        model.unwrap_or(OFFLINE_TEST_MODEL).to_owned()
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Build `ModelInfo` without consulting remote state or cache.
    #[must_use]
    pub fn construct_model_info_offline(model: &str, config: &Config) -> ModelInfo {
        model_info::with_config_overrides(model_info::find_model_info_for_slug(model), config)
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Apply config-level overrides to metadata the caller supplies.
    ///
    /// Capabilities come from the catalog, never from the slug, so a test that
    /// exercises override behaviour states its starting metadata rather than
    /// naming a model and hoping the client infers the right shape.
    #[must_use]
    pub fn apply_config_overrides(model: ModelInfo, config: &Config) -> ModelInfo {
        model_info::with_config_overrides(model, config)
    }
}

#[cfg(test)]
mod tests {

    use core_test_support::responses::mount_models_once;
    use pretty_assertions::assert_eq;
    use savfox_protocol::openai_models::{
        ApplyPatchToolType, ConfigShellToolType, ModelsResponse, ReasoningEffort,
    };
    use serde_json::json;
    use tempfile::tempdir;
    use wiremock::MockServer;

    use super::*;
    use crate::SavfoxAuth;
    use crate::auth::AuthCredentialsStoreMode;
    use crate::config::ConfigBuilder;
    use crate::features::Feature;
    use crate::model_provider_info::WireApi;

    fn remote_model(slug: &str, display: &str, priority: i32) -> ModelInfo {
        remote_model_with_visibility(slug, display, priority, "list")
    }

    fn remote_model_with_visibility(
        slug: &str,
        display: &str,
        priority: i32,
        visibility: &str,
    ) -> ModelInfo {
        serde_json::from_value(json!({
            "slug": slug,
            "name": display,
            "description": format!("{display} desc"),
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [{"effort": "low", "description": "low"}, {"effort": "medium", "description": "medium"}],
            "shell_type": "shell_command",
            "visibility": visibility,
            "minimal_client_version": [0, 1, 0],
            "supported_in_api": true,
            "priority": priority,
            "upgrade": null,
            "base_instructions": "base instructions",
            "supports_reasoning_summaries": false,
            "support_verbosity": false,
            "default_verbosity": null,
            "apply_patch_tool_type": null,
            "truncation_policy": {"mode": "bytes", "limit": 10_000},
            "supports_parallel_tool_calls": false,
            "context_window": 272_000,
            "experimental_supported_tools": [],
        }))
        .expect("valid model")
    }

    fn assert_models_contain(actual: &[ModelInfo], expected: &[ModelInfo]) {
        for model in expected {
            assert!(
                actual.iter().any(|candidate| candidate.slug == model.slug),
                "expected model {} in cached list",
                model.slug
            );
        }
    }

    fn provider_for(base_url: String) -> ModelProviderInfo {
        ModelProviderInfo {
            id: "openai".into(),
            name: "mock".into(),
            base_url: Some(base_url),
            env_key: None,
            env_key_instructions: None,
            experimental_bearer_token: None,
            wire_api: WireApi::Responses,
            query_params: None,
            http_headers: None,
            env_http_headers: None,
            request_max_retries: Some(0),
            stream_max_retries: Some(0),
            stream_idle_timeout_ms: Some(5_000),
            requires_openai_auth: false,
            supports_websockets: false,
        }
    }

    #[tokio::test]
    async fn refresh_available_models_sorts_by_priority() {
        let server = MockServer::start().await;
        let remote_models = vec![
            remote_model("priority-low", "Low", 1),
            remote_model("priority-high", "High", 0),
        ];
        let models_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: remote_models.clone(),
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::create_dummy_chatgpt_auth_for_testing());
        let provider = provider_for(server.uri());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("refresh succeeds");
        let cached_remote = manager.get_remote_models().await;
        assert_models_contain(&cached_remote, &remote_models);

        let available = manager
            .list_models(&config, RefreshStrategy::OnlineIfUncached)
            .await;
        let high_idx = available
            .iter()
            .position(|model| model.slug == "priority-high")
            .expect("priority-high should be listed");
        let low_idx = available
            .iter()
            .position(|model| model.slug == "priority-low")
            .expect("priority-low should be listed");
        assert!(
            high_idx < low_idx,
            "higher priority should be listed before lower priority"
        );
        assert_eq!(
            models_mock.requests().len(),
            1,
            "expected a single /models request"
        );
    }

    #[tokio::test]
    async fn refresh_available_models_uses_cache_when_fresh() {
        let server = MockServer::start().await;
        let remote_models = vec![remote_model("cached", "Cached", 5)];
        let models_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: remote_models.clone(),
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager = Arc::new(AuthManager::new(
            savfox_home.path().to_path_buf(),
            false,
            AuthCredentialsStoreMode::File,
        ));
        let provider = provider_for(server.uri());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("first refresh succeeds");
        assert_models_contain(&manager.get_remote_models().await, &remote_models);

        // Second call should read from cache and avoid the network.
        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("cached refresh succeeds");
        assert_models_contain(&manager.get_remote_models().await, &remote_models);
        assert_eq!(
            models_mock.requests().len(),
            1,
            "cache hit should avoid a second /models request"
        );
    }

    #[tokio::test]
    async fn refresh_available_models_skips_remote_fetch_when_auth_required_but_missing() {
        let server = MockServer::start().await;
        let models_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: vec![remote_model("should-not-fetch", "Should Not Fetch", 1)],
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);

        let auth_manager = Arc::new(AuthManager::new(
            savfox_home.path().to_path_buf(),
            false,
            AuthCredentialsStoreMode::File,
        ));
        let mut provider = provider_for(server.uri());
        provider.requires_openai_auth = true;
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("refresh should not fail when auth is missing");

        assert_eq!(
            models_mock.requests().len(),
            0,
            "no /models request should be sent without credentials for auth-required providers"
        );
    }

    #[tokio::test]
    async fn refresh_available_models_refetches_when_cache_stale() {
        let server = MockServer::start().await;
        let initial_models = vec![remote_model("stale", "Stale", 1)];
        let initial_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: initial_models.clone(),
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager = Arc::new(AuthManager::new(
            savfox_home.path().to_path_buf(),
            false,
            AuthCredentialsStoreMode::File,
        ));
        let provider = provider_for(server.uri());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("initial refresh succeeds");

        // Rewrite cache with an old timestamp so it is treated as stale.
        manager
            .cache_manager
            .manipulate_cache_for_test(|fetched_at| {
                *fetched_at =
                    arkret_canonical::Timestamp::now() - jiff::SignedDuration::from_hours(1);
            })
            .await
            .expect("cache manipulation succeeds");

        let updated_models = vec![remote_model("fresh", "Fresh", 9)];
        server.reset().await;
        let refreshed_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: updated_models.clone(),
            },
        )
        .await;

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("second refresh succeeds");
        assert_models_contain(&manager.get_remote_models().await, &updated_models);
        assert_eq!(
            initial_mock.requests().len(),
            1,
            "initial refresh should only hit /models once"
        );
        assert_eq!(
            refreshed_mock.requests().len(),
            1,
            "stale cache refresh should fetch /models once"
        );
    }

    #[tokio::test]
    async fn refresh_available_models_refetches_when_version_mismatch() {
        let server = MockServer::start().await;
        let initial_models = vec![remote_model("old", "Old", 1)];
        let initial_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: initial_models.clone(),
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager = Arc::new(AuthManager::new(
            savfox_home.path().to_path_buf(),
            false,
            AuthCredentialsStoreMode::File,
        ));
        let provider = provider_for(server.uri());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("initial refresh succeeds");

        manager
            .cache_manager
            .mutate_cache_for_test(|cache| {
                let client_version = crate::models_manager::client_version_to_whole();
                cache.client_version = Some(format!("{client_version}-mismatch"));
            })
            .await
            .expect("cache mutation succeeds");

        let updated_models = vec![remote_model("new", "New", 2)];
        server.reset().await;
        let refreshed_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: updated_models.clone(),
            },
        )
        .await;

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("second refresh succeeds");
        assert_models_contain(&manager.get_remote_models().await, &updated_models);
        assert_eq!(
            initial_mock.requests().len(),
            1,
            "initial refresh should only hit /models once"
        );
        assert_eq!(
            refreshed_mock.requests().len(),
            1,
            "version mismatch should fetch /models once"
        );
    }

    #[tokio::test]
    async fn refresh_available_models_drops_removed_remote_models() {
        let server = MockServer::start().await;
        let initial_models = vec![remote_model("remote-old", "Remote Old", 1)];
        let initial_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: initial_models,
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::create_dummy_chatgpt_auth_for_testing());
        let provider = provider_for(server.uri());
        let mut manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);
        manager.cache_manager.set_ttl(Duration::ZERO);

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("initial refresh succeeds");

        server.reset().await;
        let refreshed_models = vec![remote_model("remote-new", "Remote New", 1)];
        let refreshed_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: refreshed_models,
            },
        )
        .await;

        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .expect("second refresh succeeds");

        let available = manager
            .try_list_models(&config)
            .expect("models should be available");
        assert!(
            available.iter().any(|preset| preset.slug == "remote-new"),
            "new remote model should be listed"
        );
        assert!(
            !available.iter().any(|preset| preset.slug == "remote-old"),
            "removed remote model should not be listed"
        );
        assert_eq!(
            initial_mock.requests().len(),
            1,
            "initial refresh should only hit /models once"
        );
        assert_eq!(
            refreshed_mock.requests().len(),
            1,
            "second refresh should only hit /models once"
        );
    }

    #[test]
    fn build_available_models_picks_default_after_hiding_hidden_models() {
        let savfox_home = tempdir().expect("temp dir");
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("Test API Key"));
        let provider = provider_for("http://example.test".to_owned());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        let hidden_model = remote_model_with_visibility("hidden", "Hidden", 0, "hide");
        let visible_model = remote_model_with_visibility("visible", "Visible", 1, "list");

        let expected_hidden = ModelPreset::from(hidden_model.clone());
        let mut expected_visible = ModelPreset::from(visible_model.clone());
        expected_visible.is_default = true;

        let entries = [hidden_model, visible_model].map(|info| CatalogEntry {
            account: "openai".into(),
            info,
        });
        let available = manager.build_available_models(&entries, "openai");

        assert_eq!(available, vec![expected_hidden, expected_visible]);
    }

    /// An unnamed model would otherwise be sent to the provider verbatim; there
    /// is no bundled list left to quietly pick a default from.
    #[tokio::test]
    async fn get_default_model_fails_when_no_catalog_is_available() {
        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("Test API Key"));
        let provider = provider_for("http://127.0.0.1:1/unreachable".to_owned());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        let err = manager
            .get_default_model(&None, &config, RefreshStrategy::Offline)
            .await
            .expect_err("an empty catalog must not resolve to a model name");

        assert!(
            err.to_string().contains("no models are available"),
            "error should tell the user how to recover, got: {err}"
        );
    }

    /// An explicitly configured model is honoured without consulting a catalog.
    #[tokio::test]
    async fn get_default_model_returns_configured_model_without_catalog() {
        let savfox_home = tempdir().expect("temp dir");
        let config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("Test API Key"));
        let provider = provider_for("http://127.0.0.1:1/unreachable".to_owned());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        let model = manager
            .get_default_model(
                &Some("my-model".to_owned()),
                &config,
                RefreshStrategy::Offline,
            )
            .await
            .expect("an explicit model needs no catalog");

        assert_eq!(model, "my-model");
    }

    /// API-key sign-in is the normal state for every third-party provider, and
    /// those accounts carry their model list in the provider store rather than
    /// on OpenAI's `/models`. The refresh used to bail out before reading it.
    #[tokio::test]
    async fn api_key_auth_lists_models_from_provider_store() {
        use crate::config::provider_store::persist_provider_connection;

        let savfox_home = tempdir().expect("temp dir");
        persist_provider_connection(
            savfox_home.path(),
            "anthropic",
            "anthropic",
            "Anthropic",
            &[json!({
                "id": "anthropic/stored-model",
                "model_slug": "stored-model",
                "name": "Stored",
                "is_default": true,
                "default_reasoning_effort": "high",
                "shell_type": "shell_command",
                "apply_patch_tool_type": "freeform",
                "supports_parallel_tool_calls": true,
            })],
            Some("ANTHROPIC_API_KEY"),
            Some("test-key"),
        )
        .expect("store provider connection");

        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.model_provider_id = "anthropic".into();
        config.features.enable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("Test API Key"));
        // No server is mounted. A just-imported provider catalog is fresh, so
        // it should be sufficient without an OpenAI model refresh.
        let provider = provider_for("http://127.0.0.1:1/unreachable".to_owned());
        let manager =
            ModelsManager::with_provider(savfox_home.path().to_path_buf(), auth_manager, provider);

        let available = manager
            .list_models(&config, RefreshStrategy::OnlineIfUncached)
            .await;

        assert!(
            available
                .iter()
                .any(|preset| preset.slug == "anthropic/stored-model"),
            "provider store models should be listed under API-key auth, got {:?}",
            available.iter().map(|p| &p.slug).collect::<Vec<_>>()
        );

        let info = manager
            .get_model_info("anthropic/stored-model", &config)
            .await;
        assert_eq!(info.default_reasoning_level, Some(ReasoningEffort::High));
        assert_eq!(info.shell_type, ConfigShellToolType::ShellCommand);
        assert_eq!(
            info.apply_patch_tool_type,
            Some(ApplyPatchToolType::Freeform)
        );
        assert!(info.supports_parallel_tool_calls);
        assert!(!info.used_fallback_model_metadata);
    }

    #[tokio::test]
    async fn synchronous_catalog_lookup_never_manufactures_fallback_metadata() {
        let savfox_home = tempdir().expect("temp dir");
        let config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("Test API Key"));
        let manager = ModelsManager::with_provider(
            savfox_home.path().to_path_buf(),
            auth_manager,
            provider_for("http://127.0.0.1:1/unreachable".to_owned()),
        );
        let mut catalog_model = remote_model("catalog-model", "Catalog Model", 0);
        catalog_model.default_reasoning_level = Some(ReasoningEffort::High);
        manager.apply_remote_models(vec![catalog_model]).await;

        let found = manager
            .try_get_catalog_model_info("catalog-model", &config)
            .expect("catalog lock")
            .expect("catalog model");
        assert_eq!(found.default_reasoning_level, Some(ReasoningEffort::High));
        assert!(!found.used_fallback_model_metadata);
        assert_eq!(
            manager
                .try_get_catalog_model_info("missing-model", &config)
                .expect("catalog lock"),
            None
        );
    }

    #[tokio::test]
    async fn remote_models_feature_off_still_lists_local_provider_catalog() {
        use crate::config::provider_store::persist_provider_connection;

        let savfox_home = tempdir().expect("temp dir");
        persist_provider_connection(
            savfox_home.path(),
            "offline-provider",
            "offline-provider",
            "Offline Provider",
            &[json!({
                "id": "offline-provider/local-model",
                "model_slug": "local-model",
                "name": "Local Model",
            })],
            None,
            None,
        )
        .expect("store provider catalog");

        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.disable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("Test API Key"));
        let manager = ModelsManager::with_provider(
            savfox_home.path().to_path_buf(),
            auth_manager,
            provider_for("http://127.0.0.1:1/must-not-be-called".to_owned()),
        );

        let available = manager.list_models(&config, RefreshStrategy::Online).await;
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].slug, "offline-provider/local-model");
    }

    #[tokio::test]
    async fn remote_models_feature_off_still_uses_disk_cache_without_network() {
        let server = MockServer::start().await;
        let models_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: vec![remote_model("cached-offline", "Cached Offline", 0)],
            },
        )
        .await;
        let savfox_home = tempdir().expect("temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::create_dummy_chatgpt_auth_for_testing());
        let manager = ModelsManager::with_provider(
            savfox_home.path().to_path_buf(),
            auth_manager,
            provider_for(server.uri()),
        );

        manager.list_models(&config, RefreshStrategy::Online).await;
        manager.apply_remote_models(Vec::new()).await;
        config.features.disable(Feature::RemoteModels);

        let available = manager.list_models(&config, RefreshStrategy::Online).await;
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].slug, "cached-offline");
        assert_eq!(
            models_mock.requests().len(),
            1,
            "feature-off refresh must not issue another request"
        );
    }

    #[tokio::test]
    async fn refresh_preserves_named_accounts_and_resolves_their_own_capabilities() {
        use crate::config::provider_store::{
            load_provider_store_file, persist_provider_connection,
        };

        let home = tempdir().unwrap();
        for (account, parallel) in [("openai-work", true), ("openai-personal", false)] {
            persist_provider_connection(home.path(), account, "openai", account, &[json!({
                "id": "openai/shared", "name": account, "supports_parallel_tool_calls": parallel,
            })], None, None).unwrap();
        }
        let server = MockServer::start().await;
        let requests = mount_models_once(
            &server,
            ModelsResponse {
                models: vec![remote_model("shared", "Network", 1)],
            },
        )
        .await;
        let mut config = ConfigBuilder::default()
            .savfox_home(home.path().into())
            .build()
            .await
            .unwrap();
        config.features.enable(Feature::RemoteModels);
        let manager = ModelsManager::with_provider(
            home.path().into(),
            AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("test")),
            provider_for(format!("{}/v1", server.uri())),
        );
        manager
            .refresh_available_models(&config, RefreshStrategy::OnlineIfUncached)
            .await
            .unwrap();
        assert_eq!(requests.requests().len(), 1);
        assert_eq!(
            manager.get_model_info("shared", &config).await.name,
            "Network"
        );
        for (account, parallel) in [("openai-work", true), ("openai-personal", false)] {
            config.model_provider_id = account.into();
            let stored = load_provider_store_file(home.path(), account)
                .unwrap()
                .unwrap();
            assert_eq!(stored.models[0]["name"], account);
            let found = manager.get_model_info("shared", &config).await;
            assert_eq!(found.name, account);
            assert_eq!(found.supports_parallel_tool_calls, parallel);
            assert_eq!(found.slug, "shared");
            let qualified = format!("{account}/shared");
            assert_eq!(
                manager
                    .try_get_catalog_model_info(&qualified, &config)
                    .unwrap()
                    .unwrap()
                    .name,
                account
            );
            assert_eq!(
                manager
                    .get_default_model(&None, &config, RefreshStrategy::Offline)
                    .await
                    .unwrap(),
                qualified
            );
        }
    }

    #[tokio::test]
    async fn remote_cache_and_provider_store_are_combined() {
        use crate::config::provider_store::persist_provider_connection;

        let server = MockServer::start().await;
        let remote = remote_model("remote-model", "Remote", 1);
        let models_mock = mount_models_once(
            &server,
            ModelsResponse {
                models: vec![remote],
            },
        )
        .await;

        let savfox_home = tempdir().expect("temp dir");
        persist_provider_connection(
            savfox_home.path(),
            "anthropic",
            "anthropic",
            "Anthropic",
            &[json!({
                "id": "anthropic/stored-model",
                "model_slug": "stored-model",
                "name": "Stored",
            })],
            Some("ANTHROPIC_API_KEY"),
            Some("test-key"),
        )
        .expect("store provider connection");

        let mut config = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .build()
            .await
            .expect("load default test config");
        config.features.enable(Feature::RemoteModels);
        let auth_manager =
            AuthManager::from_auth_for_testing(SavfoxAuth::create_dummy_chatgpt_auth_for_testing());
        let manager = ModelsManager::with_provider(
            savfox_home.path().to_path_buf(),
            auth_manager,
            provider_for(server.uri()),
        );

        let available = manager.list_models(&config, RefreshStrategy::Online).await;
        let slugs: Vec<&str> = available
            .iter()
            .map(|preset| preset.slug.as_str())
            .collect();
        assert!(
            slugs.contains(&"remote-model"),
            "missing remote model: {slugs:?}"
        );
        assert!(
            slugs.contains(&"anthropic/stored-model"),
            "missing provider-store model: {slugs:?}"
        );
        assert_eq!(models_mock.requests().len(), 1);
    }
}
