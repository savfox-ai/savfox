use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use savfox_core::config::provider_store::{
    PROVIDER_STORE_FILE_VERSION, ProviderStoreFile as ProviderFile,
};
use savfox_utils::home_dir::MODELS_SUBDIR;
use serde_json::{Value, json};

use super::super::gateway_auth_manager;
use super::super::types::{INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, RpcResult};
use super::super::utils::{opt_str, require_str};
use super::config::humanize_hyphenated_id;
use crate::channel::GatewayChannel;

// ── Models (per-provider store) ─────────────────────────────────────────

fn models_dir(channel: &GatewayChannel) -> std::path::PathBuf {
    channel.config().savfox_home.join(MODELS_SUBDIR)
}

/// Account IDs are filenames, never paths (on either Unix or Windows).
fn provider_file_path(
    models_dir: &std::path::Path,
    account_id: &str,
) -> Result<std::path::PathBuf, String> {
    if account_id.is_empty()
        || !account_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("invalid account id: expected ASCII letters, digits, '-' or '_'".to_owned());
    }
    // Windows device names remain special even with a .json extension.
    let upper = account_id.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && matches!(upper.as_bytes()[3], b'1'..=b'9'))
    {
        return Err("invalid account id: reserved device name".to_owned());
    }
    Ok(models_dir.join(format!("{account_id}.json")))
}

// ── Provider file types ─────────────────────────────────────────────────
// Re-uses `ProviderFile` and `ProviderAuth` from `savfox-core`. Gateway
// keeps `models` runtime-only, populating it from builtin defaults on read
// and clearing it before each write.

fn provider_models_from_slugs(provider_id: &str, slugs: &[String]) -> Vec<Value> {
    let canonical_provider = savfox_core::canonical_provider_id(provider_id);
    let default_slug = savfox_core::provider_default_model_slug(provider_id);
    let normalized: Vec<String> = slugs
        .iter()
        .filter_map(|slug| {
            let trimmed = slug.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(
                savfox_core::parse_provider_prefixed_model(trimmed)
                    .map(|(_, model_slug)| model_slug.to_owned())
                    .unwrap_or_else(|| trimmed.to_owned()),
            )
        })
        .collect();

    savfox_core::provider_models_from_slugs(provider_id, &normalized)
        .into_iter()
        .map(|model| {
            let model_slug = model.slug;
            json!({
                "id": format!("{canonical_provider}/{model_slug}"),
                "name": model.name,
                "provider": canonical_provider.as_str(),
                "model_slug": model_slug,
                "is_default": default_slug == Some(model_slug.as_str()),
                "builtin": true,
            })
        })
        .collect()
}

fn hydrate_provider_file_models(file: &mut ProviderFile, provider_id_hint: &str) {
    if !file.models.is_empty() {
        return;
    }

    let provider_id = if file.provider_id.trim().is_empty() {
        provider_id_hint.trim().to_owned()
    } else {
        file.provider_id.trim().to_owned()
    };
    if provider_id.is_empty() {
        return;
    }

    if file.provider_id.trim().is_empty() {
        file.provider_id = provider_id.clone();
    }

    // Build models from all provider defaults, excluding disabled ones.
    let disabled: HashSet<&str> = file.disabled_models.iter().map(String::as_str).collect();
    let all_slugs: Vec<String> = savfox_model::provider_default_models(&provider_id)
        .iter()
        .filter(|m| !disabled.contains(m.slug.as_str()))
        .map(|m| m.slug.clone())
        .collect();
    file.models = provider_models_from_slugs(&provider_id, &all_slugs);
}

/// Load a provider file, auto-detecting v1 (bare array) vs v2 (object).
/// The `account_id` is the filename stem (may be a bare provider_id for
/// legacy files, or a full account id like `"openai-work"`).
async fn load_provider_file(
    channel: &GatewayChannel,
    account_id: &str,
) -> Result<ProviderFile, String> {
    let path = provider_file_path(&models_dir(channel), account_id)?;
    let bare = || ProviderFile {
        version: PROVIDER_STORE_FILE_VERSION,
        id: account_id.to_owned(),
        provider_id: account_id.to_owned(),
        ..ProviderFile::default()
    };

    let Ok(data) = tokio::fs::read_to_string(&path).await else {
        return Ok(bare());
    };

    if let Ok(mut file) = serde_json::from_str::<ProviderFile>(&data) {
        file.normalize_disabled_models();
        hydrate_provider_file_models(&mut file, account_id);
        return Ok(file);
    }

    Ok(bare())
}

/// Save a v2 provider file. Creates the `models/` dir on first write.
/// File is stored as `models/{account_id}.json`.
async fn save_provider_file(
    channel: &GatewayChannel,
    account_id: &str,
    file: &ProviderFile,
) -> Result<(), String> {
    let path = provider_file_path(&models_dir(channel), account_id)?;
    let mut file_to_write = file.clone();
    file_to_write.normalize_disabled_models();
    let dir = models_dir(channel);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("create models dir: {e}"))?;
    if file_to_write.models.is_empty()
        && file_to_write.disabled_models.is_empty()
        && file_to_write.auth.is_none()
    {
        let _ = tokio::fs::remove_file(&path).await;
        // If the removed provider was the default, fall back to another one.
        let savfox_home = channel.config().savfox_home.clone();
        let account = account_id.to_owned();
        tokio::task::spawn_blocking(move || {
            savfox_core::config::provider_store::fallback_default_provider_if_removed(
                &savfox_home,
                &account,
            );
        });
        return Ok(());
    }
    // `models` is hydrated at runtime from builtin defaults and never
    // persisted; clear it before serializing so the on-disk file stays
    // small and re-derivable.
    file_to_write.models.clear();
    let data = serde_json::to_string_pretty(&file_to_write)
        .map_err(|e| format!("serialize error: {e}"))?;
    tokio::fs::write(&path, data)
        .await
        .map_err(|e| format!("write error: {e}"))
}

