//! Codex app-server's newline-delimited JSON-RPC transport. Each invocation
//! owns a child process; durable Codex threads survive process restarts.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::Command;

use crate::agent_terminal_delegate::TerminalEventSink;
use crate::terminal_agent::{
    TerminalAgentEvent, TerminalCommandSpec, TerminalExitReason, TerminalSupervisorResult,
};
use crate::terminal_protocol::{Telemetry, TurnControl, cancelled};

// Serialize turns (and workspace cleanup) for the same Savfox session, while
// allowing independent sessions to run concurrently.
pub(crate) async fn session_lock(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = BTreeMap<std::path::PathBuf, Weak<tokio::sync::Mutex<()>>>;
    static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();
    let lock = {
        let mut locks = LOCKS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = locks
            .get(path)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
        locks.insert(path.to_owned(), Arc::downgrade(&lock));
        lock
    };
    lock.lock_owned().await
}

struct Client<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
    limit: usize,
    sink: Option<TerminalEventSink>,
    control: Option<TurnControl>,
    cwd: std::path::PathBuf,
    telemetry: Telemetry,
    decisions: std::collections::BTreeSet<String>,
    messages: BTreeMap<String, String>,
    order: Vec<String>,
    phases: BTreeMap<String, String>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    completed: Option<Value>,
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Client<R, W> {
    async fn send(&mut self, message: Value) -> anyhow::Result<()> {
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn receive(&mut self) -> anyhow::Result<Value> {
        let mut bytes = Vec::new();
        let size = (&mut self.reader)
            .take(self.limit as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .await?;
        if size == 0 {
            bail!("Codex app-server closed stdout before completing the turn");
        }
        if size > self.limit {
            bail!("Codex app-server message exceeds the configured output limit");
        }
        serde_json::from_slice(&bytes).context("invalid Codex app-server JSON-RPC message")
    }

    fn emit(&self, event: TerminalAgentEvent) {
        if let Some(sink) = &self.sink {
            sink(event);
        }
    }

    async fn handle(&mut self, message: Value) -> anyhow::Result<()> {
        let Some(method) = message["method"].as_str() else {
            return Ok(());
        };
        if let Some(id) = message.get("id") {
            // Never silently grant permissions on behalf of a gateway user.
            let result = match method {
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                    let p = &message["params"];
                    let decision = if let Some(control) = &self.control
                        && self.turn_id.is_some()
                        && p["threadId"].as_str() == self.thread_id.as_deref()
                        && p["turnId"].as_str() == self.turn_id.as_deref()
                        && p["itemId"].as_str().is_some_and(|v| !v.is_empty())
                        && p["additionalPermissions"].is_null()
                        && p["networkApprovalContext"].is_null()
                        && p["availableDecisions"]
                            .as_array()
                            .is_none_or(|list| list.iter().any(|v| v == "accept"))
                        && self.decisions.insert(id.to_string())
                    {
                        control.decision(id, method, p, &self.cwd).await
                    } else {
                        "decline"
                    };
                    json!({"decision":decision})
                }
                "item/permissions/requestApproval" => json!({"permissions": {}, "scope": "turn"}),
                "mcpServer/elicitation/request" => json!({"action": "decline", "content": null}),
                _ => {
                    self.send(json!({"id": id, "error": {"code": -32601, "message": "Gateway does not support this Codex server request"}})).await?;
                    bail!("unsupported Codex app-server request: {method}");
                }
            };
            self.send(json!({"id": id, "result": result})).await?;
            self.emit(TerminalAgentEvent::Log {
                stream: "stderr".to_owned(),
                text: format!(
                    "Codex request {method} · {}",
                    result["decision"].as_str().unwrap_or("decline")
                ),
            });
            return Ok(());
        }
        let params = &message["params"];
        if let Some(thread_id) = params["threadId"].as_str()
            && self.thread_id.as_deref() != Some(thread_id)
        {
            return Ok(());
        }
        // Older servers omit turn IDs on some notifications. When supplied,
        // both the envelope and the nested turn must match the accepted turn.
        if self.turn_id.is_none()
            || [params.get("turnId"), params["turn"].get("id")]
                .into_iter()
                .flatten()
                .any(|id| id.as_str() != self.turn_id.as_deref())
        {
            return Ok(());
        }
        match method {
            "item/started" if params["item"]["type"] == "agentMessage" => {
                let item = &params["item"];
                if let (Some(id), Some(phase)) = (item["id"].as_str(), item["phase"].as_str()) {
                    self.phases.insert(id.to_owned(), phase.to_owned());
                }
            }
            "item/agentMessage/delta" => {
                let id = params["itemId"]
                    .as_str()
                    .context("Codex delta is missing itemId")?;
                let delta = params["delta"]
                    .as_str()
                    .context("Codex delta is missing text")?;
                if !self.messages.contains_key(id) {
                    self.order.push(id.to_owned());
                }
                let total: usize = self.messages.values().map(String::len).sum();
                if total.saturating_add(delta.len()) > self.limit {
                    bail!("Codex reply exceeds the configured output limit");
                }
                self.messages
                    .entry(id.to_owned())
                    .or_default()
                    .push_str(delta);
                // Some servers only provide the phase on completion. Buffer
                // those items so commentary never becomes answer text.
                if let Some(phase) = self.phases.get(id) {
                    self.emit_message(phase, delta);
                }
            }
            "item/completed" if params["item"]["type"] == "agentMessage" => {
                let item = &params["item"];
                let id = item["id"].as_str().context("Codex message is missing id")?;
                let text = item["text"]
                    .as_str()
                    .context("Codex message is missing text")?;
                let total: usize = self
                    .messages
                    .iter()
                    .filter(|(key, _)| key.as_str() != id)
                    .map(|(_, value)| value.len())
                    .sum();
                if total.saturating_add(text.len()) > self.limit {
                    bail!("Codex reply exceeds the configured output limit");
                }
                if !self.messages.contains_key(id) {
                    self.order.push(id.to_owned());
                }
                let previous = self.phases.get(id);
                let phase = item["phase"]
                    .as_str()
                    .or(previous.map(String::as_str))
                    .unwrap_or("final_answer");
                let emitted = previous
                    .and_then(|_| self.messages.get(id))
                    .map_or("", String::as_str);
                if let Some(suffix) = text.strip_prefix(emitted) {
                    self.emit_message(phase, suffix);
                }
                self.phases.insert(id.to_owned(), phase.to_owned());
                self.messages.insert(id.to_owned(), text.to_owned());
            }
            "item/started" | "item/completed" => self.telemetry.codex_item(
                &params["item"],
                method == "item/completed",
                self.sink.as_ref(),
            ),
            "thread/tokenUsage/updated" => self
                .telemetry
                .set_usage(&params["tokenUsage"]["last"], true),
            "turn/completed" => self.completed = Some(params["turn"].clone()),
            "error" => self.emit(TerminalAgentEvent::Log {
                stream: "stderr".to_owned(),
                text: params.to_string(),
            }),
            _ => {}
        }
        Ok(())
    }

    fn emit_message(&self, phase: &str, text: &str) {
        if !text.is_empty() {
            self.emit(TerminalAgentEvent::OutputDelta {
                stream: if phase == "commentary" {
                    "progress"
                } else {
                    "stdout"
                }
                .to_owned(),
                text: text.to_owned(),
            });
        }
    }

    fn reply(&self) -> String {
        self.order
            .iter()
            .filter(|id| {
                !self
                    .phases
                    .get(*id)
                    .is_some_and(|phase| phase == "commentary")
            })
            .filter_map(|id| self.messages.get(id))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    async fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let mut early = Vec::new();
        let mut remaining = self.limit;
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"id": id, "method": method, "params": params}))
            .await?;
        loop {
            let message = self.receive().await?;
            if message["id"] == id && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    bail!("Codex {method} failed: {error}");
                }
                let result = message
                    .get("result")
                    .cloned()
                    .context("Codex response is missing result")?;
                if method == "turn/start" {
                    self.turn_id = Some(
                        result["turn"]["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .context("Codex response is missing turn.id")?
                            .to_owned(),
                    );
                    for notification in early {
                        self.handle(notification).await?;
                        if self.completed.is_some() {
                            break;
                        }
                    }
                }
                return Ok(result);
            }
            // Server requests need an immediate reply even before turn/start returns.
            if method == "turn/start"
                && message.get("id").is_none()
                && matches!(
                    message["method"].as_str(),
                    Some(
                        "thread/tokenUsage/updated"
                            | "item/started"
                            | "item/agentMessage/delta"
                            | "item/completed"
                            | "turn/completed"
                            | "error"
                    )
                )
            {
                if let Some(thread_id) = message["params"]["threadId"].as_str()
                    && self.thread_id.as_deref() != Some(thread_id)
                {
                    continue;
                }
                remaining = remaining
                    .checked_sub(serde_json::to_vec(&message)?.len())
                    .context("Codex pending notifications exceed the configured output limit")?;
                early.push(message);
            } else {
                self.handle(message).await?;
            }
        }
    }

    async fn interrupt(&mut self) -> anyhow::Result<()> {
        if let (Some(thread), Some(turn)) = (&self.thread_id, &self.turn_id) {
            let params = json!({"threadId":thread,"turnId":turn});
            self.request("turn/interrupt", params).await?;
        }
        Ok(())
    }

    async fn turn(
        &mut self,
        thread_path: &Path,
        cwd: &Path,
        prompt: &str,
        resumed_prompt: &str,
        resume: bool,
    ) -> anyhow::Result<String> {
        self.request("initialize", json!({"clientInfo": {"name": "savfox_gateway", "title": "Savfox Gateway", "version": env!("CARGO_PKG_VERSION")}})).await?;
        self.send(json!({"method": "initialized"})).await?;
        let saved = if resume {
            match tokio::fs::read_to_string(thread_path).await {
                Ok(id) => Some(id),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.into()),
            }
        } else {
            None
        };
        let mut params = json!({"cwd": cwd});
        if let Some(id) = &saved {
            params["threadId"] = json!(id.trim());
        }
        let result = self
            .request(
                if saved.is_some() {
                    "thread/resume"
                } else {
                    "thread/start"
                },
                params,
            )
            .await?;
        let id = result["thread"]["id"]
            .as_str()
            .context("Codex response is missing thread.id")?
            .to_owned();
        if let Some(expected) = &saved
            && id != expected.trim()
        {
            bail!(
                "Codex resumed an unexpected thread (expected {}, got {id})",
                expected.trim()
            );
        }
        if resume {
            crate::agent_terminal_delegate::write_atomic(thread_path, id.as_bytes().to_vec())
                .await?;
        }
        self.thread_id = Some(id.clone());
        self.request("turn/start", json!({"threadId": id, "input": [{"type": "text", "text": if saved.is_some() { resumed_prompt } else { prompt }}]})).await?;
        loop {
            if let Some(turn) = self.completed.take() {
                if turn["status"] != "completed" {
                    bail!("Codex turn did not complete successfully: {turn}");
                }
                return Ok(self.reply());
            }
            let message = self.receive().await?;
            self.handle(message).await?;
        }
    }
}

