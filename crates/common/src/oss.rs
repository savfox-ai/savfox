//! OSS provider utilities shared between TUI and exec.

use std::io;

use savfox_core::config::Config;
use savfox_core::{
    LMSTUDIO_OSS_PROVIDER_ID, OLLAMA_CHAT_PROVIDER_ID, OLLAMA_OSS_PROVIDER_ID, WireApi,
};
use savfox_protocol::protocol::DeprecationNoticeEvent;

/// Returns the default model for a given OSS provider.
#[must_use]
pub fn get_default_model_for_oss_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        LMSTUDIO_OSS_PROVIDER_ID => Some(savfox_local_models::lmstudio::DEFAULT_OSS_MODEL),
        OLLAMA_OSS_PROVIDER_ID | OLLAMA_CHAT_PROVIDER_ID => {
            Some(savfox_local_models::ollama::DEFAULT_OSS_MODEL)
        }
        _ => None,
    }
}

/// Returns a deprecation notice if Ollama doesn't support the responses wire API.
pub async fn ollama_chat_deprecation_notice(
    config: &Config,
) -> io::Result<Option<DeprecationNoticeEvent>> {
    if config.model_provider_id != OLLAMA_OSS_PROVIDER_ID
        || config.model_provider.wire_api != WireApi::Responses
    {
        return Ok(None);
    }

    Ok(None)
}

/// Ensures the specified OSS provider is ready (models downloaded, service reachable).
pub async fn ensure_oss_provider_ready(
    provider_id: &str,
    config: &Config,
) -> Result<(), std::io::Error> {
    let provider_key = match provider_id {
        LMSTUDIO_OSS_PROVIDER_ID => LMSTUDIO_OSS_PROVIDER_ID,
        OLLAMA_OSS_PROVIDER_ID | OLLAMA_CHAT_PROVIDER_ID => OLLAMA_OSS_PROVIDER_ID,
        _ => return Ok(()),
    };
    let provider = config.model_providers.get(provider_key).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("OSS setup failed: Built-in provider {provider_key} not found"),
        )
    })?;
    let base_url = provider.base_url.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "OSS setup failed: oss provider must have a base_url",
        )
    })?;
    let client = savfox_core::default_client::build_reqwest_client();
    let model = config.model.as_deref();
    if provider_key == LMSTUDIO_OSS_PROVIDER_ID {
        savfox_local_models::lmstudio::ensure_oss_ready(client, base_url, model).await
    } else {
        savfox_local_models::ollama::ensure_oss_ready(client, base_url, model).await
    }
    .map_err(|e| io::Error::other(format!("OSS setup failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_default_model_for_provider_lmstudio() {
        let result = get_default_model_for_oss_provider(LMSTUDIO_OSS_PROVIDER_ID);
        assert_eq!(
            result,
            Some(savfox_local_models::lmstudio::DEFAULT_OSS_MODEL)
        );
    }

    #[test]
    fn test_get_default_model_for_provider_ollama() {
        let result = get_default_model_for_oss_provider(OLLAMA_OSS_PROVIDER_ID);
        assert_eq!(result, Some(savfox_local_models::ollama::DEFAULT_OSS_MODEL));
    }

    #[test]
    fn test_get_default_model_for_provider_unknown() {
        let result = get_default_model_for_oss_provider("unknown-provider");
        assert_eq!(result, None);
    }
}
