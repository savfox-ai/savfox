//! Platform-independent permission boundaries shared by UI and native clients.
use serde::{Deserialize, Serialize};

/// String-valued wire enums preserve future modes when editing settings.
#[macro_export]
macro_rules! open_string_enum {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum $name {
            $($variant,)+
            Other(String),
        }

        impl $name {
            #[must_use]
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value,)+
                    Self::Other(value) => value.as_str(),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Ok(match value.as_str() {
                    $($value => Self::$variant,)+
                    _ => Self::Other(value),
                })
            }
        }
    };
}

open_string_enum!(AgentSandboxMode {
    ReadOnly => "read-only",
    WorkspaceWrite => "workspace-write",
    DangerFullAccess => "danger-full-access",
});

open_string_enum!(AgentApprovalMode {
    Untrusted => "untrusted",
    OnFailure => "on-failure",
    OnRequest => "on-request",
    Granular => "granular",
    Never => "never",
});

// How an agent entry point handles a request that crosses its permission
// boundary. This is deliberately separate from the sandbox policy: an
// unattended entry point does not imply full host access.
open_string_enum!(AgentExecutionMode {
    Interactive => "interactive",
    Unattended => "unattended",
    AutoReview => "auto-review",
});

/// Canonical capability and boundary behavior for a built-in agent preset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentPresetBoundary {
    pub sandbox: AgentSandboxMode,
    /// Legacy compatibility value. New runtimes use `execution_mode`.
    pub approval: AgentApprovalMode,
    pub execution_mode: AgentExecutionMode,
}

/// Return the canonical security boundary for a built-in Gateway agent
/// preset. Frontends must use this mapping rather than reimplementing it.
#[must_use]
pub fn agent_preset_boundary(id: &str) -> Option<AgentPresetBoundary> {
    match id {
        "minimal" | "messaging" => Some(AgentPresetBoundary {
            sandbox: AgentSandboxMode::ReadOnly,
            approval: AgentApprovalMode::OnRequest,
            execution_mode: AgentExecutionMode::Interactive,
        }),
        "coding" | "full" => Some(AgentPresetBoundary {
            sandbox: AgentSandboxMode::WorkspaceWrite,
            approval: AgentApprovalMode::OnRequest,
            execution_mode: AgentExecutionMode::Interactive,
        }),
        "unrestricted" => Some(AgentPresetBoundary {
            sandbox: AgentSandboxMode::DangerFullAccess,
            approval: AgentApprovalMode::Never,
            execution_mode: AgentExecutionMode::Unattended,
        }),
        _ => None,
    }
}