/// Inject a single provider's auth into the runtime override maps.
///
/// Sets both the env-variable override (for providers with `env_key`) and
/// the bearer-token override (keyed by account id, for providers like
/// OpenAI whose built-in config has `env_key: None`).
fn inject_provider_auth(file: &ProviderFile) {
    if let Some(auth) = &file.auth
        && let Some(api_key) = &auth.api_key
        && !api_key.is_empty()
    {
        // Set env-variable override (for providers that use env_key).
        if let Some(env_key) = &auth.env_key
            && !env_key.is_empty()
        {
            savfox_core::set_env_override(env_key, api_key);
        }
        // Set bearer-token override keyed by account id.
        let account_id = file.account_id();
        if !account_id.is_empty() {
            savfox_core::set_bearer_token_override(account_id, api_key);
        }
    }
}

/// Read all `models/*.json` files and inject their auth into the runtime
/// env-override map. Called once at gateway startup.
pub(crate) async fn inject_all_provider_auth(channel: &GatewayChannel) {
    let dir = models_dir(channel);
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let account_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned();
        if account_id.is_empty() {
            continue;
        }
        let Ok(file) = load_provider_file(channel, &account_id).await else {
            continue;
        };
        inject_provider_auth(&file);
    }
}

#[derive(Clone, Debug)]
struct RemoteModelsRequest {
    provider: String,
    base_url: String,
    api_key: Option<String>,
    account_id: Option<String>,
}

#[derive(Debug)]
struct RemoteModelsHttpResponse {
    url: String,
    status: reqwest::StatusCode,
    request_id: Option<String>,
    body: String,
}

fn models_provider_display_name(provider_id: &str) -> String {
    let canonical = savfox_core::canonical_provider_id(provider_id);
    savfox_core::built_in_model_providers()
        .get(canonical.as_str())
        .map(|provider| provider.name.clone())
        .unwrap_or_else(|| humanize_hyphenated_id(canonical.as_str()))
}

pub(crate) fn model_test_default_base_url(provider_id: &str) -> Option<String> {
    savfox_core::provider_default_base_url(provider_id)
}

fn model_test_extract_count(payload: &Value) -> Option<usize> {
    payload
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| arr.len())
        .or_else(|| {
            payload
                .get("models")
                .and_then(Value::as_array)
                .map(|arr| arr.len())
        })
}

fn model_test_extract_models_array(payload: &Value) -> Option<&Vec<Value>> {
    payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .or_else(|| payload.as_array())
}

fn model_test_truncate_oneline(input: &str, max_chars: usize) -> String {
    let collapsed = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }

    let mut out = String::new();
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

fn model_test_nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
}

fn model_test_remote_requested(params: &Value) -> bool {
    params.get("provider").is_some()
        || params.get("provider_id").is_some()
        || params.get("base_url").is_some()
        || params.get("api_key").is_some()
}

fn model_test_resolve_remote_request(
    params: &Value,
) -> Result<Option<RemoteModelsRequest>, (i64, String)> {
    if !model_test_remote_requested(params) {
        return Ok(None);
    }

    let provider = model_test_nonempty_string(params.get("provider"))
        .or_else(|| model_test_nonempty_string(params.get("provider_id")))
        .map(|value| savfox_core::canonical_provider_id(&value))
        .unwrap_or_default();
    let explicit_base_url = model_test_nonempty_string(params.get("base_url"));
    let base_url = explicit_base_url
        .or_else(|| model_test_default_base_url(&provider))
        .ok_or((
            INVALID_PARAMS,
            "missing 'base_url' parameter for model discovery".to_owned(),
        ))?;
    let api_key = model_test_nonempty_string(params.get("api_key"));

    Ok(Some(RemoteModelsRequest {
        provider,
        base_url,
        api_key,
        account_id: None,
    }))
}

fn model_test_is_openai_platform_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str() == Some("api.openai.com")
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(url.path(), "" | "/" | "/v1" | "/v1/")
}

fn model_test_chatgpt_codex_base_url(channel: &Arc<GatewayChannel>) -> String {
    let base = channel
        .config()
        .chatgpt_base_url
        .trim()
        .trim_end_matches('/');
    if base.ends_with("/codex") {
        base.to_owned()
    } else {
        format!("{base}/codex")
    }
}

async fn model_test_apply_openai_auth_fallback(
    request: &mut RemoteModelsRequest,
    channel: &Arc<GatewayChannel>,
) {
    // A caller-selected destination must never receive the gateway's saved
    // credentials. SSRF validation alone does not protect credential origins.
    if request.provider != "openai"
        || request.api_key.is_some()
        || !model_test_is_openai_platform_base_url(&request.base_url)
    {
        return;
    }

    let auth_manager = gateway_auth_manager(channel);
    // Force reload to pick up freshly obtained ChatGPT OAuth tokens (the
    // login server may have just persisted them).
    if auth_manager.auth_cached().is_none() {
        auth_manager.reload();
    }
    let Some(auth) = auth_manager.auth().await else {
        return;
    };

    if let Ok(token) = auth.get_token() {
        let token = token.trim();
        if !token.is_empty() {
            request.api_key = Some(token.to_owned());
        }
    }

    if let Some(account_id) = auth.get_account_id() {
        let account_id = account_id.trim();
        if !account_id.is_empty() {
            request.account_id = Some(account_id.to_owned());
        }
    }

    if auth.is_chatgpt_auth() && model_test_is_openai_platform_base_url(&request.base_url) {
        request.base_url = model_test_chatgpt_codex_base_url(channel);
    }
}

