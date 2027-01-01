use std::io::{BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use savfox_app_server_protocol::{
    AskForApproval, ClientInfo, ClientNotification, ClientRequest,
    CommandExecutionApprovalDecision, FileChangeApprovalDecision, InitializeCapabilities,
    JSONRPCResponse, RequestId, SessionListParams, SessionResumeParams, SessionResumeResponse,
    SessionStartParams, SessionStartResponse, TurnStartParams, UserInput,
};
use serde::Serialize;

use crate::output::Output;
use crate::reader::{
    Messages, handle_server_request, read_messages, start_reader, wait_for_response,
};
use crate::state::{PendingRequest, ReaderEvent, State};

pub struct AppServerClient {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    messages: Option<Messages>,
    next_request_id: AtomicI64,
    state: Arc<Mutex<State>>,
    output: Output,
}

impl AppServerClient {
    pub fn spawn(
        savfox_bin: &str,
        config_overrides: &[String],
        output: Output,
        filtered_output: bool,
    ) -> Result<Self> {
        let mut cmd = Command::new(savfox_bin);
        for override_kv in config_overrides {
            cmd.arg("--config").arg(override_kv);
        }

        let mut child = cmd
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to start `{savfox_bin}` app-server"))?;

        let stdin = child
            .stdin
            .take()
            .context("savfox app-server stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("savfox app-server stdout unavailable")?;

        Ok(Self {
            child,
            stdin: Arc::new(Mutex::new(Some(stdin))),
            messages: Some(read_messages(
                BufReader::new(stdout),
                output.clone(),
                filtered_output,
            )),
            next_request_id: AtomicI64::new(1),
            state: Arc::new(Mutex::new(State::default())),
            output,
        })
    }

    pub fn initialize(&mut self) -> Result<()> {
        let request_id = self.next_request_id();
        let request = ClientRequest::Initialize {
            request_id: request_id.clone(),
            params: savfox_app_server_protocol::InitializeParams {
                client_info: ClientInfo {
                    name: "debug-client".to_string(),
                    title: Some("Debug Client".to_string()),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
                capabilities: Some(InitializeCapabilities {
                    experimental_api: true,
                }),
            },
        };

        self.send(&request)?;
        let response = self.read_until_response(&request_id)?;
        let _parsed: savfox_app_server_protocol::InitializeResponse =
            serde_json::from_value(response.result).context("decode initialize response")?;
        let initialized = ClientNotification::Initialized;
        self.send(&initialized)?;
        Ok(())
    }

    pub fn start_session(&mut self, params: SessionStartParams) -> Result<String> {
        let request_id = self.next_request_id();
        let request = ClientRequest::SessionStart {
            request_id: request_id.clone(),
            params,
        };
        self.send(&request)?;
        let response = self.read_until_response(&request_id)?;
        let parsed: SessionStartResponse =
            serde_json::from_value(response.result).context("decode session/start response")?;
        let session_id = parsed.session.id;
        self.set_session_id(session_id.clone());
        Ok(session_id)
    }

    pub fn resume_session(&mut self, params: SessionResumeParams) -> Result<String> {
        let request_id = self.next_request_id();
        let request = ClientRequest::SessionResume {
            request_id: request_id.clone(),
            params,
        };
        self.send(&request)?;
        let response = self.read_until_response(&request_id)?;
        let parsed: SessionResumeResponse =
            serde_json::from_value(response.result).context("decode session/resume response")?;
        let session_id = parsed.session.id;
        self.set_session_id(session_id.clone());
        Ok(session_id)
    }

    pub fn request_session_start(&self, params: SessionStartParams) -> Result<RequestId> {
        let request_id = self.next_request_id();
        let request = ClientRequest::SessionStart {
            request_id: request_id.clone(),
            params,
        };
        self.send_tracked(request_id, PendingRequest::Start, &request)
    }

    pub fn request_session_resume(&self, params: SessionResumeParams) -> Result<RequestId> {
        let request_id = self.next_request_id();
        let request = ClientRequest::SessionResume {
            request_id: request_id.clone(),
            params,
        };
        self.send_tracked(request_id, PendingRequest::Resume, &request)
    }

    pub fn request_session_list(&self, cursor: Option<String>) -> Result<RequestId> {
        let request_id = self.next_request_id();
        let request = ClientRequest::SessionList {
            request_id: request_id.clone(),
            params: SessionListParams {
                cursor,
                limit: None,
                sort_key: None,
                model_providers: None,
                source_kinds: None,
                archived: None,
            },
        };
        self.send_tracked(request_id, PendingRequest::List, &request)
    }

    pub fn send_turn(&self, session_id: &str, text: String) -> Result<RequestId> {
        let request_id = self.next_request_id();
        let request = ClientRequest::TurnStart {
            request_id: request_id.clone(),
            params: TurnStartParams {
                session_id: session_id.to_string(),
                input: vec![UserInput::Text {
                    text,
                    // Debug client sends plain text with no UI markup spans.
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        };
        self.send(&request)?;
        Ok(request_id)
    }

    pub fn start_reader(
        &mut self,
        events: Sender<ReaderEvent>,
        auto_approve: bool,
        filtered_output: bool,
    ) -> Result<()> {
        let messages = self.messages.take().context("reader already started")?;
        start_reader(
            messages,
            Arc::clone(&self.stdin),
            Arc::clone(&self.state),
            events,
            self.output.clone(),
            auto_approve,
            filtered_output,
        );
        Ok(())
    }

    pub fn session_id(&self) -> Option<String> {
        let state = self.state.lock().expect("state lock poisoned");
        state.session_id.clone()
    }

    pub fn set_session_id(&self, session_id: String) {
        let mut state = self.state.lock().expect("state lock poisoned");
        state.session_id = Some(session_id);
        self.remember_session_locked(&mut state);
    }

    pub fn use_session(&self, session_id: String) -> bool {
        let mut state = self.state.lock().expect("state lock poisoned");
        let known = state.known_sessions.iter().any(|id| id == &session_id);
        state.session_id = Some(session_id);
        self.remember_session_locked(&mut state);
        known
    }

    pub fn shutdown(&mut self) -> Result<()> {
        stop_server(&mut self.child, &self.stdin, Duration::from_secs(2)).context("stop app server")
    }

    fn send_tracked(
        &self,
        request_id: RequestId,
        kind: PendingRequest,
        request: &ClientRequest,
    ) -> Result<RequestId> {
        // Register before writing so even an immediate response can be matched.
        self.state
            .lock()
            .expect("state lock poisoned")
            .pending
            .insert(request_id.clone(), kind);
        if let Err(err) = self.send(request) {
            self.state
                .lock()
                .expect("state lock poisoned")
                .pending
                .remove(&request_id);
            return Err(err);
        }
        Ok(request_id)
    }

    fn remember_session_locked(&self, state: &mut State) {
        if let Some(session_id) = state.session_id.as_ref()
            && !state.known_sessions.iter().any(|id| id == session_id)
        {
            state.known_sessions.push(session_id.clone());
        }
    }

    fn next_request_id(&self) -> RequestId {
        let id = self.next_request_id.fetch_add(1, Ordering::SeqCst);
        RequestId::Integer(id)
    }

    fn send<T: Serialize>(&self, value: &T) -> Result<()> {
        let json = serde_json::to_string(value).context("serialize message")?;
        let mut line = json;
        line.push('\n');
        let mut stdin = self.stdin.lock().expect("stdin lock poisoned");
        let Some(stdin) = stdin.as_mut() else {
            anyhow::bail!("stdin already closed");
        };
        stdin.write_all(line.as_bytes()).context("write message")?;
        stdin.flush().context("flush message")?;
        Ok(())
    }

    fn read_until_response(&mut self, request_id: &RequestId) -> Result<JSONRPCResponse> {
        wait_for_response(
            self.messages.as_ref().context("reader already started")?,
            request_id,
            Instant::now() + Duration::from_secs(30),
            |request| {
                handle_server_request(
                    request,
                    &CommandExecutionApprovalDecision::Decline,
                    &FileChangeApprovalDecision::Decline,
                    &self.stdin,
                    &self.output,
                )
            },
        )
    }
}

// A reader answering a server request may be holding the pipe lock while
// blocked in write_all. The grace period includes waiting for that writer.
fn stop_server(
    child: &mut Child,
    stdin: &Mutex<Option<ChildStdin>>,
    grace: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + grace;
    let mut closed = false;
    while child.try_wait()?.is_none() {
        if !closed {
            match stdin.try_lock() {
                Ok(mut pipe) => {
                    pipe.take();
                    closed = true;
                }
                Err(std::sync::TryLockError::Poisoned(err)) => {
                    err.into_inner().take();
                    closed = true;
                }
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // The server may have exited between try_wait and kill.
            if let Err(err) = child.kill()
                && child.try_wait()?.is_none()
            {
                return Err(err);
            }
            child.wait()?;
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    Ok(())
}

// Startup can fail before the normal shutdown path closes the pipe.
impl Drop for AppServerClient {
    fn drop(&mut self) {
        let _ = stop_server(&mut self.child, &self.stdin, Duration::ZERO);
    }
}

pub fn build_session_start_params(
    approval_policy: AskForApproval,
    model: Option<String>,
    model_provider: Option<String>,
    cwd: Option<String>,
) -> SessionStartParams {
    SessionStartParams {
        model,
        model_provider,
        cwd,
        approval_policy: Some(approval_policy),
        experimental_raw_events: false,
        ..Default::default()
    }
}

pub fn build_session_resume_params(
    session_id: String,
    approval_policy: AskForApproval,
    model: Option<String>,
    model_provider: Option<String>,
    cwd: Option<String>,
) -> SessionResumeParams {
    SessionResumeParams {
        session_id,
        model,
        model_provider,
        cwd,
        approval_policy: Some(approval_policy),
        ..Default::default()
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[test]
    fn child_fixture() {
        match std::env::var("SAVFOX_SHUTDOWN_FIXTURE").as_deref() {
            Ok("eof") => {
                std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
            }
            Ok("stall") => std::thread::sleep(Duration::from_secs(30)),
            _ => {}
        }
    }

    fn server(mode: &str) -> (Child, Mutex<Option<ChildStdin>>) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "client::shutdown_tests::child_fixture"])
            .env("SAVFOX_SHUTDOWN_FIXTURE", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pipe = child.stdin.take();
        (child, Mutex::new(pipe))
    }

    #[test]
    fn closed_pipe_does_not_leave_pending_requests() {
        let (child, pipe) = server("eof");
        drop(pipe);
        let client = AppServerClient {
            child,
            stdin: Arc::new(Mutex::new(None)),
            messages: None,
            next_request_id: AtomicI64::new(1),
            state: Arc::new(Mutex::new(State::default())),
            output: Output::new(),
        };
        assert!(client.request_session_start(Default::default()).is_err());
        assert!(client.state.lock().unwrap().pending.is_empty());
        assert!(client.request_session_resume(Default::default()).is_err());
        assert!(client.state.lock().unwrap().pending.is_empty());
        assert!(client.request_session_list(None).is_err());
        assert!(client.state.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn cooperative_server_exits_on_eof() {
        let (mut child, pipe) = server("eof");
        stop_server(&mut child, &pipe, Duration::from_secs(5)).unwrap();
        assert!(pipe.lock().unwrap().is_none());
        assert!(child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn poisoned_pipe_still_delivers_eof() {
        let (mut child, pipe) = server("eof");
        let _ = std::panic::catch_unwind(|| {
            let _writer = pipe.lock().unwrap();
            panic!("simulate failed writer");
        });
        stop_server(&mut child, &pipe, Duration::from_secs(5)).unwrap();
        assert!(child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn stalled_server_is_reaped_even_with_a_busy_writer() {
        for busy in [false, true] {
            let (mut child, pipe) = server("stall");
            let _writer = busy.then(|| pipe.lock().unwrap());
            let start = Instant::now();
            stop_server(&mut child, &pipe, Duration::from_millis(100)).unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(!child.try_wait().unwrap().unwrap().success());
        }
    }
}