#[cfg(test)]
pub(crate) async fn run(
    spec: TerminalCommandSpec,
    thread_path: &Path,
    values: &crate::terminal_agent::TerminalTemplateValues,
    resume: bool,
    sink: Option<TerminalEventSink>,
) -> TerminalSupervisorResult {
    run_controlled(
        spec,
        thread_path,
        values,
        resume,
        sink,
        None,
        &mut Telemetry::default(),
    )
    .await
}

pub(crate) async fn run_controlled(
    spec: TerminalCommandSpec,
    thread_path: &Path,
    values: &crate::terminal_agent::TerminalTemplateValues,
    resume: bool,
    sink: Option<TerminalEventSink>,
    control: Option<&TurnControl>,
    telemetry: &mut Telemetry,
) -> TerminalSupervisorResult {
    let mut result = TerminalSupervisorResult {
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        pid: None,
        exit_code: None,
        exit_reason: TerminalExitReason::SpawnError,
        error: None,
    };
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .envs(&spec.env)
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            result.error = Some(format!("failed to start Codex app-server: {err}"));
            return result;
        }
    };
    result.pid = child.id();
    let stderr = child.stderr.take().expect("piped stderr");
    let limit = spec.max_output_bytes;
    // Drain continuously even after reaching the retained-log limit.
    let mut stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut retained = Vec::new();
        let mut buffer = [0u8; 4096];
        let mut truncated = false;
        loop {
            let size = reader.read(&mut buffer).await?;
            if size == 0 {
                break;
            }
            let keep = size.min(limit.saturating_sub(retained.len()));
            retained.extend_from_slice(&buffer[..keep]);
            truncated |= keep < size;
        }
        Ok::<_, std::io::Error>((String::from_utf8_lossy(&retained).into_owned(), truncated))
    });
    let _stderr_guard = AbortOnDrop(stderr_task.abort_handle());
    let mut client = Client {
        reader: BufReader::new(child.stdout.take().expect("piped stdout")),
        writer: child.stdin.take().expect("piped stdin"),
        next_id: 1,
        limit,
        sink,
        control: control.cloned(),
        cwd: spec.cwd.clone(),
        telemetry: Telemetry::default(),
        decisions: Default::default(),
        messages: BTreeMap::new(),
        order: Vec::new(),
        phases: BTreeMap::new(),
        thread_id: None,
        turn_id: None,
        completed: None,
    };
    let resumed_prompt = format!("{}\n\n{}", values.prompt, values.attachment_manifest);
    let outcome = tokio::select! {
        biased;
        _=cancelled(control)=>None,
        result=tokio::time::timeout(spec.timeout,client.turn(thread_path,&spec.cwd,&values.full_prompt,&resumed_prompt,resume))=>Some(result)
    };
    match outcome {
        Some(Ok(Ok(reply))) => {
            result.stdout = reply;
            result.exit_reason = TerminalExitReason::Completed;
            result.exit_code = Some(0);
        }
        Some(Ok(Err(err))) => {
            result.exit_reason = TerminalExitReason::IoError;
            result.error = Some(err.to_string());
        }
        interrupted => {
            let timeout = interrupted.is_some();
            result.exit_reason = if timeout {
                TerminalExitReason::Timeout
            } else {
                TerminalExitReason::IoError
            };
            result.error = Some(
                if timeout {
                    "Codex app-server turn timed out"
                } else {
                    "Codex turn cancelled"
                }
                .to_owned(),
            );
            client.control = None;
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), client.interrupt()).await;
        }
    }
    *telemetry = std::mem::take(&mut client.telemetry);
    // Closing stdin lets app-server flush its durable thread history before
    // exiting. Failed or timed-out turns still require immediate termination.
    drop(client);
    let graceful_exit = result.exit_reason.is_success()
        && matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await,
            Ok(Ok(_))
        );
    if !graceful_exit {
        let _ = child.kill().await;
    }
    if let Ok(Ok(Ok((stderr, truncated)))) =
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut stderr_task).await
    {
        result.stderr = stderr;
        result.stderr_truncated = truncated;
    } else {
        stderr_task.abort();
        result.stderr_truncated = true;
    }
    result
}

