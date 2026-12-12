use std::io::{BufRead, Write};
use std::sync::mpsc::Sender;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::Context;
use savfox_app_server_protocol::{
    CommandExecutionApprovalDecision, CommandExecutionRequestApprovalResponse,
    FileChangeApprovalDecision, FileChangeRequestApprovalResponse, JSONRPCNotification,
    JSONRPCRequest, JSONRPCResponse, JsonRpcMessage, ServerNotification, ServerRequest,
    SessionItem, SessionListResponse, SessionResumeResponse, SessionStartResponse,
};
use serde::Serialize;

use crate::output::{LabelColor, Output};
use crate::state::{PendingRequest, ReaderEvent, State};

pub(crate) type Messages = Receiver<std::io::Result<JsonRpcMessage>>;

// One owner reads stdout for the whole process, including bootstrap. A slow
// consumer pushes back on the pipe instead of accumulating unbounded output.
pub(crate) fn read_messages(
    input: impl BufRead + Send + 'static,
    output: Output,
    filtered: bool,
) -> Messages {
    let (tx, rx) = mpsc::sync_channel(32);
    thread::spawn(move || {
        for line in input.lines() {
            let line = match line {
                Ok(line) => line,
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            };
            if !line.is_empty() && !filtered {
                let _ = output.server_line(&line);
            }
            if let Ok(message) = serde_json::from_str(&line)
                && tx.send(Ok(message)).is_err()
            {
                break;
            }
        }
    });
    rx
}

pub(crate) fn wait_for_response(
    messages: &Messages,
    id: &savfox_app_server_protocol::RequestId,
    deadline: Instant,
    mut on_request: impl FnMut(JSONRPCRequest) -> anyhow::Result<()>,
) -> anyhow::Result<JSONRPCResponse> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            anyhow::bail!("timeout awaiting response {id:?}");
        }
        let message = match messages.recv_timeout(deadline - now) {
            Ok(message) => message.context("read server output")?,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                anyhow::bail!("timeout awaiting response {id:?}")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("server closed stdout while awaiting response {id:?}")
            }
        };
        match message {
            JsonRpcMessage::Response(r) if &r.id == id => return Ok(r),
            JsonRpcMessage::Error(e) if &e.id == id => {
                anyhow::bail!("RPC {id:?} failed ({}): {}", e.error.code, e.error.message)
            }
            JsonRpcMessage::Request(request) => on_request(request)?,
            _ => {}
        }
    }
}

pub fn start_reader(
    messages: Messages,
    stdin: Arc<Mutex<Option<std::process::ChildStdin>>>,
    state: Arc<Mutex<State>>,
    events: Sender<ReaderEvent>,
    output: Output,
    auto_approve: bool,
    filtered_output: bool,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let command_decision = if auto_approve {
            CommandExecutionApprovalDecision::Accept
        } else {
            CommandExecutionApprovalDecision::Decline
        };
        let file_decision = if auto_approve {
            FileChangeApprovalDecision::Accept
        } else {
            FileChangeApprovalDecision::Decline
        };

        for message in messages {
            let message = match message {
                Ok(msg) => msg,
                Err(err) => {
                    let _ = output.client_line(&format!("failed to read from server: {err}"));
                    break;
                }
            };
            match message {
                JsonRpcMessage::Request(request) => {
                    if let Err(err) = handle_server_request(
                        request,
                        &command_decision,
                        &file_decision,
                        &stdin,
                        &output,
                    ) {
                        let _ =
                            output.client_line(&format!("failed to handle server request: {err}"));
                    }
                }
                JsonRpcMessage::Response(response) => {
                    if let Err(err) = handle_response(response, &state, &events) {
                        let _ = output.client_line(&format!("failed to handle response: {err}"));
                    }
                }
                JsonRpcMessage::Notification(notification) => {
                    if filtered_output
                        && let Err(err) = handle_filtered_notification(notification, &output)
                    {
                        let _ =
                            output.client_line(&format!("failed to filter notification: {err}"));
                    }
                }
                JsonRpcMessage::Error(e) => {
                    state
                        .lock()
                        .expect("state lock poisoned")
                        .pending
                        .remove(&e.id);
                    let _ = output.client_line(&format!(
                        "RPC {:?} failed ({}): {}",
                        e.id, e.error.code, e.error.message
                    ));
                }
            }
        }
    })
}