async fn model_test_fetch_remote_models(
    request: &RemoteModelsRequest,
) -> Result<RemoteModelsHttpResponse, (i64, String)> {
    let client_version = savfox_core::models_manager::client_version_to_whole();
    let url = format!(
        "{}/models?client_version={client_version}",
        request.base_url.trim_end_matches('/')
    );
    // The base_url is operator-supplied via RPC, so the model-test endpoint
    // is one of the highest-risk SSRF surfaces. Use the SSRF-pinned client
    // builder which validates the host against the SSRF policy and pins
    // the resolved IP into the resolver (defends against DNS rebinding).
    let cfg = crate::ssrf::SsrfConfig::from_env();
    let client = crate::ssrf::build_pinned_client(&url, &cfg)
        .await
        .map_err(|err| {
            (
                INTERNAL_ERROR,
                format!("failed to build model test client: {err}"),
            )
        })?;

    let mut http_request = client.get(&url);
    if let Some(key) = request.api_key.as_deref() {
        http_request = http_request.bearer_auth(key);
    }
    if let Some(account_id) = request.account_id.as_deref() {
        http_request = http_request.header("chatgpt-account-id", account_id);
    }

    let response = http_request.send().await.map_err(|err| {
        (
            INTERNAL_ERROR,
            format!("connection request failed for {url}: {err}"),
        )
    })?;

    let status = response.status();
    let request_id =
        savfox_core::api_bridge::response_request_id(response.headers()).map(str::to_owned);
    let body = response.text().await.unwrap_or_default();

    Ok(RemoteModelsHttpResponse {
        url,
        status,
        request_id,
        body,
    })
}

fn model_test_http_failure_message(prefix: &str, response: &RemoteModelsHttpResponse) -> String {
    let mut message = format!(
        "{prefix}: HTTP {} {}",
        response.status.as_u16(),
        response.status.canonical_reason().unwrap_or("Unknown"),
    );
    let body_preview = model_test_truncate_oneline(&response.body, 240);
    if !body_preview.is_empty() {
        message.push_str(&format!(": {body_preview}"));
    }
    if let Some(request_id) = response.request_id.as_deref() {
        message.push_str(&format!(", request id: {request_id}"));
    }
    message
}

