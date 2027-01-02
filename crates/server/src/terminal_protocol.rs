//! Shared controls for one authenticated terminal protocol turn.
use std::path::Path;
use std::time::Duration;

use savfox_protocol::protocol::TokenUsage;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::agent_terminal_delegate::TerminalEventSink;
use crate::claude_code::{Execution, Runtime};
use crate::terminal_agent::TerminalAgentEvent;

#[derive(Clone)]
pub(crate) struct TurnControl {
    pub(crate) runtime: Runtime,
    pub(crate) execution: Execution,
    pub(crate) run_id: String,
    pub(crate) cancel: watch::Receiver<bool>,
    pub(crate) bridge: bool,
}

pub(crate) async fn cancelled(control: Option<&TurnControl>) {
    if let Some(control) = control {
        let mut rx = control.cancel.clone();
        let _ = rx.wait_for(|cancel| *cancel).await;
    } else {
        std::future::pending::<()>().await;
    }
}

impl TurnControl {
    pub(crate) async fn decision(
        &self,
        id: &Value,
        method: &str,
        params: &Value,
        cwd: &Path,
    ) -> &'static str {
        if !self.bridge || *self.cancel.borrow() {
            return "decline";
        }
        let (tool, input) = match method {
            "item/commandExecution/requestApproval" => {
                let Some(command) = params["command"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 1400)
                else {
                    return "decline";
                };
                (
                    "commandExecution",
                    json!({"command":command,"cwd":params.get("cwd")}),
                )
            }
            "item/fileChange/requestApproval" => (
                "fileChange",
                json!({"reason":params.get("reason"),"grantRoot":params.get("grantRoot"),"itemId":params.get("itemId")}),
            ),
            _ => return "decline",
        };
        let ttl = Duration::from_secs(60);
        let Ok((request, mut answer)) = self
            .runtime
            .approval(
                &self.execution,
                &self.run_id,
                &id.to_string(),
                tool,
                &input,
                cwd,
                ttl,
                "codex",
            )
            .await
        else {
            return "decline";
        };
        let deadline = tokio::time::sleep(ttl);
        tokio::pin!(deadline);
        let decision = loop {
            tokio::select! {
                biased;
                _ = cancelled(Some(self))=>break "decline",
                _ = &mut deadline=>break "decline",
                result=&mut answer=>{
                    if *self.cancel.borrow() || !self.runtime.can_approve(&self.execution).await {break "decline";}
                    break match result.ok().as_ref().and_then(|v|v["decision"].as_str()) {
                        Some("approve-once")=>"accept",
                        Some("abort")=>"cancel",
                        _=>"decline",
                    };
                }
                _ = tokio::time::sleep(Duration::from_millis(500))=> {
                    if !self.runtime.can_approve(&self.execution).await {break "decline";}
                }
            }
        };
        self.runtime
            .remove_approval(&request, "Codex approval expired or disconnected")
            .await;
        decision
    }
}

#[derive(Default)]
pub(crate) struct Telemetry {
    pub(crate) events: Vec<TerminalAgentEvent>,
    pub(crate) usage: Option<TokenUsage>,
}

impl Telemetry {
    pub(crate) fn status(&mut self, status: String, sink: Option<&TerminalEventSink>) {
        if self.events.len() >= 128 {
            return;
        }
        let event = TerminalAgentEvent::Status { status };
        if let Some(sink) = sink {
            sink(event.clone());
        }
        self.events.push(event);
    }

    pub(crate) fn codex_item(
        &mut self,
        item: &Value,
        done: bool,
        sink: Option<&TerminalEventSink>,
    ) {
        let label = match item["type"].as_str() {
            Some("commandExecution") => "Command".to_owned(),
            Some("fileChange") => format!(
                "File changes ({})",
                item["changes"].as_array().map_or(0, Vec::len)
            ),
            Some("mcpToolCall") => "MCP tool".to_owned(),
            Some("webSearch") => "Web search".to_owned(),
            _ => return,
        };
        let state = match item["status"].as_str() {
            Some("failed") => "failed",
            Some("declined") => "declined",
            _ if done => "finished",
            _ => "started",
        };
        self.status(format!("{label} · {state}"), sink);
    }

