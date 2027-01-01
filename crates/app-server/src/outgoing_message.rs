use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use savfox_app_server_protocol::{
    JSONRPCErrorError, RequestId, Result, ServerNotification, ServerRequest, ServerRequestPayload,
};
#[cfg(test)]
use savfox_protocol::account::PlanType;
use serde::Serialize;
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::warn;

use crate::error_code::INTERNAL_ERROR_CODE;

/// Sends messages to the client and manages request callbacks.
pub(crate) struct OutgoingMessageSender {
    next_request_id: AtomicI64,
    closed: AtomicBool,
    tasks: Mutex<tokio::task::JoinSet<()>>,
    commands: Mutex<tokio::task::JoinSet<()>>,
    cancellation: tokio_util::sync::CancellationToken,
    sender: mpsc::Sender<OutgoingMessage>,
    request_id_to_callback: Mutex<HashMap<RequestId, oneshot::Sender<Result>>>,
}

impl OutgoingMessageSender {
    pub(crate) fn new(sender: mpsc::Sender<OutgoingMessage>) -> Self {
        Self {
            next_request_id: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(tokio::task::JoinSet::new()),
            commands: Mutex::new(tokio::task::JoinSet::new()),
            cancellation: tokio_util::sync::CancellationToken::new(),
            sender,
            request_id_to_callback: Mutex::new(HashMap::new()),
        }
    }

    /// Connection-owned tasks must not outlive the transport or retain callbacks.
    pub(crate) async fn spawn_task(&self, future: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        if !self.closed.load(Ordering::Acquire) {
            tasks.spawn(future);
        }
    }

    pub(crate) fn cancellation_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancellation.clone()
    }

    /// Commands need cooperative process cleanup rather than immediate future abort.
    pub(crate) async fn spawn_command(&self, future: impl Future<Output = ()> + Send + 'static) {
        let mut commands = self.commands.lock().await;
        while commands.try_join_next().is_some() {}
        if !self.closed.load(Ordering::Acquire) {
            commands.spawn(future);
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        self.cancellation.cancel();
        self.request_id_to_callback.lock().await.clear();
        let mut tasks = std::mem::take(&mut *self.tasks.lock().await);
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        // Execution futures receive cancellation and are awaited through tree kill,
        // child reaping, and pipe draining. Do not abort them during process cleanup.
        let mut commands = std::mem::take(&mut *self.commands.lock().await);
        while commands.join_next().await.is_some() {}
    }

    pub(crate) async fn send_request(
        &self,
        request: ServerRequestPayload,
    ) -> oneshot::Receiver<Result> {
        let (_id, rx) = self.send_request_with_id(request).await;
        rx
    }

    pub(crate) async fn send_request_with_id(
        &self,
        request: ServerRequestPayload,
    ) -> (RequestId, oneshot::Receiver<Result>) {
        let id = RequestId::Integer(self.next_request_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        // Cancellation while waiting for capacity must not leave a callback
        // for a request that the client never receives.
        let permit = tokio::select! {
            _ = self.cancellation.cancelled() => return (id, rx),
            result = self.sender.reserve() => match result {
                Ok(permit) => permit,
                Err(_) => return (id, rx),
            }
        };
        let mut callbacks = self.request_id_to_callback.lock().await;
        if !self.closed.load(Ordering::Acquire) && !self.sender.is_closed() {
            callbacks.insert(id.clone(), tx);
            permit.send(OutgoingMessage::Request(
                request.request_with_id(id.clone()),
            ));
        }
        (id, rx)
    }

    pub(crate) async fn notify_client_response(&self, id: RequestId, result: Result) {
        let entry = {
            let mut request_id_to_callback = self.request_id_to_callback.lock().await;
            request_id_to_callback.remove_entry(&id)
        };

        match entry {
            Some((id, sender)) => {
                if let Err(err) = sender.send(result) {
                    warn!("could not notify callback for {id:?} due to: {err:?}");
                }
            }
            None => {
                warn!("could not find callback for {id:?}");
            }
        }
    }

    pub(crate) async fn notify_client_error(&self, id: RequestId, error: JSONRPCErrorError) {
        let entry = {
            let mut request_id_to_callback = self.request_id_to_callback.lock().await;
            request_id_to_callback.remove_entry(&id)
        };

        match entry {
            Some((id, _sender)) => {
                warn!("client responded with error for {id:?}: {error:?}");
            }
            None => {
                warn!("could not find callback for {id:?}");
            }
        }
    }

    pub(crate) async fn cancel_request(&self, id: &RequestId) -> bool {
        let entry = {
            let mut request_id_to_callback = self.request_id_to_callback.lock().await;
            request_id_to_callback.remove_entry(id)
        };
        entry.is_some()
    }

    pub(crate) async fn send_response<T: Serialize>(&self, id: RequestId, response: T) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        match serde_json::to_value(response) {
            Ok(result) => {
                let outgoing_message = OutgoingMessage::Response(OutgoingResponse { id, result });
                if let Err(err) = self.sender.send(outgoing_message).await {
                    warn!("failed to send response to client: {err:?}");
                }
            }
            Err(err) => {
                self.send_error(
                    id,
                    JSONRPCErrorError {
                        code: INTERNAL_ERROR_CODE,
                        message: format!("failed to serialize response: {err}"),
                        data: None,
                    },
                )
                .await;
            }
        }
    }

    pub(crate) async fn send_server_notification(&self, notification: ServerNotification) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if let Err(err) = self
            .sender
            .send(OutgoingMessage::AppServerNotification(notification))
            .await
        {
            warn!("failed to send server notification to client: {err:?}");
        }
    }

    /// All notifications should be migrated to [`ServerNotification`] and
    /// [`OutgoingMessage::Notification`] should be removed.
    pub(crate) async fn send_notification(&self, notification: OutgoingNotification) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let outgoing_message = OutgoingMessage::Notification(notification);
        if let Err(err) = self.sender.send(outgoing_message).await {
            warn!("failed to send notification to client: {err:?}");
        }
    }

    pub(crate) async fn send_error(&self, id: RequestId, error: JSONRPCErrorError) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let outgoing_message = OutgoingMessage::Error(OutgoingError { id, error });
        if let Err(err) = self.sender.send(outgoing_message).await {
            warn!("failed to send error to client: {err:?}");
        }
    }
}