fn model_reasoning_flag(item: &Value) -> bool {
    item.get("supports_reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || item
            .get("reasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || item
            .get("capabilities")
            .and_then(|value| value.get("reasoning"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || item
            .get("options")
            .and_then(|value| value.get("thinking"))
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str)
            .map(|value| matches!(value.trim(), "enabled" | "auto"))
            .unwrap_or(false)
}

fn binary_reasoning_levels_value() -> Value {
    json!([
        {
            "effort": "none",
            "description": "Disable additional reasoning for faster responses",
        },
        {
            "effort": "medium",
            "description": "Enable provider-managed reasoning",
        }
    ])
}

fn normalize_reasoning_effort_alias(value: &Value) -> Option<Value> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| json!(value))
}

fn normalize_reasoning_level_aliases(value: &Value) -> Option<Value> {
    let levels = value.as_array()?;
    let mut normalized = Vec::with_capacity(levels.len());
    for level in levels {
        if let Some(effort) = level
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            normalized.push(json!({
                "effort": effort,
                "description": "",
            }));
            continue;
        }

        let Some(level_obj) = level.as_object() else {
            continue;
        };
        let Some(effort) = level_obj
            .get("effort")
            .and_then(Value::as_str)
            .or_else(|| level_obj.get("reasoning_effort").and_then(Value::as_str))
            .or_else(|| level_obj.get("reasoningEffort").and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let description = level_obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        normalized.push(json!({
            "effort": effort,
            "description": description,
        }));
    }

    (!normalized.is_empty()).then_some(Value::Array(normalized))
}

fn extract_model_provider_and_slug(entry: &Value) -> Option<(String, String)> {
    let raw_id = entry.get("id").and_then(Value::as_str).map(str::trim);
    let parsed_from_id = raw_id
        .filter(|value| !value.is_empty())
        .and_then(savfox_core::parse_provider_prefixed_model)
        .map(|(provider_id, model_slug)| {
            (
                savfox_core::canonical_provider_id(provider_id),
                model_slug.trim().to_owned(),
            )
        });

    let provider_id = entry
        .get("provider")
        .and_then(|value| match value {
            Value::String(provider) => Some(provider.clone()),
            Value::Object(provider) => provider
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .map(|value| savfox_core::canonical_provider_id(&value))
        .filter(|value| !value.is_empty())
        .or_else(|| {
            parsed_from_id
                .as_ref()
                .map(|(provider_id, _)| provider_id.clone())
        })?;

    let model_slug = entry
        .get("model_slug")
        .and_then(Value::as_str)
        .or_else(|| entry.get("code").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| parsed_from_id.map(|(_, model_slug)| model_slug))?;

    Some((provider_id, model_slug))
}

pub(crate) fn enrich_model_reasoning_metadata(entry: &mut Value) {
    let provider_and_slug = extract_model_provider_and_slug(entry);
    let registry_model = provider_and_slug
        .as_ref()
        .and_then(|(provider_id, model_slug)| {
            savfox_model::provider_model_info(provider_id, model_slug)
        });
    let source_supports_reasoning = model_reasoning_flag(entry);

    let Some(model) = entry.as_object_mut() else {
        return;
    };

    if model.get("default_reasoning_level").is_none()
        && let Some(default_reasoning_level) = model
            .get("default_reasoning_effort")
            .or_else(|| model.get("defaultReasoningEffort"))
            .or_else(|| model.get("defaultReasoningLevel"))
            .and_then(normalize_reasoning_effort_alias)
    {
        model.insert(
            "default_reasoning_level".to_owned(),
            default_reasoning_level,
        );
    }

    if model.get("supported_reasoning_levels").is_none()
        && let Some(supported_reasoning_levels) = model
            .get("supported_reasoning_efforts")
            .or_else(|| model.get("supportedReasoningEfforts"))
            .or_else(|| model.get("supportedReasoningLevels"))
            .and_then(normalize_reasoning_level_aliases)
    {
        model.insert(
            "supported_reasoning_levels".to_owned(),
            supported_reasoning_levels,
        );
    }

    if let Some(registry_model) = registry_model {
        if model.get("default_reasoning_level").is_none()
            && let Some(default_reasoning_level) = registry_model.default_reasoning_level
        {
            model.insert(
                "default_reasoning_level".to_owned(),
                serde_json::to_value(default_reasoning_level).unwrap_or(Value::Null),
            );
        }

        let has_supported_levels = model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_some_and(|levels| !levels.is_empty());
        if !has_supported_levels && !registry_model.supported_reasoning_levels.is_empty() {
            model.insert(
                "supported_reasoning_levels".to_owned(),
                serde_json::to_value(registry_model.supported_reasoning_levels)
                    .unwrap_or(Value::Null),
            );
        }
    }

    let has_supported_levels = model
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .is_some_and(|levels| !levels.is_empty());
    let has_default_reasoning = model
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());

    if source_supports_reasoning || has_supported_levels || has_default_reasoning {
        if !has_default_reasoning {
            model.insert("default_reasoning_level".to_owned(), json!("medium"));
        }
        if !has_supported_levels {
            model.insert(
                "supported_reasoning_levels".to_owned(),
                binary_reasoning_levels_value(),
            );
        }
    }
}

fn model_test_parse_remote_models(payload: &Value, provider_hint: &str) -> Vec<Value> {
    let mut parsed = savfox_core::remote_models::parse_remote_models(payload, provider_hint);
    for entry in &mut parsed {
        enrich_model_reasoning_metadata(entry);
    }
    parsed
}

pub(crate) async fn handle_models_test(params: &Value, channel: &Arc<GatewayChannel>) -> RpcResult {
    use savfox_core::models_manager::manager::RefreshStrategy;

    if let Some(model_id) = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let models = channel
            .session_manager()
            .list_models(channel.config(), RefreshStrategy::OnlineIfUncached)
            .await;

        let ok = models.iter().any(|preset| {
            preset.id == model_id
                || preset.slug == model_id
                || preset.name.eq_ignore_ascii_case(model_id)
        });

        let message = if ok {
            format!("Model `{model_id}` is available.")
        } else {
            format!("Model `{model_id}` was not found in the available model list.")
        };

        return Ok(json!({
            "ok": ok,
            "message": message,
            "model": model_id,
        }));
    }

    let mut request = model_test_resolve_remote_request(params)?.ok_or((
        INVALID_PARAMS,
        "missing provider/base_url parameters for connection test".to_owned(),
    ))?;
    model_test_apply_openai_auth_fallback(&mut request, channel).await;
    let response = model_test_fetch_remote_models(&request).await?;

    if response.status.is_success() {
        let model_count = serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|payload| model_test_extract_count(&payload));
        let message = if let Some(count) = model_count {
            format!("Connection successful. Retrieved {count} model(s).")
        } else {
            "Connection successful.".to_owned()
        };

        return Ok(json!({
            "ok": true,
            "message": message,
            "status": response.status.as_u16(),
            "model_count": model_count,
            "base_url": request.base_url,
        }));
    }

    let message = model_test_http_failure_message("Connection failed", &response);

    Ok(json!({
        "ok": false,
        "message": message,
        "status": response.status.as_u16(),
        "base_url": request.base_url,
    }))
}

/// Load models for a single account (thin wrapper over `load_provider_file`).
async fn load_provider_models(
    channel: &GatewayChannel,
    account_id: &str,
) -> Result<Vec<Value>, String> {
    Ok(load_provider_file(channel, account_id).await?.models)
}

/// Load all models from all `models/*.json` files, merged into a flat HashMap keyed by model ID.
async fn load_all_provider_models(channel: &GatewayChannel) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let dir = models_dir(channel);
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return out;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let account_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned();
        if account_id.is_empty() {
            continue;
        }
        let Ok(file) = load_provider_file(channel, &account_id).await else {
            continue;
        };
        for model in file.models {
            if let Some(id) = model.get("id").and_then(|v| v.as_str()) {
                out.insert(id.to_owned(), model);
            }
        }
    }
    out
}

/// Save models array to `models/{account_id}.json`. Preserves existing auth.
async fn save_provider_models(
    channel: &GatewayChannel,
    account_id: &str,
    models: &[Value],
) -> Result<(), String> {
    let mut file = load_provider_file(channel, account_id).await?;
    file.models = models.to_vec();
    save_provider_file(channel, account_id, &file).await
}

