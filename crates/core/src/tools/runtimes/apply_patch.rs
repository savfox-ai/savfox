//! Apply Patch runtime: executes verified patches under the orchestrator.
//!
//! Assumes `apply_patch` verification/approval happened upstream. Reuses that
//! decision to avoid re-prompting, builds the self-invocation command for
//! `savfox --savfox-run-as-apply-patch`, and runs under the current
//! `SandboxAttempt` with a minimal environment.
use std::collections::HashMap;
use std::path::PathBuf;

use futures::future::BoxFuture;
use savfox_apply_patch::ApplyPatchAction;
use savfox_protocol::protocol::{AskForApproval, FileChange, ReviewDecision};
use savfox_utils::absolute_path::AbsolutePathBuf;

use crate::SAVFOX_APPLY_PATCH_ARG1;
use crate::error::{SandboxErr, SavfoxError};
use crate::exec::ExecToolCallOutput;
use crate::sandboxing::{CommandSpec, SandboxPermissions, execute_env};
use crate::tools::sandboxing::{
    Approvable, ApprovalCtx, ExecApprovalRequirement, SandboxAttempt, Sandboxable,
    SandboxablePreference, ToolCtx, ToolError, ToolRuntime, with_cached_approval,
};

#[derive(Debug)]
pub struct ApplyPatchRequest {
    pub action: ApplyPatchAction,
    pub file_paths: Vec<AbsolutePathBuf>,
    pub changes: std::collections::HashMap<PathBuf, FileChange>,
    pub exec_approval_requirement: ExecApprovalRequirement,
    pub timeout_ms: Option<u64>,
    pub savfox_exe: Option<PathBuf>,
}

#[derive(Default)]
pub struct ApplyPatchRuntime;

impl ApplyPatchRuntime {
    pub fn new() -> Self {
        Self
    }

    fn build_command_spec(req: &ApplyPatchRequest) -> Result<CommandSpec, ToolError> {
        use std::env;
        let exe = if let Some(path) = &req.savfox_exe {
            path.clone()
        } else {
            env::current_exe()
                .map_err(|e| ToolError::Rejected(format!("failed to determine savfox exe: {e}")))?
        };
        let program = exe.to_string_lossy().to_string();
        Ok(CommandSpec {
            program,
            args: vec![SAVFOX_APPLY_PATCH_ARG1.to_owned(), req.action.patch.clone()],
            cwd: req.action.cwd.clone(),
            expiration: req.timeout_ms.into(),
            // Run apply_patch with a minimal environment for determinism and to avoid leaks.
            env: HashMap::new(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            justification: None,
        })
    }

    fn stdout_stream(ctx: &ToolCtx<'_>) -> Option<crate::exec::StdoutStream> {
        Some(crate::exec::StdoutStream {
            sub_id: ctx.turn.sub_id.clone(),
            call_id: ctx.call_id.clone(),
            tx_event: ctx.session.get_tx_event(),
        })
    }
}

impl Sandboxable for ApplyPatchRuntime {
    fn sandbox_preference(&self) -> SandboxablePreference {
        SandboxablePreference::Auto
    }
    fn escalate_on_failure(&self) -> bool {
        true
    }
}

impl Approvable<ApplyPatchRequest> for ApplyPatchRuntime {
    type ApprovalKey = AbsolutePathBuf;

    fn approval_keys(&self, req: &ApplyPatchRequest) -> Vec<Self::ApprovalKey> {
        req.file_paths.clone()
    }

    fn start_approval_async<'a>(
        &'a mut self,
        req: &'a ApplyPatchRequest,
        ctx: ApprovalCtx<'a>,
    ) -> BoxFuture<'a, ReviewDecision> {
        let session = ctx.session;
        let turn = ctx.turn;
        let call_id = ctx.call_id.to_owned();
        let retry_reason = ctx.retry_reason.clone();
        let approval_keys = self.approval_keys(req);
        let changes = req.changes.clone();
        Box::pin(async move {
            if let Some(reason) = retry_reason {
                return session
                    .request_patch_approval(
                        turn,
                        call_id,
                        changes,
                        Some(reason),
                        None,
                        ctx.escalation,
                    )
                    .await;
            }

            with_cached_approval(
                &session.services,
                "apply_patch",
                approval_keys,
                || async move {
                    session
                        .request_patch_approval(turn, call_id, changes, None, None, false)
                        .await
                },
            )
            .await
        })
    }

    fn wants_no_sandbox_approval(&self, policy: AskForApproval) -> bool {
        !matches!(policy, AskForApproval::Never)
    }

    // apply_patch approvals are decided upstream by assess_patch_safety.
    //
    // This override ensures the orchestrator runs the patch approval flow when required instead
    // of falling back to the global exec approval policy.
    fn exec_approval_requirement(
        &self,
        req: &ApplyPatchRequest,
    ) -> Option<ExecApprovalRequirement> {
        Some(req.exec_approval_requirement.clone())
    }
}

impl ToolRuntime<ApplyPatchRequest, ExecToolCallOutput> for ApplyPatchRuntime {
    async fn run(
        &mut self,
        req: &ApplyPatchRequest,
        attempt: &SandboxAttempt<'_>,
        ctx: &ToolCtx<'_>,
    ) -> Result<ExecToolCallOutput, ToolError> {
        let spec = Self::build_command_spec(req)?;
        let env = attempt
            .env_for(spec)
            .map_err(|err| ToolError::Savfox(err.into()))?;
        classify_patch_result(execute_env(env, attempt.policy, Self::stdout_stream(ctx)).await)
    }
}

fn classify_patch_result(
    result: crate::error::Result<ExecToolCallOutput>,
) -> Result<ExecToolCallOutput, ToolError> {
    match result {
        // The general shell heuristic recognizes permission errors in stderr.
        // A partially committed patch must never be replayed on escalation.
        // ToolEmitter surfaces the nonzero exit and preserves the path lists.
        Err(SavfoxError::Sandbox(SandboxErr::Denied { output }))
            if output.exit_code == savfox_apply_patch::PARTIAL_APPLICATION_EXIT_CODE =>
        {
            Ok(*output)
        }
        other => other.map_err(ToolError::Savfox),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(exit_code: i32) -> SavfoxError {
        let mut output = ExecToolCallOutput {
            exit_code,
            ..Default::default()
        };
        output.stderr.text = "permission denied. Applied: [a]. Not applied: [b]".into();
        SavfoxError::Sandbox(SandboxErr::Denied {
            output: Box::new(output),
        })
    }

    #[test]
    fn partial_patch_preserves_failure_without_triggering_escalation() {
        let code = savfox_apply_patch::PARTIAL_APPLICATION_EXIT_CODE;
        let Ok(output) = classify_patch_result(Err(denied(code))) else {
            panic!("partial application should pass through as a failed command");
        };
        assert_eq!(output.exit_code, code);
        assert!(
            output
                .stderr
                .text
                .contains("Applied: [a]. Not applied: [b]")
        );
        assert!(matches!(
            classify_patch_result(Err(denied(1))),
            Err(ToolError::Savfox(SavfoxError::Sandbox(
                SandboxErr::Denied { .. }
            )))
        ));
    }
}