pub(crate) fn handle_server_request(
    request: JSONRPCRequest,
    command_decision: &CommandExecutionApprovalDecision,
    file_decision: &FileChangeApprovalDecision,
    stdin: &Arc<Mutex<Option<std::process::ChildStdin>>>,
    output: &Output,
) -> anyhow::Result<()> {
    let server_request = match ServerRequest::try_from(request.clone()) {
        Ok(server_request) => server_request,
        Err(_) => return Ok(()),
    };

    match server_request {
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
            let response = CommandExecutionRequestApprovalResponse {
                decision: command_decision.clone(),
            };
            output.client_line(&format!(
                "auto-response for command approval {request_id:?}: {command_decision:?} ({params:?})"
            ))?;
            send_response(stdin, request_id, response)
        }
        ServerRequest::FileChangeRequestApproval { request_id, params } => {
            let response = FileChangeRequestApprovalResponse {
                decision: file_decision.clone(),
            };
            output.client_line(&format!(
                "auto-response for file change approval {request_id:?}: {file_decision:?} ({params:?})"
            ))?;
            send_response(stdin, request_id, response)
        }
        _ => Ok(()),
    }
}

fn handle_response(
    response: JSONRPCResponse,
    state: &Arc<Mutex<State>>,
    events: &Sender<ReaderEvent>,
) -> anyhow::Result<()> {
    let pending = {
        let mut state = state.lock().expect("state lock poisoned");
        state.pending.remove(&response.id)
    };

    let Some(pending) = pending else {
        return Ok(());
    };

    match pending {
        PendingRequest::Start => {
            let parsed = serde_json::from_value::<SessionStartResponse>(response.result)
                .context("decode session/start response")?;
            let session_id = parsed.session.id;
            {
                let mut state = state.lock().expect("state lock poisoned");
                state.session_id = Some(session_id.clone());
                if !state.known_sessions.iter().any(|id| id == &session_id) {
                    state.known_sessions.push(session_id.clone());
                }
            }
            events.send(ReaderEvent::SessionReady { session_id }).ok();
        }
        PendingRequest::Resume => {
            let parsed = serde_json::from_value::<SessionResumeResponse>(response.result)
                .context("decode session/resume response")?;
            let session_id = parsed.session.id;
            {
                let mut state = state.lock().expect("state lock poisoned");
                state.session_id = Some(session_id.clone());
                if !state.known_sessions.iter().any(|id| id == &session_id) {
                    state.known_sessions.push(session_id.clone());
                }
            }
            events.send(ReaderEvent::SessionReady { session_id }).ok();
        }
        PendingRequest::List => {
            let parsed = serde_json::from_value::<SessionListResponse>(response.result)
                .context("decode session/list response")?;
            let session_ids: Vec<String> =
                parsed.data.into_iter().map(|session| session.id).collect();
            {
                let mut state = state.lock().expect("state lock poisoned");
                for session_id in &session_ids {
                    if !state.known_sessions.iter().any(|id| id == session_id) {
                        state.known_sessions.push(session_id.clone());
                    }
                }
            }
            events
                .send(ReaderEvent::SessionList {
                    session_ids,
                    next_cursor: parsed.next_cursor,
                })
                .ok();
        }
    }

    Ok(())
}

fn handle_filtered_notification(
    notification: JSONRPCNotification,
    output: &Output,
) -> anyhow::Result<()> {
    let Ok(server_notification) = ServerNotification::try_from(notification) else {
        return Ok(());
    };

    match server_notification {
        ServerNotification::ItemCompleted(payload) => {
            emit_filtered_item(payload.item, &payload.session_id, output)
        }
        _ => Ok(()),
    }
}