#[cfg(test)]
mod tests {
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

    use super::*;

    fn client(
        stream: DuplexStream,
    ) -> Client<BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>> {
        let (reader, writer) = tokio::io::split(stream);
        Client {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            limit: 4096,
            sink: None,
            control: None,
            cwd: Default::default(),
            telemetry: Telemetry::default(),
            decisions: Default::default(),
            messages: BTreeMap::new(),
            order: Vec::new(),
            phases: BTreeMap::new(),
            thread_id: None,
            turn_id: None,
            completed: None,
        }
    }

    async fn read(reader: &mut BufReader<ReadHalf<DuplexStream>>) -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read request");
        serde_json::from_str(&line).expect("JSON request")
    }

    async fn write(writer: &mut (impl tokio::io::AsyncWrite + Unpin), value: Value) {
        writer
            .write_all(format!("{value}\n").as_bytes())
            .await
            .expect("write response");
    }

    #[tokio::test]
    async fn unrelated_threads_do_not_spend_the_pending_output_budget() {
        let (local, mut remote) = tokio::io::duplex(4096);
        let mut client = client(local);
        client.thread_id = Some("current".into());
        client.limit = 320;
        for _ in 0..3 {
            write(&mut remote, json!({"method":"item/agentMessage/delta","params":{"threadId":"other","itemId":"ignored","delta":"x".repeat(130)}})).await;
        }
        write(&mut remote, json!({"id":1,"result":{"turn":{"id":"live"}}})).await;
        client.request("turn/start", json!({})).await.unwrap();
        assert_eq!(client.turn_id.as_deref(), Some("live"));
        assert!(client.messages.is_empty());
    }

    #[tokio::test]
    async fn turn_start_bounds_pending_output_and_requires_a_turn_id() {
        for (message, expected) in [
            (
                json!({"method": "item/agentMessage/delta", "params": {"delta": "x".repeat(220)}}),
                "pending notifications",
            ),
            (json!({"id": 1, "result": {"turn": {}}}), "missing turn.id"),
        ] {
            let (local, mut remote) = tokio::io::duplex(4096);
            let mut client = client(local);
            client.limit = 320;
            write(&mut remote, message.clone()).await;
            write(&mut remote, message).await;
            remote.shutdown().await.expect("close input");
            let error = client.request("turn/start", json!({})).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(client.messages.is_empty());
        }
    }

    #[tokio::test]
    async fn mismatched_resume_keeps_binding_and_never_starts_a_turn() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("thread");
        tokio::fs::write(&path, "saved-thread").await.unwrap();
        let (local, remote) = tokio::io::duplex(8192);
        let mut client = client(local);
        let fake = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(remote);
            let mut reader = BufReader::new(reader);
            let init = read(&mut reader).await;
            write(&mut writer, json!({"id": init["id"], "result": {}})).await;
            assert_eq!(read(&mut reader).await["method"], "initialized");
            let resume = read(&mut reader).await;
            assert_eq!(resume["params"]["threadId"], "saved-thread");
            write(
                &mut writer,
                json!({"id": resume["id"], "result": {"thread": {"id":"another-thread"}}}),
            )
            .await;
            drop(writer);
            let mut remaining = String::new();
            reader.read_to_string(&mut remaining).await.unwrap();
            assert!(remaining.is_empty());
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.turn(&path, dir.path(), "unused", "next", true),
        )
        .await
        .expect("resume should settle without starting a turn");
        drop(client);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unexpected thread")
        );
        assert_eq!(
            tokio::fs::read_to_string(path).await.unwrap(),
            "saved-thread"
        );
        fake.await.unwrap();
    }

    #[tokio::test]
    async fn handshake_streaming_and_resume_preserve_thread_and_do_not_duplicate_history() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("thread");
        for (resume, status, retain) in [
            (false, "completed", true),
            (true, "completed", true),
            (true, "failed", true),
            (true, "interrupted", true),
            (false, "completed", false),
        ] {
            let (local, remote) = tokio::io::duplex(8192);
            let mut client = client(local);
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&events);
            client.sink = Some(Arc::new(move |event| {
                captured.lock().expect("event lock").push(event);
            }));
            let fake = tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(remote);
                let mut reader = BufReader::new(reader);
                let init = read(&mut reader).await;
                assert_eq!(init["method"], "initialize");
                assert_eq!(init["params"]["clientInfo"]["name"], "savfox_gateway");
                assert!(init.get("jsonrpc").is_none());
                write(&mut writer, json!({"id": init["id"], "result": {}})).await;
                assert_eq!(read(&mut reader).await["method"], "initialized");
                let thread = read(&mut reader).await;
                assert_eq!(
                    thread["method"],
                    if resume {
                        "thread/resume"
                    } else {
                        "thread/start"
                    }
                );
                if resume {
                    assert_eq!(thread["params"]["threadId"], "thread-1");
                }
                write(
                    &mut writer,
                    json!({"id": thread["id"], "result": {"thread": {"id": "thread-1"}}}),
                )
                .await;
                let turn = read(&mut reader).await;
                assert_eq!(turn["method"], "turn/start");
                assert_eq!(
                    turn["params"]["input"][0]["text"],
                    if resume { "next" } else { "history and first" }
                );
                write(&mut writer, json!({"method": "turn/completed", "params": {"threadId": "thread-1", "turn": {"id": "old", "status": "failed"}}})).await;
                write(&mut writer, json!({"method":"item/started","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"item-1","type":"agentMessage","phase":"final_answer"}}})).await;
                write(&mut writer, json!({"method": "item/agentMessage/delta", "params": {"threadId": "thread-1", "turnId": "turn-1", "itemId": "item-1", "delta": "hel"}})).await;
                write(
                    &mut writer,
                    json!({"id": turn["id"], "result": {"turn": {"id": "turn-1"}}}),
                )
                .await;
                write(&mut writer, json!({"method": "item/agentMessage/delta", "params": {"threadId": "other", "itemId": "ignored", "delta": "wrong"}})).await;
                write(&mut writer, json!({"method": "item/agentMessage/delta", "params": {"threadId": "thread-1", "turnId": "old", "itemId": "ignored", "delta": "wrong"}})).await;
                write(&mut writer, json!({"method": "item/agentMessage/delta", "params": {"threadId": "thread-1", "itemId": "item-1", "delta": "lo"}})).await;
                write(&mut writer, json!({"method": "item/completed", "params": {"threadId": "thread-1", "item": {"type": "agentMessage", "id": "item-1", "text": "hello"}}})).await;
                write(&mut writer, json!({"method": "turn/completed", "params": {"threadId": "thread-1", "turn": {"id": "turn-1", "status": status}}})).await;
            });
            let reply = client
                .turn(&path, dir.path(), "history and first", "next", retain)
                .await;
            if status == "completed" {
                assert_eq!(reply.expect("successful turn"), "hello");
            } else {
                assert!(reply.unwrap_err().to_string().contains(status));
            }
            assert_eq!(
                tokio::fs::read_to_string(&path)
                    .await
                    .expect("saved thread"),
                "thread-1"
            );
            fake.await.expect("fake server");
            assert_eq!(
                *events.lock().expect("event lock"),
                vec![
                    TerminalAgentEvent::OutputDelta {
                        stream: "stdout".to_owned(),
                        text: "hel".to_owned()
                    },
                    TerminalAgentEvent::OutputDelta {
                        stream: "stdout".to_owned(),
                        text: "lo".to_owned()
                    },
                ]
            );
        }
    }

    #[tokio::test]
    async fn interrupt_targets_the_accepted_turn() {
        let (local, remote) = tokio::io::duplex(4096);
        let mut client = client(local);
        client.thread_id = Some("thread".into());
        client.turn_id = Some("turn".into());
        let (reader, mut writer) = tokio::io::split(remote);
        let mut reader = BufReader::new(reader);
        let fake = async {
            let request = read(&mut reader).await;
            assert_eq!(request["method"], "turn/interrupt");
            assert_eq!(
                request["params"],
                json!({"threadId":"thread","turnId":"turn"})
            );
            write(&mut writer, json!({"id":request["id"],"result":{}})).await;
        };
        let (result, ()) = tokio::join!(client.interrupt(), fake);
        result.expect("interrupt accepted");
    }

    #[tokio::test]
    async fn only_answers_reach_history_even_with_late_phases() {
        let (local, _remote) = tokio::io::duplex(8192);
        let mut client = client(local);
        client.turn_id = Some("t".into());
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        client.sink = Some(Arc::new(move |event| {
            captured.lock().expect("events").push(event)
        }));
        client.handle(json!({"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"working"}})).await.expect("delta");
        for (id, phase, text) in [
            ("a", Some("commentary"), "working"),
            ("b", Some("partial_answer"), "first"),
            ("c", Some("final_answer"), "last"),
            ("c", Some("final_answer"), "last"),
            ("d", None, "legacy"),
        ] {
            client.handle(json!({"method":"item/completed","params":{"item":{"id":id,"type":"agentMessage","phase":phase,"text":text}}})).await.expect("item");
        }
        assert_eq!(client.reply(), "first\n\nlast\n\nlegacy");
        let events = events.lock().expect("events");
        assert_eq!(events.len(), 4);
        assert!(
            matches!(&events[0], TerminalAgentEvent::OutputDelta{stream,..} if stream == "progress")
        );
    }

    #[tokio::test]
    async fn approvals_are_declined_and_unknown_requests_fail_explicitly() {
        let (local, remote) = tokio::io::duplex(8192);
        let mut client = client(local);
        let (reader, _writer) = tokio::io::split(remote);
        let mut reader = BufReader::new(reader);
        client
            .handle(json!({"id": "approval-1", "method": "item/commandExecution/requestApproval"}))
            .await
            .expect("decline approval");
        assert_eq!(
            read(&mut reader).await,
            json!({"id": "approval-1", "result": {"decision": "decline"}})
        );
        assert!(
            client
                .handle(json!({"id": 99, "method": "item/tool/requestUserInput"}))
                .await
                .is_err()
        );
        assert_eq!(read(&mut reader).await["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn oversized_frames_and_premature_eof_fail() {
        let (local, mut remote) = tokio::io::duplex(8192);
        let mut client = client(local);
        client.limit = 8;
        remote
            .write_all(b"0123456789\n")
            .await
            .expect("write oversized frame");
        assert!(
            client
                .receive()
                .await
                .unwrap_err()
                .to_string()
                .contains("output limit")
        );
        drop(remote);
        let (local, remote) = tokio::io::duplex(8192);
        drop(remote);
        assert!(
            client_from_stream_eof(local)
                .await
                .contains("closed stdout")
        );
    }

    async fn client_from_stream_eof(stream: DuplexStream) -> String {
        client(stream).receive().await.unwrap_err().to_string()
    }

    #[tokio::test]
    #[ignore = "requires authenticated SAVFOX_TEST_CODEX binary and model access"]
    async fn codex_real_two_turns() {
        let dir = tempfile::tempdir().expect("workspace");
        let spec = TerminalCommandSpec {
            program: std::env::var("SAVFOX_TEST_CODEX").expect("codex path"),
            args: [
                "app-server",
                "--listen",
                "stdio://",
                "-c",
                "sandbox_mode=\"read-only\"",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            cwd: dir.path().to_owned(),
            env: Default::default(),
            stdin: None,
            timeout: std::time::Duration::from_secs(90),
            max_output_bytes: 1024 * 1024,
        };
        let binding = dir.path().join("thread");
        for prompt in [
            "No tools. Remember the token APPLE342. Reply with only that token.",
            "No tools. Reply only with the token you were asked to remember.",
        ] {
            let values = crate::terminal_agent::TerminalTemplateValues {
                full_prompt: prompt.into(),
                prompt: prompt.into(),
                ..Default::default()
            };
            let mut telemetry = Telemetry::default();
            let output = run_controlled(
                spec.clone(),
                &binding,
                &values,
                true,
                None,
                None,
                &mut telemetry,
            )
            .await;
            assert!(output.exit_reason.is_success(), "{:?}", output.error);
            assert!(output.stdout.contains("APPLE342"), "unexpected reply");
            assert!(binding.exists());
            assert!(
                telemetry.usage.is_some_and(|usage| usage.total_tokens > 0),
                "no usage snapshot"
            );
        }
    }

    #[tokio::test]
    async fn successful_subprocess_exits_on_stdin_eof_before_returning() {
        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("graceful-exit");
        #[cfg(windows)]
        let (program, args) = {
            let script = dir.path().join("fake-app-server.ps1");
            tokio::fs::write(&script, r#"
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $request = $line | ConvertFrom-Json
    switch ($request.method) {
        'initialize' { [Console]::Out.WriteLine('{"id":1,"result":{}}') }
        'thread/start' { [Console]::Out.WriteLine('{"id":2,"result":{"thread":{"id":"thread-1"}}}') }
        'turn/start' {
            [Console]::Out.WriteLine('{"id":3,"result":{"turn":{"id":"turn-1"}}}')
            [Console]::Out.WriteLine('{"method":"item/completed","params":{"threadId":"thread-1","item":{"type":"agentMessage","id":"item-1","text":"hello"}}}')
            [Console]::Out.WriteLine('{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"status":"completed"}}}')
        }
    }
    [Console]::Out.Flush()
}
[IO.File]::WriteAllText($env:EXIT_MARKER, 'finished')
"#).await.expect("write fake server");
            (
                "powershell",
                vec![
                    "-NoProfile".to_owned(),
                    "-File".to_owned(),
                    script.to_string_lossy().into_owned(),
                ],
            )
        };
        #[cfg(not(windows))]
        let (program, args) = ("sh", vec!["-c".to_owned(), r#"
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"thread/start"'*) printf '%s\n' '{"id":2,"result":{"thread":{"id":"thread-1"}}}' ;;
        *'"method":"turn/start"'*)
            printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-1"}}}'
            printf '%s\n' '{"method":"item/completed","params":{"threadId":"thread-1","item":{"type":"agentMessage","id":"item-1","text":"hello"}}}'
            printf '%s\n' '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"status":"completed"}}}' ;;
    esac
done
printf finished > "$EXIT_MARKER"
"#.to_owned()]);
        let spec = TerminalCommandSpec {
            program: program.to_owned(),
            args,
            cwd: dir.path().to_owned(),
            env: BTreeMap::from([(
                "EXIT_MARKER".to_owned(),
                marker.to_string_lossy().into_owned(),
            )]),
            stdin: None,
            timeout: std::time::Duration::from_secs(10),
            max_output_bytes: 4096,
        };
        let result = run(
            spec,
            &dir.path().join("thread"),
            &crate::terminal_agent::TerminalTemplateValues::default(),
            true,
            None,
        )
        .await;
        assert_eq!(
            result.exit_reason,
            TerminalExitReason::Completed,
            "{:?}",
            result.error
        );
        assert_eq!(result.stdout, "hello");
        assert_eq!(
            tokio::fs::read_to_string(marker)
                .await
                .expect("graceful exit marker"),
            "finished"
        );
    }

    #[tokio::test]
    async fn subprocess_timeout_and_spawn_failure_are_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        #[cfg(windows)]
        let (program, args) = (
            "powershell",
            vec!["-NoProfile", "-Command", "Start-Sleep -Seconds 60"],
        );
        #[cfg(not(windows))]
        let (program, args) = ("sh", vec!["-c", "read first; read second"]);
        let mut spec = TerminalCommandSpec {
            program: program.to_owned(),
            args: args.into_iter().map(str::to_owned).collect(),
            cwd: dir.path().to_owned(),
            env: BTreeMap::new(),
            stdin: None,
            timeout: std::time::Duration::from_millis(50),
            max_output_bytes: 4096,
        };
        let values = crate::terminal_agent::TerminalTemplateValues::default();
        let result = run(
            spec.clone(),
            &dir.path().join("thread"),
            &values,
            true,
            None,
        )
        .await;
        assert_eq!(result.exit_reason, TerminalExitReason::Timeout);
        assert!(result.pid.is_some());
        assert!(!dir.path().join("thread").exists());
        spec.program = dir
            .path()
            .join("missing-codex-executable")
            .to_string_lossy()
            .into_owned();
        let result = run(spec, &dir.path().join("thread"), &values, true, None).await;
        assert_eq!(result.exit_reason, TerminalExitReason::SpawnError);
        assert!(result.pid.is_none());
    }
}