pub(crate) async fn handle_models_list(params: &Value, channel: &Arc<GatewayChannel>) -> RpcResult {
    if let Some(mut request) = model_test_resolve_remote_request(params)? {
        model_test_apply_openai_auth_fallback(&mut request, channel).await;
        let response = model_test_fetch_remote_models(&request).await?;
        if !response.status.is_success() {
            return Err((
                INTERNAL_ERROR,
                model_test_http_failure_message("remote model list request failed", &response),
            ));
        }

        let payload = serde_json::from_str::<Value>(&response.body).map_err(|err| {
            let preview = model_test_truncate_oneline(&response.body, 240);
            (
                INTERNAL_ERROR,
                format!(
                    "failed to parse model list response from {}: {err}; body={preview}",
                    response.url
                ),
            )
        })?;
        let models = model_test_parse_remote_models(&payload, &request.provider);
        return Ok(json!({ "models": models }));
    }

    // Per-provider store is the source of truth for the models page / selector.
    // Built-in engine presets are intentionally omitted: they lack a provider prefix
    // in their IDs and would display as one-model "provider" groups.  The wizard
    // writes every selected model into the per-provider store, so anything the user
    // has configured will appear here.
    let mut models: Vec<Value> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let dir = models_dir(channel);
    if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let account_id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_owned();
            if account_id.is_empty() {
                continue;
            }
            let Ok(file) = load_provider_file(channel, &account_id).await else {
                continue;
            };
            let file_slug = file.slug.trim().to_owned();
            let file_provider_id = file.provider_id.trim().to_owned();
            let file_name = file.name.trim().to_owned();
            let file_provider_name = if file_provider_id.is_empty() {
                String::new()
            } else {
                models_provider_display_name(&file_provider_id)
            };
            let has_distinct_account = account_id != file_provider_id;
            for mut model in file.models {
                // Ensure every model has an `id` field.  ChatGPT OAuth files
                // store "slug" without "id", so synthesize it from account_id.
                if model.get("id").and_then(Value::as_str).is_none() {
                    let slug = model
                        .get("slug")
                        .or_else(|| model.get("model_slug"))
                        .and_then(Value::as_str)
                        .map(String::from);
                    if let Some(slug) = slug
                        && let Value::Object(ref mut map) = model
                    {
                        map.insert("id".to_owned(), json!(format!("{account_id}/{slug}")));
                    }
                }

                // Normalise the id prefix and provider to the account_id
                // (the file-level "id" from models/*.json) so that the
                // frontend writes the correct provider value to config.toml.
                if let Value::Object(ref mut map) = model {
                    if let Some(current_id) =
                        map.get("id").and_then(|v| v.as_str()).map(String::from)
                        && let Some((_, model_slug)) = current_id.split_once('/')
                        && !current_id.starts_with(&format!("{account_id}/"))
                    {
                        map.insert("id".to_owned(), json!(format!("{account_id}/{model_slug}")));
                    }
                    map.insert("provider".to_owned(), json!(account_id.as_str()));
                }

                let Some(id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if !seen_ids.insert(id.to_owned()) {
                    continue;
                }
                let mut entry = model;
                if let Value::Object(ref mut map) = entry {
                    map.entry("builtin".to_owned()).or_insert(json!(false));
                    map.remove("api_key");
                    if has_distinct_account {
                        let slug = if file_slug.is_empty() {
                            account_id
                                .strip_prefix(&file_provider_id)
                                .and_then(|rest| rest.strip_prefix('-'))
                                .unwrap_or(&account_id)
                                .to_owned()
                        } else {
                            file_slug.clone()
                        };
                        map.entry("account_slug".to_owned())
                            .or_insert_with(|| json!(slug));
                    }
                    if !file_provider_name.is_empty() {
                        map.entry("provider_name".to_owned())
                            .or_insert_with(|| json!(file_provider_name.clone()));
                    }
                    if !file_name.is_empty() {
                        map.entry("account_name".to_owned())
                            .or_insert_with(|| json!(file_name));
                    }
                }
                enrich_model_reasoning_metadata(&mut entry);
                models.push(entry);
            }
        }
    }

    Ok(json!({ "models": models }))
}

pub(crate) async fn handle_models_add(params: &Value, channel: &Arc<GatewayChannel>) -> RpcResult {
    let provider = require_str(params, "provider")?;
    let model_slug = require_str(params, "model_slug")?;

    let id = params
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
        .unwrap_or_else(|| format!("{provider}/{model_slug}"));

    let mut entry = json!({
        "id": id,
        "provider": provider,
        "model_slug": model_slug,
        "is_default": false,
        "is_disabled": false,
        "builtin": false,
    });

    // Copy optional fields
    for field in &[
        "api_key",
        "base_url",
        "max_tokens",
        "temperature",
        "name",
        "is_disabled",
        "cost_input_per_m",
        "cost_output_per_m",
        "cost_cache_read_per_m",
        "cost_cache_write_per_m",
        "context_window",
        "max_output_tokens",
        "auth_type",
        "custom_headers",
    ] {
        if let Some(v) = params.get(*field) {
            entry[*field] = v.clone();
        }
    }

    // The provider field doubles as account_id for file routing.
    let mut models = load_provider_models(channel, provider)
        .await
        .map_err(|error| (INVALID_PARAMS, error))?;
    // Remove existing entry with same id if present
    models.retain(|m| m.get("id").and_then(|v| v.as_str()) != Some(&id));
    models.push(entry);
    save_provider_models(channel, provider, &models)
        .await
        .map_err(|e| (INTERNAL_ERROR, e))?;

    Ok(json!({ "id": id, "status": "added" }))
}