fn emit_filtered_item(item: SessionItem, session_id: &str, output: &Output) -> anyhow::Result<()> {
    let session_label = output.format_label(session_id, LabelColor::Session);
    match item {
        SessionItem::AgentMessage { text, .. } => {
            let label = output.format_label("assistant", LabelColor::Assistant);
            output.server_line(&format!("{session_label} {label}: {text}"))?;
        }
        SessionItem::Plan { text, .. } => {
            let label = output.format_label("assistant", LabelColor::Assistant);
            output.server_line(&format!("{session_label} {label}: plan"))?;
            write_multiline(output, &session_label, &format!("{label}:"), &text)?;
        }
        SessionItem::CommandExecution {
            command,
            status,
            exit_code,
            aggregated_output,
            ..
        } => {
            let label = output.format_label("tool", LabelColor::Tool);
            output.server_line(&format!(
                "{session_label} {label}: command {command} ({status:?})"
            ))?;
            if let Some(exit_code) = exit_code {
                let label = output.format_label("tool exit", LabelColor::ToolMeta);
                output.server_line(&format!("{session_label} {label}: {exit_code}"))?;
            }
            if let Some(aggregated_output) = aggregated_output {
                let label = output.format_label("tool output", LabelColor::ToolMeta);
                write_multiline(
                    output,
                    &session_label,
                    &format!("{label}:"),
                    &aggregated_output,
                )?;
            }
        }
        SessionItem::FileChange {
            changes, status, ..
        } => {
            let label = output.format_label("tool", LabelColor::Tool);
            output.server_line(&format!(
                "{session_label} {label}: file change ({status:?}, {} files)",
                changes.len()
            ))?;
        }
        SessionItem::McpToolCall {
            server,
            tool,
            status,
            arguments,
            result,
            error,
            ..
        } => {
            let label = output.format_label("tool", LabelColor::Tool);
            output.server_line(&format!(
                "{session_label} {label}: {server}.{tool} ({status:?})"
            ))?;
            if !arguments.is_null() {
                let label = output.format_label("tool args", LabelColor::ToolMeta);
                output.server_line(&format!("{session_label} {label}: {arguments}"))?;
            }
            if let Some(result) = result {
                let label = output.format_label("tool result", LabelColor::ToolMeta);
                output.server_line(&format!("{session_label} {label}: {result:?}"))?;
            }
            if let Some(error) = error {
                let label = output.format_label("tool error", LabelColor::ToolMeta);
                output.server_line(&format!("{session_label} {label}: {error:?}"))?;
            }
        }
        _ => {}
    }

    Ok(())
}

fn write_multiline(
    output: &Output,
    session_label: &str,
    header: &str,
    text: &str,
) -> anyhow::Result<()> {
    output.server_line(&format!("{session_label} {header}"))?;
    for line in text.lines() {
        output.server_line(&format!("{session_label}   {line}"))?;
    }
    Ok(())
}

fn send_response<T: Serialize>(
    stdin: &Arc<Mutex<Option<std::process::ChildStdin>>>,
    request_id: savfox_app_server_protocol::RequestId,
    response: T,
) -> anyhow::Result<()> {
    let result = serde_json::to_value(response).context("serialize response")?;
    let message = JSONRPCResponse {
        id: request_id,
        result,
    };
    let json = serde_json::to_string(&message).context("serialize response message")?;
    let mut line = json;
    line.push('\n');

    let mut stdin = stdin.lock().expect("stdin lock poisoned");
    let Some(stdin) = stdin.as_mut() else {
        anyhow::bail!("stdin already closed");
    };
    stdin.write_all(line.as_bytes()).context("write response")?;
    stdin.flush().context("flush response")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use savfox_app_server_protocol::RequestId;
    use std::time::Duration;

    #[test]
    fn matching_initialize_error_does_not_require_eof() {
        let (tx, rx) = mpsc::channel();
        let error = serde_json::from_str(
            r#"{"id":1,"error":{"code":-32000,"message":"cannot initialize"}}"#,
        )
        .expect("valid error reply");
        tx.send(Ok(error)).expect("queue error reply");
        let err = wait_for_response(
            &rx,
            &RequestId::Integer(1),
            Instant::now() + Duration::from_secs(1),
            |_| Ok(()),
        )
        .expect_err("matching error must fail");
        assert!(err.to_string().contains("(-32000): cannot initialize"));
        drop(tx);
    }

    #[test]
    fn pump_survives_unrelated_errors_and_reverse_requests() {
        let lines = br#"{"id":2,"error":{"code":-32000,"message":"other"}}
{"id":9,"method":"approval"}
{"id":1,"result":true}
{"method":"later"}
"#;
        let rx = read_messages(&lines[..], Output::new(), true);
        let mut requests = Vec::new();
        let reply = wait_for_response(
            &rx,
            &RequestId::Integer(1),
            Instant::now() + Duration::from_secs(1),
            |r| {
                requests.push(r.method);
                Ok(())
            },
        )
        .expect("matching response");
        assert_eq!(requests, ["approval"]);
        assert_eq!(reply.result, true);
        assert!(matches!(
            rx.recv()
                .expect("reader connected")
                .expect("valid notification"),
            JsonRpcMessage::Notification(_)
        ));
    }

    #[test]
    fn expired_budget_wins_even_with_queued_traffic() {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(
            serde_json::from_str(r#"{"method":"busy"}"#).expect("valid unrelated message")
        ))
        .expect("queue unrelated message");
        let err = wait_for_response(&rx, &RequestId::Integer(1), Instant::now(), |_| Ok(()))
            .expect_err("expired budget must fail");
        assert!(err.to_string().contains("timeout"));
        assert!(rx.try_recv().is_ok());
    }
}
