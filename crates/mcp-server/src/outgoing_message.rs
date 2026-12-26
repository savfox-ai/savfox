use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use rmcp::model::{
    CustomNotification, CustomRequest, ErrorData, JsonRpcError, JsonRpcMessage,
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, JsonRpcVersion2_0, RequestId,
};
use savfox_core::protocol::{Event, ReviewDecision};
use savfox_protocol::SessionId;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

pub(crate) type OutgoingJsonRpcMessage = JsonRpcMessage<CustomRequest, Value, CustomNotification>;

pub(crate) const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

type Reply = Result<Value, ErrorData>;
struct Callback {
    parent: RequestId,
    sender: oneshot::Sender<Reply>,
}
type Callbacks = HashMap<RequestId, Callback>;

/// The registration lives exactly as long as its waiter, including task aborts.
pub(crate) struct Approval {
    outgoing: Arc<OutgoingMessageSender>,
    id: RequestId,
    receiver: oneshot::Receiver<Reply>,
}

impl Drop for Approval {
    fn drop(&mut self) {
        if let Some(callbacks) = self.outgoing.callbacks().as_mut() {
            callbacks.remove(&self.id);
        }
    }
}

impl Approval {
    pub(crate) async fn wait(mut self, timeout: Duration) -> ReviewDecision {
        tokio::select! {
            reply = &mut self.receiver => {
                if let Ok(Ok(value)) = reply
                    && let Ok(response) = serde_json::from_value::<crate::ExecApprovalResponse>(value) {
                    return response.decision;
                }
            }
            _ = self.outgoing.sender.closed() => {}
            _ = tokio::time::sleep(timeout) => {}
        }
        warn!(id = ?self.id, "approval failed, cancelled or expired; denying");
        ReviewDecision::Denied
    }
}

/// Sends messages to the client and manages request callbacks.
pub(crate) struct OutgoingMessageSender {
    next_request_id: AtomicI64,
    sender: mpsc::Sender<OutgoingMessage>,
    // None permanently closes registration when the input stream ends.
    callbacks: Mutex<Option<Callbacks>>,
}

impl OutgoingMessageSender {
    pub(crate) fn new(sender: mpsc::Sender<OutgoingMessage>) -> Self {
        Self {
            next_request_id: AtomicI64::new(0),
            sender,
            callbacks: Mutex::new(Some(HashMap::new())),
        }
    }