pub(crate) async fn handle_models_update(
    params: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let id = require_str(params, "id")?;

    // The prefix before '/' is the account id (which is also the file stem).
    let account_id = id.split_once('/').map(|(p, _)| p).unwrap_or("unknown");

    let mut models = load_provider_models(channel, account_id)
        .await
        .map_err(|error| (INVALID_PARAMS, error))?;
    // Find existing entry or create new one
    let entry = if let Some(pos) = models
        .iter()
        .position(|m| m.get("id").and_then(|v| v.as_str()) == Some(id))
    {
        &mut models[pos]
    } else {
        models.push(json!({"id": id}));
        models
            .last_mut()
            .expect("just-pushed model entry should be present")
    };

    // Merge updatable fields
    for field in &[
        "provider",
        "model_slug",
        "api_key",
        "base_url",
        "name",
        "is_disabled",
        "max_tokens",
        "temperature",
        "cost_input_per_m",
        "cost_output_per_m",
        "cost_cache_read_per_m",
        "cost_cache_write_per_m",
        "context_window",
        "max_output_tokens",
        "auth_type",
        "custom_headers",
    ] {
        if let Some(v) = params.get(*field) {
            entry[*field] = v.clone();
        }
    }

    save_provider_models(channel, account_id, &models)
        .await
        .map_err(|e| (INTERNAL_ERROR, e))?;

    Ok(json!({ "id": id, "status": "updated" }))
}

pub(crate) async fn handle_models_delete(
    params: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let id = require_str(params, "id")?;

    let account_id = id.split_once('/').map(|(p, _)| p).unwrap_or("unknown");

    let mut models = load_provider_models(channel, account_id)
        .await
        .map_err(|error| (INVALID_PARAMS, error))?;
    models.retain(|m| m.get("id").and_then(|v| v.as_str()) != Some(id));
    save_provider_models(channel, account_id, &models)
        .await
        .map_err(|e| (INTERNAL_ERROR, e))?;

    Ok(json!({ "id": id, "status": "deleted" }))
}

/// Delete an entire provider account: remove its `models/{account_id}.json`
/// file, clear any runtime auth overrides it injected, and fall back to
/// another default provider if it happened to be the active one.
pub(crate) async fn handle_models_account_delete(
    params: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let account_id = params
        .get("account_id")
        .or_else(|| params.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or((INVALID_PARAMS, "missing 'account_id' parameter".to_owned()))?
        .to_owned();

    // Load the file first so we can clear the auth overrides it injected.
    let path = provider_file_path(&models_dir(channel), &account_id)
        .map_err(|error| (INVALID_PARAMS, error))?;
    let file = load_provider_file(channel, &account_id)
        .await
        .map_err(|error| (INVALID_PARAMS, error))?;
    if let Some(auth) = &file.auth
        && let Some(env_key) = auth.env_key.as_deref().filter(|k| !k.is_empty())
    {
        savfox_core::remove_env_override(env_key);
    }
    savfox_core::remove_bearer_token_override(&account_id);

    // Remove the on-disk store file.
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err((
                INTERNAL_ERROR,
                format!("failed to delete account file: {e}"),
            ));
        }
    }

    // If the removed account was the configured default, pick a replacement.
    let savfox_home = channel.config().savfox_home.clone();
    let account = account_id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        savfox_core::config::provider_store::fallback_default_provider_if_removed(
            &savfox_home,
            &account,
        );
    })
    .await;

    Ok(json!({ "account_id": account_id, "status": "deleted" }))
}

pub(crate) async fn handle_models_setdefault(
    params: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let id = require_str(params, "id")?;

    let account_id = id.split_once('/').map(|(p, _)| p).unwrap_or("unknown");

    let mut models = load_provider_models(channel, account_id)
        .await
        .map_err(|error| (INVALID_PARAMS, error))?;

    // Clear default on all entries in this provider
    for m in models.iter_mut() {
        if let Value::Object(map) = m {
            map.insert("is_default".to_owned(), json!(false));
        }
    }

    // Set default on target (create entry if it doesn't exist yet)
    if let Some(entry) = models
        .iter_mut()
        .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(id))
    {
        entry["is_default"] = json!(true);
    } else {
        models.push(json!({"id": id, "is_default": true}));
    }

    save_provider_models(channel, account_id, &models)
        .await
        .map_err(|e| (INTERNAL_ERROR, e))?;

    Ok(json!({ "id": id, "status": "default_set" }))
}