/// Outgoing message from the server to the client.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum OutgoingMessage {
    Request(ServerRequest),
    Notification(OutgoingNotification),
    /// AppServerNotification is specific to the case where this is run as an
    /// "app server" as opposed to an MCP server.
    AppServerNotification(ServerNotification),
    Response(OutgoingResponse),
    Error(OutgoingError),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingNotification {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingResponse {
    pub id: RequestId,
    pub result: Result,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OutgoingError {
    pub error: JSONRPCErrorError,
    pub id: RequestId,
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use savfox_app_server_protocol::{
        AccountLoginCompletedNotification, AccountRateLimitsUpdatedNotification,
        AccountUpdatedNotification, AuthMode, ConfigWarningNotification, RateLimitSnapshot,
        RateLimitWindow,
    };
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    #[tokio::test]
    async fn cancelling_while_queue_is_full_leaves_no_callback() {
        use savfox_app_server_protocol::{
            ChatgptAuthTokensRefreshParams, ChatgptAuthTokensRefreshReason,
        };
        let (tx, mut transport) = mpsc::channel(1);
        let outgoing = OutgoingMessageSender::new(tx);
        outgoing.send_response(RequestId::Integer(7), ()).await;
        let request = || {
            ServerRequestPayload::ChatgptAuthTokensRefresh(ChatgptAuthTokensRefreshParams {
                reason: ChatgptAuthTokensRefreshReason::Unauthorized,
                previous_account_id: None,
            })
        };
        tokio::select! {
            biased;
            _ = outgoing.send_request(request()) => panic!("full queue"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(outgoing.request_id_to_callback.lock().await.is_empty());
        outgoing.shutdown().await;
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            outgoing.send_request(request()),
        )
        .await
        .expect("shutdown wakes blocked sender");
        assert!(reply.await.is_err());
        assert!(matches!(
            transport.recv().await,
            Some(OutgoingMessage::Response(_))
        ));
        assert!(transport.try_recv().is_err());
    }

    #[tokio::test]
    async fn shutdown_cancels_callbacks_and_joins_connection_tasks() {
        use std::sync::Arc;

        use savfox_app_server_protocol::{
            ChatgptAuthTokensRefreshParams, ChatgptAuthTokensRefreshReason,
        };
        let (tx, mut transport) = mpsc::channel(4);
        let outgoing = Arc::new(OutgoingMessageSender::new(tx));
        let rx = outgoing
            .send_request(ServerRequestPayload::ChatgptAuthTokensRefresh(
                ChatgptAuthTokensRefreshParams {
                    reason: ChatgptAuthTokensRefreshReason::Unauthorized,
                    previous_account_id: None,
                },
            ))
            .await;
        transport.recv().await.expect("request");
        // Reproduce a response handler retaining the object that owns its callback.
        let retained = outgoing.clone();
        outgoing
            .spawn_task(async move {
                let _ = rx.await;
                drop(retained);
            })
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(1), outgoing.shutdown())
            .await
            .expect("shutdown must complete");
        assert!(outgoing.request_id_to_callback.lock().await.is_empty());
        assert!(outgoing.tasks.lock().await.is_empty());
        assert_eq!(Arc::strong_count(&outgoing), 1);
        let late = outgoing
            .send_request(ServerRequestPayload::ChatgptAuthTokensRefresh(
                ChatgptAuthTokensRefreshParams {
                    reason: ChatgptAuthTokensRefreshReason::Unauthorized,
                    previous_account_id: None,
                },
            ))
            .await;
        assert!(late.await.is_err());
        drop(outgoing);
        assert!(transport.recv().await.is_none());
    }

    #[test]
    fn verify_account_login_completed_notification_serialization() {
        let notification =
            ServerNotification::AccountLoginCompleted(AccountLoginCompletedNotification {
                login_id: Some(Uuid::nil().to_string()),
                success: true,
                error: None,
            });

        let jsonrpc_notification = OutgoingMessage::AppServerNotification(notification);
        assert_eq!(
            json!({
                "method": "account/login/completed",
                "params": {
                    "loginId": Uuid::nil().to_string(),
                    "success": true,
                    "error": null,
                },
            }),
            serde_json::to_value(jsonrpc_notification)
                .expect("ensure the notification serializes correctly"),
            "ensure the notification serializes correctly"
        );
    }

    #[test]
    fn verify_account_rate_limits_notification_serialization() {
        let notification =
            ServerNotification::AccountRateLimitsUpdated(AccountRateLimitsUpdatedNotification {
                rate_limits: RateLimitSnapshot {
                    primary: Some(RateLimitWindow {
                        used_percent: 25,
                        window_duration_mins: Some(15),
                        resets_at: Some(123),
                    }),
                    secondary: None,
                    credits: None,
                    plan_type: Some(PlanType::Plus),
                },
            });

        let jsonrpc_notification = OutgoingMessage::AppServerNotification(notification);
        assert_eq!(
            json!({
                "method": "account/rateLimits/updated",
                "params": {
                    "rateLimits": {
                        "primary": {
                            "usedPercent": 25,
                            "windowDurationMins": 15,
                            "resetsAt": 123
                        },
                        "secondary": null,
                        "credits": null,
                        "planType": "plus"
                    }
                },
            }),
            serde_json::to_value(jsonrpc_notification)
                .expect("ensure the notification serializes correctly"),
            "ensure the notification serializes correctly"
        );
    }

    #[test]
    fn verify_account_updated_notification_serialization() {
        let notification = ServerNotification::AccountUpdated(AccountUpdatedNotification {
            auth_mode: Some(AuthMode::ApiKey),
        });

        let jsonrpc_notification = OutgoingMessage::AppServerNotification(notification);
        assert_eq!(
            json!({
                "method": "account/updated",
                "params": {
                    "authMode": "apikey"
                },
            }),
            serde_json::to_value(jsonrpc_notification)
                .expect("ensure the notification serializes correctly"),
            "ensure the notification serializes correctly"
        );
    }

    #[test]
    fn verify_config_warning_notification_serialization() {
        let notification = ServerNotification::ConfigWarning(ConfigWarningNotification {
            summary: "Config error: using defaults".to_owned(),
            details: Some("error loading config: bad config".to_owned()),
            path: None,
            range: None,
        });

        let jsonrpc_notification = OutgoingMessage::AppServerNotification(notification);
        assert_eq!(
            json!( {
                "method": "configWarning",
                "params": {
                    "summary": "Config error: using defaults",
                    "details": "error loading config: bad config",
                },
            }),
            serde_json::to_value(jsonrpc_notification)
                .expect("ensure the notification serializes correctly"),
            "ensure the notification serializes correctly"
        );
    }
}