    fn callbacks(&self) -> MutexGuard<'_, Option<Callbacks>> {
        self.callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn request_approval(
        self: &Arc<Self>,
        parent: RequestId,
        params: serde_json::Result<Value>,
    ) -> Approval {
        let id = RequestId::Number(self.next_request_id.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = oneshot::channel();
        let approval = Approval {
            outgoing: self.clone(),
            id: id.clone(),
            receiver,
        };
        // Every early return drops the sender, so even serialization or queue
        // failure completes the same fail-closed decision path.
        let Ok(params) = params else { return approval };
        let mut guard = self.callbacks();
        let Some(callbacks) = guard.as_mut() else {
            return approval;
        };
        let request = OutgoingRequest {
            id: id.clone(),
            method: "elicitation/create".to_owned(),
            params: Some(params),
        };
        // Never block callback resolution behind a stalled writer. A full
        // queue denies the approval immediately without registering it.
        if self
            .sender
            .try_send(OutgoingMessage::Request(request))
            .is_ok()
        {
            callbacks.insert(id, Callback { parent, sender });
        }
        approval
    }

    pub(crate) fn resolve_error(&self, err: JsonRpcError) {
        if let Some(id) = err.id {
            self.resolve(id, Err(err.error));
        } else {
            warn!("client returned an uncorrelated JSON-RPC error");
        }
    }

    pub(crate) fn resolve(&self, id: RequestId, result: Reply) {
        let entry = self.callbacks().as_mut().and_then(|map| map.remove(&id));
        if let Some(callback) = entry {
            let _ = callback.sender.send(result);
        }
    }

    pub(crate) fn cancel_approvals(&self, parent: &RequestId) {
        if let Some(callbacks) = self.callbacks().as_mut() {
            callbacks.retain(|_, callback| &callback.parent != parent);
        }
    }

    pub(crate) fn close_approvals(&self) {
        *self.callbacks() = None;
    }

    pub(crate) async fn send_response<T: Serialize>(&self, id: RequestId, response: T) {
        let mut result = match serde_json::to_value(response) {
            Ok(result) => result,
            Err(err) => {
                self.send_error(
                    id,
                    ErrorData::internal_error(format!("failed to serialize response: {err}"), None),
                )
                .await;
                return;
            }
        };

        // This server implements the initialize lifecycle. New SDK result
        // constructors add a discriminator reserved for the 2026 lifecycle;
        // keep replies compatible with the negotiated legacy protocol.
        if let Value::Object(result) = &mut result {
            result.remove("resultType");
        }

        let outgoing_message = OutgoingMessage::Response(OutgoingResponse { id, result });
        let _ = self.sender.send(outgoing_message).await;
    }

    /// This is used with the MCP server, but not the more general JSON-RPC app
    /// server. Prefer [`OutgoingMessageSender::send_server_notification`] where
    /// possible.
    pub(crate) async fn send_event_as_notification(
        &self,
        event: &Event,
        meta: Option<OutgoingNotificationMeta>,
    ) {
        #[expect(clippy::expect_used)]
        let event_json = serde_json::to_value(event).expect("Event must serialize");

        let params = if let Ok(params) = serde_json::to_value(OutgoingNotificationParams {
            meta,
            event: event_json.clone(),
        }) {
            params
        } else {
            warn!("Failed to serialize event as OutgoingNotificationParams");
            event_json
        };

        self.send_notification(OutgoingNotification {
            method: "savfox/event".to_owned(),
            params: Some(params),
        })
        .await;
    }

    pub(crate) async fn send_notification(&self, notification: OutgoingNotification) {
        let outgoing_message = OutgoingMessage::Notification(notification);
        let _ = self.sender.send(outgoing_message).await;
    }

    pub(crate) async fn send_error(&self, id: RequestId, error: ErrorData) {
        let outgoing_message = OutgoingMessage::Error(OutgoingError { id, error });
        let _ = self.sender.send(outgoing_message).await;
    }
}

/// Outgoing message from the server to the client.
pub(crate) enum OutgoingMessage {
    Request(OutgoingRequest),
    Notification(OutgoingNotification),
    Response(OutgoingResponse),
    Error(OutgoingError),
}

impl OutgoingMessage {
    /// An approval can expire while earlier messages block on stdout.
    /// Responses and notifications must still drain after input EOF.
    pub(crate) fn is_live(&self, pending: &Weak<OutgoingMessageSender>) -> bool {
        let Self::Request(request) = self else {
            return true;
        };
        pending.upgrade().is_some_and(|outgoing| {
            outgoing
                .callbacks()
                .as_ref()
                .is_some_and(|callbacks| callbacks.contains_key(&request.id))
        })
    }
}

impl From<OutgoingMessage> for OutgoingJsonRpcMessage {
    fn from(val: OutgoingMessage) -> Self {
        use OutgoingMessage::{Error, Notification, Request, Response};
        match val {
            Request(OutgoingRequest { id, method, params }) => Self::Request(JsonRpcRequest {
                jsonrpc: JsonRpcVersion2_0,
                id,
                request: CustomRequest::new(method, params),
            }),
            Notification(OutgoingNotification { method, params }) => {
                Self::Notification(JsonRpcNotification {
                    jsonrpc: JsonRpcVersion2_0,
                    notification: CustomNotification::new(method, params),
                })
            }
            Response(OutgoingResponse { id, result }) => Self::Response(JsonRpcResponse {
                jsonrpc: JsonRpcVersion2_0,
                id,
                result,
            }),
            Error(OutgoingError { id, error }) => Self::Error(JsonRpcError {
                jsonrpc: JsonRpcVersion2_0,
                id: Some(id),
                error,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingRequest {
    pub id: RequestId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingNotification {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingNotificationParams {
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<OutgoingNotificationMeta>,

    #[serde(flatten)]
    pub event: serde_json::Value,
}

// Additional mcp-specific data to be added to a [`savfox_core::protocol::Event`] as
// notification.params._meta MCP Spec: https://modelcontextprotocol.io/specification/2025-06-18/basic#meta
// Typescript Schema: https://github.com/modelcontextprotocol/modelcontextprotocol/blob/0695a497eb50a804fc0e88c18a93a21a675d6b3e/schema/2025-06-18/schema.ts
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutgoingNotificationMeta {
    pub request_id: Option<RequestId>,

    /// Because multiple sessions may be multiplexed over a single MCP connection,
    /// include the `sessionId` in the notification meta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingResponse {
    pub id: RequestId,
    pub result: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingError {
    pub error: ErrorData,
    pub id: RequestId,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use anyhow::Result;
    use pretty_assertions::assert_eq;
    use savfox_core::protocol::{AskForApproval, EventMsg, SandboxPolicy, SessionConfiguredEvent};
    use savfox_protocol::SessionId;
    use savfox_protocol::openai_models::ReasoningEffort;
    use serde_json::json;
    use tempfile::NamedTempFile;

    use super::*;

    fn approval_fixture() -> (Arc<OutgoingMessageSender>, mpsc::Receiver<OutgoingMessage>) {
        let (sender, receiver) = mpsc::channel(8);
        (Arc::new(OutgoingMessageSender::new(sender)), receiver)
    }

    #[tokio::test]
    async fn client_error_completes_only_its_approval_once() {
        let (outgoing, mut rx) = approval_fixture();
        let first = outgoing.request_approval(RequestId::Number(4), Ok(json!({})));
        let second = outgoing.request_approval(RequestId::Number(5), Ok(json!({})));
        let Some(OutgoingMessage::Request(a)) = rx.recv().await else {
            panic!("first request")
        };
        let Some(OutgoingMessage::Request(b)) = rx.recv().await else {
            panic!("second request")
        };
        outgoing.resolve_error(
            serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": a.id, "error": {"code": -32601, "message": "unavailable"}
            }))
            .unwrap(),
        );
        assert_eq!(outgoing.callbacks().as_ref().unwrap().len(), 1);
        outgoing.resolve(a.id, Ok(json!({"decision":"approved"})));
        assert_eq!(
            first.wait(Duration::from_secs(1)).await,
            ReviewDecision::Denied
        );
        assert_eq!(outgoing.callbacks().as_ref().unwrap().len(), 1);
        outgoing.resolve(b.id, Ok(json!({"decision": ReviewDecision::Approved})));
        assert_eq!(
            second.wait(Duration::from_secs(1)).await,
            ReviewDecision::Approved
        );
        assert!(outgoing.callbacks().as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn malformed_approval_is_denied_without_waiting_for_eof() {
        let (outgoing, mut rx) = approval_fixture();
        let approval = outgoing.request_approval(RequestId::Number(9), Ok(json!({})));
        let Some(OutgoingMessage::Request(request)) = rx.recv().await else {
            panic!("missing elicitation");
        };
        outgoing.resolve(request.id, Ok(json!({"decision": "invalid"})));
        let decision =
            tokio::time::timeout(Duration::from_secs(2), approval.wait(APPROVAL_TIMEOUT))
                .await
                .unwrap();
        assert_eq!(decision, ReviewDecision::Denied);
        assert!(outgoing.callbacks().as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn approval_waiters_are_reclaimed_on_timeout_drop_and_cancellation() {
        let (outgoing, _rx) = approval_fixture();
        let request = || outgoing.request_approval(RequestId::Number(7), Ok(json!({})));
        assert_eq!(request().wait(Duration::ZERO).await, ReviewDecision::Denied);
        drop(request());
        assert!(outgoing.callbacks().as_ref().unwrap().is_empty());
        let pending = request();
        outgoing.cancel_approvals(&RequestId::Number(7));
        assert!(outgoing.callbacks().as_ref().unwrap().is_empty());
        assert_eq!(
            pending.wait(Duration::from_secs(1)).await,
            ReviewDecision::Denied
        );
    }

    #[tokio::test]
    async fn approval_fails_closed_on_input_eof_or_output_failure() {
        let (outgoing, _rx) = approval_fixture();
        let pending = outgoing.request_approval(RequestId::Number(1), Ok(json!({})));
        outgoing.close_approvals();
        assert_eq!(
            pending.wait(Duration::from_secs(1)).await,
            ReviewDecision::Denied
        );
        assert!(outgoing.callbacks().is_none());
        let (outgoing, rx) = approval_fixture();
        let request = || outgoing.request_approval(RequestId::Number(2), Ok(json!({})));
        let pending = request();
        drop(rx);
        assert_eq!(
            pending.wait(Duration::from_secs(1)).await,
            ReviewDecision::Denied
        );
        assert_eq!(
            request().wait(Duration::from_secs(1)).await,
            ReviewDecision::Denied
        );
        assert!(outgoing.callbacks().as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn legacy_response_omits_new_sdk_result_discriminator() {
        let (sender, mut receiver) = mpsc::channel(8);
        let outgoing = OutgoingMessageSender::new(sender);
        let response = rmcp::model::CallToolResult::structured(json!({"answer":42}));
        assert!(
            serde_json::to_value(&response)
                .unwrap()
                .get("resultType")
                .is_some()
        );
        outgoing.send_response(RequestId::Number(1), response).await;
        let OutgoingMessage::Response(response) = receiver.recv().await.unwrap() else {
            panic!("expected response");
        };
        assert!(response.result.get("resultType").is_none());
        assert_eq!(response.result["structuredContent"], json!({"answer":42}));
    }

    #[test]
    fn outgoing_request_serializes_as_jsonrpc_request() {
        let msg: OutgoingJsonRpcMessage = OutgoingMessage::Request(OutgoingRequest {
            id: RequestId::Number(1),
            method: "elicitation/create".to_owned(),
            params: Some(json!({ "k": "v" })),
        })
        .into();

        let value = serde_json::to_value(msg).expect("message should serialize");
        let obj = value.as_object().expect("json object");

        assert_eq!(obj.get("jsonrpc"), Some(&json!("2.0")));
        assert_eq!(obj.get("id"), Some(&json!(1)));
        assert_eq!(obj.get("method"), Some(&json!("elicitation/create")));
        assert_eq!(obj.get("params"), Some(&json!({ "k": "v" })));
        assert!(
            obj.get("request").is_none(),
            "rmcp request must flatten to JSON-RPC method/params"
        );
    }

    #[test]
    fn outgoing_notification_serializes_as_jsonrpc_notification() {
        for params in [
            None,
            Some(json!(null)),
            Some(json!({})),
            Some(json!({"progress": 2})),
        ] {
            let msg: OutgoingJsonRpcMessage = OutgoingMessage::Notification(OutgoingNotification {
                method: "notifications/initialized".to_owned(),
                params: params.clone(),
            })
            .into();
            let value = serde_json::to_value(msg).expect("message should serialize");
            let obj = value.as_object().expect("json object");
            assert_eq!(obj.get("jsonrpc"), Some(&json!("2.0")));
            assert_eq!(obj.get("method"), Some(&json!("notifications/initialized")));
            // rmcp normalizes both None and explicit JSON null to an
            // absent params member. Object payloads must remain intact.
            assert_eq!(
                obj.get("params"),
                params.as_ref().filter(|value| !value.is_null())
            );
            assert!(obj.get("notification").is_none());
        }
    }

    #[tokio::test]
    async fn stalled_writer_skips_expired_and_cancelled_approvals_only() {
        let (outgoing, mut rx) = approval_fixture();
        let pending = Arc::downgrade(&outgoing);
        let expired = outgoing.request_approval(RequestId::Number(1), Ok(json!({})));
        let cancelled = outgoing.request_approval(RequestId::Number(2), Ok(json!({})));
        let active = outgoing.request_approval(RequestId::Number(3), Ok(json!({})));
        outgoing.send_response(RequestId::Number(4), ()).await;
        assert_eq!(expired.wait(Duration::ZERO).await, ReviewDecision::Denied);
        outgoing.cancel_approvals(&RequestId::Number(2));
        assert!(!rx.recv().await.unwrap().is_live(&pending));
        assert!(!rx.recv().await.unwrap().is_live(&pending));
        let request = rx.recv().await.unwrap();
        assert!(request.is_live(&pending));
        outgoing.close_approvals();
        assert!(!request.is_live(&pending));
        drop((active, cancelled, outgoing));
        assert!(rx.recv().await.unwrap().is_live(&pending));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn slow_writer_bounds_output_preserves_order_and_denies_unsent_approvals() {
        let (tx, mut rx) = mpsc::channel(1);
        let outgoing = Arc::new(OutgoingMessageSender::new(tx));
        let notification = || OutgoingNotification {
            method: "savfox/event".to_owned(),
            params: None,
        };
        outgoing.send_notification(notification()).await;
        let approval = outgoing.request_approval(RequestId::Number(9), Ok(json!({})));
        assert!(outgoing.callbacks().as_ref().unwrap().is_empty());
        assert_eq!(
            approval.wait(Duration::from_secs(1)).await,
            ReviewDecision::Denied
        );

        let response = outgoing.send_response(RequestId::Number(9), ());
        tokio::pin!(response);
        tokio::select! {
            biased;
            () = &mut response => panic!("full queue accepted response"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(matches!(
            rx.recv().await,
            Some(OutgoingMessage::Notification(_))
        ));
        response.await;
        assert!(matches!(
            rx.recv().await,
            Some(OutgoingMessage::Response(_))
        ));
        outgoing.send_notification(notification()).await;
        let blocked = outgoing.send_notification(notification());
        tokio::pin!(blocked);
        tokio::select! {
            biased;
            () = &mut blocked => panic!("full queue accepted notification"),
            _ = tokio::task::yield_now() => {}
        }
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), blocked)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_send_event_as_notification() -> Result<()> {
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<OutgoingMessage>(8);
        let outgoing_message_sender = OutgoingMessageSender::new(outgoing_tx);

        let session_id = SessionId::new();
        let rollout_file = NamedTempFile::new()?;
        let event = Event {
            id: "1".to_owned(),
            msg: EventMsg::SessionConfigured(SessionConfiguredEvent {
                session_id,
                forked_from_id: None,
                session_name: None,
                model: "gpt-4o".to_owned(),
                model_provider_id: "test-provider".to_owned(),
                approval_policy: AskForApproval::Never,
                sandbox_policy: SandboxPolicy::ReadOnly,
                cwd: PathBuf::from("/home/user/project"),
                reasoning_effort: Some(ReasoningEffort::default()),
                history_log_id: 1,
                history_entry_count: 1000,
                initial_messages: None,
                rollout_path: Some(rollout_file.path().to_path_buf()),
            }),
        };

        outgoing_message_sender
            .send_event_as_notification(&event, None)
            .await;

        let result = outgoing_rx.recv().await.unwrap();
        let OutgoingMessage::Notification(OutgoingNotification { method, params }) = result else {
            panic!("expected Notification for first message");
        };
        assert_eq!(method, "savfox/event");

        let Ok(expected_params) = serde_json::to_value(&event) else {
            panic!("Event must serialize");
        };
        assert_eq!(params, Some(expected_params));
        Ok(())
    }

    #[tokio::test]
    async fn test_send_event_as_notification_with_meta() -> Result<()> {
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<OutgoingMessage>(8);
        let outgoing_message_sender = OutgoingMessageSender::new(outgoing_tx);

        let conversation_id = SessionId::new();
        let rollout_file = NamedTempFile::new()?;
        let session_configured_event = SessionConfiguredEvent {
            session_id: conversation_id,
            forked_from_id: None,
            session_name: None,
            model: "gpt-4o".to_owned(),
            model_provider_id: "test-provider".to_owned(),
            approval_policy: AskForApproval::Never,
            sandbox_policy: SandboxPolicy::ReadOnly,
            cwd: PathBuf::from("/home/user/project"),
            reasoning_effort: Some(ReasoningEffort::default()),
            history_log_id: 1,
            history_entry_count: 1000,
            initial_messages: None,
            rollout_path: Some(rollout_file.path().to_path_buf()),
        };
        let event = Event {
            id: "1".to_owned(),
            msg: EventMsg::SessionConfigured(session_configured_event.clone()),
        };
        let meta = OutgoingNotificationMeta {
            request_id: Some(RequestId::String("123".into())),
            session_id: None,
        };

        outgoing_message_sender
            .send_event_as_notification(&event, Some(meta))
            .await;

        let result = outgoing_rx.recv().await.unwrap();
        let OutgoingMessage::Notification(OutgoingNotification { method, params }) = result else {
            panic!("expected Notification for first message");
        };
        assert_eq!(method, "savfox/event");
        let expected_params = json!({
            "_meta": {
                "requestId": "123",
            },
            "id": "1",
            "msg": {
                "type": "session_configured",
                "session_id": session_configured_event.session_id,
                "model": "gpt-4o",
                "model_provider_id": "test-provider",
                "approval_policy": "never",
                "sandbox_policy": {
                    "type": "read-only"
                },
                "cwd": "/home/user/project",
                "reasoning_effort": session_configured_event.reasoning_effort,
                "history_log_id": session_configured_event.history_log_id,
                "history_entry_count": session_configured_event.history_entry_count,
                "rollout_path": rollout_file.path().to_path_buf(),
            }
        });
        assert_eq!(params.unwrap(), expected_params);
        Ok(())
    }

    #[tokio::test]
    async fn test_send_event_as_notification_with_meta_and_session_id() -> Result<()> {
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<OutgoingMessage>(8);
        let outgoing_message_sender = OutgoingMessageSender::new(outgoing_tx);

        let session_id = SessionId::new();
        let rollout_file = NamedTempFile::new()?;
        let session_configured_event = SessionConfiguredEvent {
            session_id,
            forked_from_id: None,
            session_name: None,
            model: "gpt-4o".to_owned(),
            model_provider_id: "test-provider".to_owned(),
            approval_policy: AskForApproval::Never,
            sandbox_policy: SandboxPolicy::ReadOnly,
            cwd: PathBuf::from("/home/user/project"),
            reasoning_effort: Some(ReasoningEffort::default()),
            history_log_id: 1,
            history_entry_count: 1000,
            initial_messages: None,
            rollout_path: Some(rollout_file.path().to_path_buf()),
        };
        let event = Event {
            id: "1".to_owned(),
            msg: EventMsg::SessionConfigured(session_configured_event.clone()),
        };
        let meta = OutgoingNotificationMeta {
            request_id: Some(RequestId::String("123".into())),
            session_id: Some(session_id),
        };

        outgoing_message_sender
            .send_event_as_notification(&event, Some(meta))
            .await;

        let result = outgoing_rx.recv().await.unwrap();
        let OutgoingMessage::Notification(OutgoingNotification { method, params }) = result else {
            panic!("expected Notification for first message");
        };
        assert_eq!(method, "savfox/event");
        let expected_params = json!({
            "_meta": {
                "requestId": "123",
                "sessionId": session_id.to_string(),
            },
            "id": "1",
            "msg": {
                "type": "session_configured",
                "session_id": session_configured_event.session_id,
                "model": "gpt-4o",
                "model_provider_id": "test-provider",
                "approval_policy": "never",
                "sandbox_policy": {
                    "type": "read-only"
                },
                "cwd": "/home/user/project",
                "reasoning_effort": session_configured_event.reasoning_effort,
                "history_log_id": session_configured_event.history_log_id,
                "history_entry_count": session_configured_event.history_entry_count,
                "rollout_path": rollout_file.path().to_path_buf(),
            }
        });
        assert_eq!(params.unwrap(), expected_params);
        Ok(())
    }
}
