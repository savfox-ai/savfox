use std::path::PathBuf;

use savfox_app_server_protocol as api;
use savfox_app_server_protocol::{
    ConfigBatchWriteParams, ConfigReadParams, ConfigReadResponse, ConfigRequirements,
    ConfigRequirementsReadResponse, ConfigValueWriteParams, ConfigWriteErrorCode,
    ConfigWriteResponse, JSONRPCErrorError, SandboxMode,
};
use savfox_core::config::{ConfigService, ConfigServiceError, layers};
use savfox_core::config_loader::{
    CloudRequirementsLoader, ConfigRequirementsToml, LoaderOverrides,
    ResidencyRequirement as CoreResidencyRequirement,
    SandboxModeRequirement as CoreSandboxModeRequirement,
};
use serde_json::json;
use toml::Value as TomlValue;

use crate::error_code::{INTERNAL_ERROR_CODE, INVALID_REQUEST_ERROR_CODE};

#[derive(Clone)]
pub(crate) struct ConfigApi {
    service: ConfigService,
}

impl ConfigApi {
    pub(crate) fn new(
        savfox_home: PathBuf,
        cli_overrides: Vec<(String, TomlValue)>,
        loader_overrides: LoaderOverrides,
        cloud_requirements: CloudRequirementsLoader,
    ) -> Self {
        Self {
            service: ConfigService::new(
                savfox_home,
                cli_overrides,
                loader_overrides,
                cloud_requirements,
            ),
        }
    }

    pub(crate) async fn read(
        &self,
        params: ConfigReadParams,
    ) -> Result<ConfigReadResponse, JSONRPCErrorError> {
        let snapshot = self
            .service
            .read(params.cwd.as_deref(), params.include_layers)
            .await
            .map_err(map_error)?;
        let config = serde_json::from_value(snapshot.config).map_err(|err| JSONRPCErrorError {
            code: INTERNAL_ERROR_CODE,
            message: format!("failed to deserialize configuration: {err}"),
            data: None,
        })?;
        Ok(ConfigReadResponse {
            config,
            origins: snapshot
                .origins
                .into_iter()
                .map(|(k, meta)| (k, metadata(meta)))
                .collect(),
            layers: snapshot.layers.map(|layers| {
                layers
                    .into_iter()
                    .map(|layer| api::ConfigLayer {
                        name: source(layer.name),
                        version: layer.version,
                        config: layer.config,
                        disabled_reason: layer.disabled_reason,
                    })
                    .collect()
            }),
        })
    }

    pub(crate) async fn config_requirements_read(
        &self,
    ) -> Result<ConfigRequirementsReadResponse, JSONRPCErrorError> {
        let requirements = self
            .service
            .read_requirements()
            .await
            .map_err(map_error)?
            .map(map_requirements_toml_to_api);

        Ok(ConfigRequirementsReadResponse { requirements })
    }

    pub(crate) async fn write_value(
        &self,
        params: ConfigValueWriteParams,
    ) -> Result<ConfigWriteResponse, JSONRPCErrorError> {
        self.batch_write(ConfigBatchWriteParams {
            edits: vec![api::ConfigEdit {
                key_path: params.key_path,
                value: params.value,
                merge_strategy: params.merge_strategy,
            }],
            file_path: params.file_path,
            expected_version: params.expected_version,
        })
        .await
    }

    pub(crate) async fn batch_write(
        &self,
        params: ConfigBatchWriteParams,
    ) -> Result<ConfigWriteResponse, JSONRPCErrorError> {
        let edits = params
            .edits
            .into_iter()
            .map(|edit| {
                let strategy = match edit.merge_strategy {
                    api::MergeStrategy::Replace => layers::MergeStrategy::Replace,
                    api::MergeStrategy::Upsert => layers::MergeStrategy::Upsert,
                };
                (edit.key_path, edit.value, strategy)
            })
            .collect();
        let result = self
            .service
            .apply_edits(params.file_path, params.expected_version, edits)
            .await
            .map_err(map_error)?;
        Ok(ConfigWriteResponse {
            status: match result.status {
                layers::WriteStatus::Ok => api::WriteStatus::Ok,
                layers::WriteStatus::OkOverridden => api::WriteStatus::OkOverridden,
            },
            version: result.version,
            file_path: result.file_path,
            overridden_metadata: result.overridden_metadata.map(|m| api::OverriddenMetadata {
                message: m.message,
                overriding_layer: metadata(m.overriding_layer),
                effective_value: m.effective_value,
            }),
        })
    }
}