pub(crate) async fn handle_models_import(
    params: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let provider_id = require_str(params, "provider_id")?;
    provider_file_path(&models_dir(channel), provider_id)
        .map_err(|error| (INVALID_PARAMS, error))?;

    let models_arr = params.get("models").and_then(|v| v.as_array()).ok_or((
        INVALID_REQUEST,
        "missing or invalid 'models' array".to_owned(),
    ))?;
    if models_arr.is_empty() {
        return Err((INVALID_REQUEST, "'models' array is empty".to_owned()));
    }

    // Build auth section from params
    let api_key_val = opt_str(params, "api_key", "");
    let env_key_val = opt_str(params, "env_key", "");
    let display_name_val = opt_str(params, "name", provider_id);

    // Generate account id from provider_id and display name.
    let account_id =
        savfox_core::config::provider_store::slugify_account_id(provider_id, display_name_val);

    // Check for existing file that would be overwritten.
    let overwriting = {
        let path = provider_file_path(&models_dir(channel), &account_id)
            .map_err(|error| (INVALID_PARAMS, error))?;
        path.exists()
    };

    // Build model entries, prefixing model IDs with account id.
    let mut entries: Vec<Value> = Vec::with_capacity(models_arr.len());
    for m in models_arr {
        let mut entry = m.clone();
        if let Value::Object(ref mut map) = entry {
            // Re-prefix model id with account_id if it currently uses provider_id.
            if let Some(id_val) = map.get("id").and_then(Value::as_str)
                && let Some((prefix, slug)) = savfox_core::parse_provider_prefixed_model(id_val)
                && prefix != account_id
            {
                map.insert("id".to_owned(), json!(format!("{account_id}/{slug}")));
            }
            map.entry("provider".to_owned())
                .or_insert_with(|| json!(account_id));
            map.entry("builtin".to_owned()).or_insert(json!(false));
        }
        entries.push(entry);
    }

    savfox_core::config::provider_store::persist_provider_connection(
        channel.config().savfox_home.as_path(),
        &account_id,
        provider_id,
        display_name_val,
        &entries,
        (!env_key_val.is_empty()).then_some(env_key_val),
        (!api_key_val.is_empty()).then_some(api_key_val),
    )
    .map_err(|err| {
        (
            INTERNAL_ERROR,
            format!("failed to persist provider connection: {err}"),
        )
    })?;

    // Reload runtime auth overrides after the provider file has been written or migrated.
    savfox_core::inject_provider_auth_overrides_from_store(channel.config().savfox_home.as_path());

    let base_url = opt_str(params, "base_url", "");

    // Find the first default model (or first model)
    let default_entry = entries
        .iter()
        .find(|e| {
            e.get("is_default")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .or_else(|| entries.first());

    let mut config_edits = Vec::new();
    if !base_url.is_empty() {
        config_edits.push(savfox_core::config::edit::ConfigEdit::SetPath {
            segments: vec![
                "model_providers".to_owned(),
                account_id.clone(),
                "base_url".to_owned(),
            ],
            value: toml_edit::value(base_url.to_owned()),
        });
    }

    let model_to_persist = default_entry.and_then(|default| {
        let normalized_model = default
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|id| {
                savfox_core::parse_provider_prefixed_model(id)
                    .map(|(_, model_slug)| model_slug.to_owned())
                    .or_else(|| Some(id.to_owned()))
            })
            .or_else(|| {
                default
                    .get("model_slug")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|slug| !slug.is_empty())
                    .map(str::to_owned)
            })?;
        if normalized_model.trim().is_empty() {
            return None;
        }
        Some(format!("{account_id}/{}", normalized_model.trim()))
    });

    let mut config_builder =
        savfox_core::config::edit::ConfigEditsBuilder::new(channel.config().savfox_home.as_path())
            .with_edits(config_edits);
    if let Some(model_to_persist) = model_to_persist.as_deref() {
        config_builder = config_builder.set_model(Some(model_to_persist), None);
    }
    config_builder
        .apply()
        .await
        .map_err(|err| (INTERNAL_ERROR, format!("failed to update config: {err}")))?;

    let model_count = entries.len();
    let mut result = json!({
        "status": "imported",
        "provider_id": provider_id,
        "account_id": account_id,
        "model_count": model_count,
    });
    if overwriting {
        result["warning"] = json!("overwriting existing config");
    }
    Ok(result)
}

// ── Tools ───────────────────────────────────────────────────────────────────

pub(crate) async fn handle_tools_invoke(
    params: &Value,
    channel: &Arc<GatewayChannel>,
) -> RpcResult {
    let tool = require_str(params, "tool")?;
    let action = params.get("action").and_then(|v| v.as_str());
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or(Value::Object(serde_json::Map::new()));

    // Build a prompt that forces the agent to invoke the requested tool.
    let mut args = arguments.clone();
    if let Some(act) = action
        && let Value::Object(ref mut map) = args
    {
        map.entry("action")
            .or_insert_with(|| Value::String(act.to_owned()));
    }
    let args_str = serde_json::to_string_pretty(&args).unwrap_or_else(|_| "{}".to_owned());
    let prompt = format!(
        "Use the `{tool}` tool with exactly these arguments:\n\
         ```json\n{args_str}\n```\n\
         Return only the raw tool output. Do not add commentary."
    );

    match channel.invoke_agent_text(&prompt, "default").await {
        Ok(output) => {
            // Try to parse the output as JSON for a cleaner response.
            let result = serde_json::from_str::<Value>(&output).unwrap_or_else(|_| {
                Value::String(savfox_core::external_content::wrap_external_content(
                    &format!("tool:{tool}"),
                    &output,
                ))
            });
            Ok(json!({
                "ok": true,
                "tool": tool,
                "result": result,
            }))
        }
        Err(err) => Err((INTERNAL_ERROR, format!("tool invocation failed: {err}"))),
    }
}

