use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use rmcp::model::RequestId;
use savfox_core::SavfoxSession;
use savfox_core::protocol::{FileChange, Op};
use savfox_protocol::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::error;

use crate::outgoing_message::{APPROVAL_TIMEOUT, OutgoingMessageSender};

#[derive(Debug, Deserialize, Serialize)]
pub struct PatchApprovalElicitRequestParams {
    pub message: String,
    #[serde(rename = "requestedSchema")]
    pub requested_schema: Value,
    #[serde(rename = "sessionId")]
    pub session_id: SessionId,
    pub savfox_elicitation: String,
    pub savfox_mcp_tool_call_id: String,
    pub savfox_event_id: String,
    pub savfox_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub savfox_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub savfox_grant_root: Option<PathBuf>,
    pub savfox_changes: HashMap<PathBuf, FileChange>,
}

pub use crate::exec_approval::ExecApprovalResponse as PatchApprovalResponse;

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_patch_approval_request(
    call_id: String,
    reason: Option<String>,
    grant_root: Option<PathBuf>,
    changes: HashMap<PathBuf, FileChange>,
    outgoing: Arc<OutgoingMessageSender>,
    savfox: Arc<SavfoxSession>,
    request_id: RequestId,
    tool_call_id: String,
    event_id: String,
    session_id: SessionId,
) {
    let mut message_lines = Vec::new();
    if let Some(r) = &reason {
        message_lines.push(r.clone());
    }
    message_lines.push("Allow Savfox to apply proposed code changes?".to_owned());

    let params = PatchApprovalElicitRequestParams {
        message: message_lines.join("\n"),
        requested_schema: json!({"type":"object","properties":{}}),
        session_id,
        savfox_elicitation: "patch-approval".to_owned(),
        savfox_mcp_tool_call_id: tool_call_id.clone(),
        savfox_event_id: event_id.clone(),
        savfox_call_id: call_id,
        savfox_reason: reason,
        savfox_grant_root: grant_root,
        savfox_changes: changes,
    };
    let approval = outgoing.request_approval(request_id, serde_json::to_value(&params));
    tokio::spawn(async move {
        let decision = approval.wait(APPROVAL_TIMEOUT).await;
        if let Err(err) = savfox
            .submit(Op::PatchApproval {
                id: event_id,
                decision,
            })
            .await
        {
            error!("failed to submit PatchApproval: {err}");
        }
    });
}