fn source(layer: layers::ConfigLayerSource) -> api::ConfigLayerSource {
    use layers::ConfigLayerSource as Source;
    match layer {
        Source::User { file } => api::ConfigLayerSource::User { file },
        Source::System { file } => api::ConfigLayerSource::System { file },
        Source::Project { dot_savfox_folder } => {
            api::ConfigLayerSource::Project { dot_savfox_folder }
        }
        Source::Mdm { domain, key } => api::ConfigLayerSource::Mdm { domain, key },
        Source::SessionFlags => api::ConfigLayerSource::SessionFlags,
    }
}

fn metadata(meta: layers::ConfigLayerMetadata) -> api::ConfigLayerMetadata {
    api::ConfigLayerMetadata {
        name: source(meta.name),
        version: meta.version,
    }
}

fn map_requirements_toml_to_api(requirements: ConfigRequirementsToml) -> ConfigRequirements {
    ConfigRequirements {
        allowed_approval_policies: requirements.allowed_approval_policies.map(|policies| {
            policies
                .into_iter()
                .map(savfox_app_server_protocol::AskForApproval::from)
                .collect()
        }),
        allowed_sandbox_modes: requirements.allowed_sandbox_modes.map(|modes| {
            modes
                .into_iter()
                .filter_map(map_sandbox_mode_requirement_to_api)
                .collect()
        }),
        enforce_residency: requirements
            .enforce_residency
            .map(map_residency_requirement_to_api),
    }
}

fn map_sandbox_mode_requirement_to_api(mode: CoreSandboxModeRequirement) -> Option<SandboxMode> {
    match mode {
        CoreSandboxModeRequirement::ReadOnly => Some(SandboxMode::ReadOnly),
        CoreSandboxModeRequirement::WorkspaceWrite => Some(SandboxMode::WorkspaceWrite),
        CoreSandboxModeRequirement::DangerFullAccess => Some(SandboxMode::DangerFullAccess),
        CoreSandboxModeRequirement::ExternalSandbox => None,
    }
}

fn map_residency_requirement_to_api(
    residency: CoreResidencyRequirement,
) -> savfox_app_server_protocol::ResidencyRequirement {
    match residency {
        CoreResidencyRequirement::Us => savfox_app_server_protocol::ResidencyRequirement::Us,
    }
}

fn map_error(err: ConfigServiceError) -> JSONRPCErrorError {
    if let Some(code) = err.write_error_code() {
        use layers::ConfigWriteErrorCode as Code;
        let code = match code {
            Code::ConfigLayerReadonly => ConfigWriteErrorCode::ConfigLayerReadonly,
            Code::ConfigVersionConflict => ConfigWriteErrorCode::ConfigVersionConflict,
            Code::ConfigValidationError => ConfigWriteErrorCode::ConfigValidationError,
            Code::ConfigPathNotFound => ConfigWriteErrorCode::ConfigPathNotFound,
            Code::ConfigSchemaUnknownKey => ConfigWriteErrorCode::ConfigSchemaUnknownKey,
            Code::UserLayerNotFound => ConfigWriteErrorCode::UserLayerNotFound,
        };
        return config_write_error(code, err.to_string());
    }

    JSONRPCErrorError {
        code: INTERNAL_ERROR_CODE,
        message: err.to_string(),
        data: None,
    }
}

fn config_write_error(code: ConfigWriteErrorCode, message: impl Into<String>) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: INVALID_REQUEST_ERROR_CODE,
        message: message.into(),
        data: Some(json!({
            "config_write_error_code": code,
        })),
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use savfox_protocol::protocol::AskForApproval as CoreAskForApproval;

    use super::*;

    #[test]
    fn map_requirements_toml_to_api_converts_core_enums() {
        let requirements = ConfigRequirementsToml {
            allowed_approval_policies: Some(vec![
                CoreAskForApproval::Never,
                CoreAskForApproval::OnRequest,
            ]),
            allowed_sandbox_modes: Some(vec![
                CoreSandboxModeRequirement::ReadOnly,
                CoreSandboxModeRequirement::ExternalSandbox,
            ]),
            mcp_servers: None,
            rules: None,
            enforce_residency: Some(CoreResidencyRequirement::Us),
        };

        let mapped = map_requirements_toml_to_api(requirements);

        assert_eq!(
            mapped.allowed_approval_policies,
            Some(vec![
                savfox_app_server_protocol::AskForApproval::Never,
                savfox_app_server_protocol::AskForApproval::OnRequest,
            ])
        );
        assert_eq!(
            mapped.allowed_sandbox_modes,
            Some(vec![SandboxMode::ReadOnly]),
        );
        assert_eq!(
            mapped.enforce_residency,
            Some(savfox_app_server_protocol::ResidencyRequirement::Us),
        );
    }
}