    pub(crate) fn set_usage(&mut self, value: &Value, codex: bool) {
        let keys = if codex {
            [
                "inputTokens",
                "outputTokens",
                "cachedInputTokens",
                "reasoningOutputTokens",
                "totalTokens",
            ]
        } else {
            [
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
                "thinking_tokens",
                "total_tokens",
            ]
        };
        let [input, output, cached, reasoning, total] =
            keys.map(|key| value[key].as_i64().filter(|n| *n >= 0));
        if let (Some(input_tokens), Some(output_tokens), Some(total_tokens)) =
            (input, output, total)
        {
            // Replace snapshots, never sum repeated notifications or step-level usage.
            self.usage = Some(TokenUsage {
                input_tokens,
                output_tokens,
                cached_input_tokens: cached.unwrap_or_default(),
                reasoning_output_tokens: reasoning.unwrap_or_default(),
                total_tokens,
            });
        }
    }
    pub(crate) fn summary(&self) -> Value {
        json!({"usage":self.usage,"events":self.events})
    }
}

#[cfg(test)]
mod tests {
    use savfox_protocol::SessionId;
    use tokio::sync::mpsc;

    use super::*;
    use crate::auth::{TokenInfo, TokenScope};
    use crate::session::{ClientSession, GatewaySessionManager};

    #[tokio::test]
    async fn codex_approval_is_bound_to_owner_nonce_and_active_run() {
        let root = tempfile::tempdir().unwrap();
        let sessions = GatewaySessionManager::new();
        let (sender, mut events) = mpsc::channel(8);
        let mut client = ClientSession::new(
            SessionId::new(),
            TokenInfo {
                label: "test".into(),
                scopes: vec![TokenScope::Operator],
            },
            sender,
        );
        client.principal = "owner".into();
        sessions.add_session(client).await;
        let runtime = Runtime::new(root.path().to_owned(), sessions);
        let execution = Execution {
            owner: "owner".into(),
            request_id: "test".into(),
            session_id: SessionId::new().to_string(),
            agent_id: "codex".into(),
            approval_client: true,
            trusted_context: None,
        };
        let (run_id, cancel, _) = runtime
            .begin(execution.clone(), "input".into())
            .await
            .unwrap();
        let control = TurnControl {
            runtime: runtime.clone(),
            execution,
            run_id,
            cancel,
            bridge: true,
        };
        let command = json!({"command":"echo example"});
        let id = json!(7);
        let decision = control.decision(
            &id,
            "item/commandExecution/requestApproval",
            &command,
            root.path(),
        );
        let respond = async {
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            let snapshot = runtime.query("owner", "test").await.unwrap();
            let mut request = snapshot["pending_approvals"][0].clone();
            request["decision"] = json!("approve-once");
            let mut invalid = request.clone();
            invalid["nonce"] = json!("invalid");
            assert!(runtime.resolve("other", &request).await.is_err());
            assert!(runtime.resolve("owner", &invalid).await.is_err());
            assert!(runtime.resolve("owner", &request).await.unwrap().is_some());
            assert!(runtime.resolve("owner", &request).await.unwrap().is_none());
        };
        let (answer, ()) = tokio::join!(decision, respond);
        assert_eq!(answer, "accept");
        assert!(!runtime.cancel("other", "test").await);
        assert!(runtime.cancel("owner", "test").await);
        assert_eq!(
            control
                .decision(
                    &id,
                    "item/fileChange/requestApproval",
                    &json!({}),
                    root.path()
                )
                .await,
            "decline"
        );
    }

    #[test]
    fn telemetry_drops_arguments_and_uses_last_snapshot_once() {
        let mut telemetry = Telemetry::default();
        for _ in 0..2 {
            telemetry.set_usage(
                &json!({"inputTokens":7,"outputTokens":2,"totalTokens":9,"secret":"private"}),
                true,
            );
        }
        telemetry.codex_item(
            &json!({"type":"fileChange","changes":[{"path":"private","diff":"private"}]}),
            true,
            None,
        );
        assert_eq!(telemetry.usage.as_ref().unwrap().total_tokens, 9);
        assert!(!telemetry.summary().to_string().contains("private"));
        telemetry.set_usage(&json!({"input_tokens":10,"output_tokens":3,"total_tokens":13,"thinking_tokens":2,"cache_read_tokens":1}),false);
        assert_eq!(telemetry.usage.as_ref().unwrap().cached_input_tokens, 1);
        assert_eq!(telemetry.usage.as_ref().unwrap().total_tokens, 13);
    }
}