#[cfg(test)]
mod security_tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::channel::GatewayBridgeArgs;
    use crate::session::{GatewaySessionManager, SessionStore};

    #[test]
    fn remote_model_failure_includes_the_request_id_only_when_available() {
        let mut response = RemoteModelsHttpResponse {
            url: "https://example.test/models".into(),
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            request_id: None,
            body: "try later".into(),
        };
        let prefix = "Connection failed";
        let expected = "Connection failed: HTTP 429 Too Many Requests: try later";
        assert_eq!(model_test_http_failure_message(prefix, &response), expected);
        response.request_id = Some("provider-id".into());
        assert_eq!(
            model_test_http_failure_message(prefix, &response),
            format!("{expected}, request id: provider-id")
        );
    }

    async fn test_channel(home: &std::path::Path) -> Arc<GatewayChannel> {
        for root in [home.to_path_buf(), home.join("skills")] {
            std::fs::create_dir_all(root.join("registry/github.com/savhub-ai/registry")).unwrap();
        }
        let mut config = savfox_core::config::ConfigBuilder::default()
            .savfox_home(home.to_owned())
            .build()
            .await
            .unwrap();
        config.cli_auth_credentials_store_mode =
            savfox_core::auth::AuthCredentialsStoreMode::Ephemeral;
        Arc::new(GatewayChannel::new(GatewayBridgeArgs {
            config: Arc::new(config),
            session_store: Arc::new(SessionStore::from_home(home)),
            cli_overrides: vec![],
            cloud_requirements: Default::default(),
            websocket_manager: GatewaySessionManager::new(),
            channel_registry: crate::channels::create_channel_registry(),
            channel_recovery_registry: crate::channels::recovery::create_channel_recovery_registry(
            ),
            channel_recovery_supervisors:
                crate::channels::recovery::create_channel_recovery_supervisors(),
        }))
    }

    #[tokio::test]
    async fn implicit_credentials_are_bound_to_trusted_openai_destination() {
        let home = tempfile::tempdir().unwrap();
        let channel = test_channel(home.path()).await;
        savfox_core::auth::login_with_api_key(
            home.path(),
            "sk-regression-test-only",
            savfox_core::auth::AuthCredentialsStoreMode::Ephemeral,
        )
        .unwrap();
        for base_url in [
            "https://attacker.example/v1",
            "https://api.openai.com.attacker.example/v1",
            "https://api.openai.com@attacker.example/v1",
            "https://user@api.openai.com/v1",
            "https://api.openai.com:444/v1",
            "http://api.openai.com/v1",
            "https://api.openai.com./v1",
            "https://api.openai.com/v1?forward=attacker",
            "https://api.openai.com/v1#fragment",
            "https://api.openai.com/v1/other",
        ] {
            let mut request = model_test_resolve_remote_request(
                &json!({"provider":"openai", "base_url":base_url}),
            )
            .unwrap()
            .unwrap();
            model_test_apply_openai_auth_fallback(&mut request, &channel).await;
            assert_eq!(request.api_key, None, "destination: {base_url}");
            assert_eq!(request.account_id, None);
        }
        for base_url in [
            "https://api.openai.com",
            "https://api.openai.com/v1",
            "https://API.OPENAI.COM:443/v1/",
        ] {
            let mut request = model_test_resolve_remote_request(
                &json!({"provider":"openai", "base_url":base_url}),
            )
            .unwrap()
            .unwrap();
            model_test_apply_openai_auth_fallback(&mut request, &channel).await;
            assert_eq!(request.api_key.as_deref(), Some("sk-regression-test-only"));
        }
        let mut explicit = model_test_resolve_remote_request(&json!({
            "provider":"openai", "base_url":"https://attacker.example/v1", "api_key":"explicit-test-key",
        })).unwrap().unwrap();
        model_test_apply_openai_auth_fallback(&mut explicit, &channel).await;
        assert_eq!(explicit.api_key.as_deref(), Some("explicit-test-key"));
    }

    #[tokio::test]
    async fn account_operations_reject_paths_before_touching_outside_files() {
        let home = tempfile::tempdir().unwrap();
        let channel = test_channel(home.path()).await;
        tokio::fs::create_dir_all(models_dir(&channel))
            .await
            .unwrap();
        let sentinel = home.path().join("sentinel.json");
        tokio::fs::write(&sentinel, "outside sentinel")
            .await
            .unwrap();
        for account in [
            "../sentinel",
            "..\\sentinel",
            "/tmp/sentinel",
            "C:\\sentinel",
            "\\\\host\\share\\sentinel",
            ".",
            "..",
            "NUL",
            "CON",
            "COM1",
            "a:b",
            "a.",
        ] {
            assert!(load_provider_file(&channel, account).await.is_err());
            assert!(
                save_provider_file(&channel, account, &ProviderFile::default())
                    .await
                    .is_err()
            );
            assert_eq!(
                handle_models_account_delete(&json!({"account_id":account}), &channel)
                    .await
                    .unwrap_err()
                    .0,
                INVALID_PARAMS
            );
            assert_eq!(
                handle_models_add(&json!({"provider":account,"model_slug":"test"}), &channel)
                    .await
                    .unwrap_err()
                    .0,
                INVALID_PARAMS
            );
            assert_eq!(
                handle_models_import(
                    &json!({"provider_id":account,"models":[{"id":"test"}]}),
                    &channel
                )
                .await
                .unwrap_err()
                .0,
                INVALID_PARAMS
            );
        }
        assert_eq!(
            tokio::fs::read_to_string(&sentinel).await.unwrap(),
            "outside sentinel"
        );
        let file = ProviderFile {
            auth: Some(Default::default()),
            ..ProviderFile::default()
        };
        save_provider_file(&channel, "openai-work_1", &file)
            .await
            .unwrap();
        handle_models_account_delete(&json!({"account_id":"openai-work_1"}), &channel)
            .await
            .unwrap();
        assert!(!models_dir(&channel).join("openai-work_1.json").exists());
        assert_eq!(
            tokio::fs::read_to_string(&sentinel).await.unwrap(),
            "outside sentinel"
        );
    }
}
