//! One headless Antigravity CLI process per turn. Never resume the global latest conversation.
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, ensure};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::agent_terminal_delegate::{TerminalEventSink, write_atomic};
use crate::terminal_agent::{
    TerminalAgentEvent, TerminalCommandSpec, TerminalExitReason, TerminalSupervisorResult,
    TerminalTemplateValues,
};
use crate::terminal_protocol::{Telemetry, TurnControl, cancelled};

#[derive(Default)]
struct Stream {
    telemetry: Telemetry,
    id: Option<String>,
    reply: Option<String>,
}

impl Stream {
    fn accept(
        &mut self,
        frame: Value,
        expected: Option<&str>,
        sink: Option<&TerminalEventSink>,
    ) -> anyhow::Result<()> {
        ensure!(self.reply.is_none(), "unexpected data after agy result");
        match frame["event"].as_str() {
            Some("init") => {
                ensure!(self.id.is_none(), "duplicate agy init");
                let id = frame["conversation_id"]
                    .as_str()
                    .context("missing agy conversation ID")?;
                uuid::Uuid::parse_str(id).context("invalid agy conversation ID")?;
                ensure!(
                    expected.is_none_or(|saved| saved == id),
                    "agy resumed a different conversation"
                );
                self.id = Some(id.to_owned());
            }
            Some("step_update") => {
                let step = &frame["step_update"];
                self.check_id(step)?;
                if step["step_type"] == "tool" {
                    let name = match step["tool_name"].as_str() {
                        Some("run_command") => "Command",
                        Some(
                            "write_file"
                            | "write_to_file"
                            | "replace_file_content"
                            | "multi_replace_file_content",
                        ) => "File change",
                        Some("view_file") => "File read",
                        _ => "Tool",
                    };
                    let state = match step["state"].as_str() {
                        Some("ACTIVE") => "started",
                        Some("DONE") => "finished",
                        _ => "updated",
                    };
                    self.telemetry.status(format!("{name} · {state}"), sink);
                }
                if step["step_type"] == "agent_response"
                    && let Some(delta) = step["text_delta"].as_str()
                    && let Some(sink) = sink
                {
                    sink(TerminalAgentEvent::OutputDelta {
                        stream: "stdout".into(),
                        text: delta.to_owned(),
                    });
                }
            }
            Some("result") => {
                let result = &frame["result"];
                ensure!(
                    result["status"] == "SUCCESS",
                    "agy failed: {}",
                    result["error"].as_str().unwrap_or("unsuccessful result")
                );
                self.check_id(result)?;
                self.telemetry.set_usage(&result["usage"], false);
                self.reply = Some(
                    result["response"]
                        .as_str()
                        .context("missing agy response")?
                        .to_owned(),
                );
            }
            _ => anyhow::bail!("unknown agy event"),
        }
        Ok(())
    }

    fn check_id(&self, value: &Value) -> anyhow::Result<()> {
        ensure!(
            self.id.is_some() && self.id.as_deref() == value["conversation_id"].as_str(),
            "missing or mismatched agy conversation"
        );
        Ok(())
    }
}

async fn drive(
    spec: &TerminalCommandSpec,
    binding: &Path,
    values: &TerminalTemplateValues,
    resume: bool,
    sink: Option<&TerminalEventSink>,
    output: &mut TerminalSupervisorResult,
    control: Option<&TurnControl>,
    telemetry: &mut Telemetry,
) -> anyhow::Result<()> {
    let saved = if resume {
        match tokio::fs::read_to_string(binding).await {
            Ok(id) => {
                uuid::Uuid::parse_str(&id).context("invalid saved agy conversation ID")?;
                Some(id)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        }
    } else {
        None
    };
    let mut cmd = Command::new(&spec.program);
    cmd.args([
        "--no-server",
        "--disable-slash-commands",
        "--output-format",
        "stream-json",
    ])
    .envs(&spec.env)
    .current_dir(&spec.cwd)
    .kill_on_drop(true)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let prompt = if let Some(id) = &saved {
        cmd.arg("--conversation").arg(id);
        format!("{}\n\n{}", values.prompt, values.attachment_manifest)
    } else {
        values.full_prompt.clone()
    };
    let mut child = cmd.spawn().context("failed to launch agy")?;
    output.pid = child.id();
    let mut stdin = child.stdin.take().context("agy stdin")?;
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .context("agy stdout")?
            .take(spec.max_output_bytes as u64 + 1),
    );
    let mut stderr = child
        .stderr
        .take()
        .context("agy stderr")?
        .take(spec.max_output_bytes as u64 + 1);
    let io = async {
        let write = async move {
            stdin.write_all(prompt.as_bytes()).await?;
            drop(stdin);
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            let mut stream = Stream::default();
            let mut line = Vec::new();
            let mut size = 0;
            loop {
                line.clear();
                let n = stdout.read_until(b'\n', &mut line).await?;
                if n == 0 {
                    break;
                }
                size += n;
                ensure!(size <= spec.max_output_bytes, "agy output limit exceeded");
                if !line.iter().all(u8::is_ascii_whitespace) {
                    stream.accept(
                        serde_json::from_slice(&line).context("invalid agy JSON")?,
                        saved.as_deref(),
                        sink,
                    )?;
                }
            }
            Ok::<_, anyhow::Error>(stream)
        };
        let errors = async {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            ensure!(
                bytes.len() <= spec.max_output_bytes,
                "agy stderr limit exceeded"
            );
            Ok::<_, anyhow::Error>(String::from_utf8_lossy(&bytes).into_owned())
        };
        tokio::try_join!(write, read, errors, async {
            child.wait().await.map_err(anyhow::Error::from)
        })
    };
    let outcome = tokio::select! {
        biased;
        _=cancelled(control)=>Ok(Err(anyhow::anyhow!("agy turn cancelled"))),
        result=tokio::time::timeout(spec.timeout,io)=>result,
    };
    let (_, stream, errors, status) = match outcome {
        Ok(Ok(value)) => value,
        err => {
            let _ = child.kill().await;
            if let Ok(Err(err)) = err {
                return Err(err);
            }
            output.exit_reason = TerminalExitReason::Timeout;
            anyhow::bail!("agy timed out");
        }
    };
    *telemetry = stream.telemetry;
    output.exit_code = status.code();
    output.stderr = errors;
    ensure!(
        status.success(),
        "agy exited with {status}: {}",
        output.stderr.trim()
    );
    output.stdout = stream.reply.context("agy exited without a result")?;
    let id = stream.id.context("missing agy init")?;
    if resume && saved.is_none() {
        write_atomic(binding, id.into_bytes()).await?;
    }
    let diagnostic = output.stderr.to_ascii_lowercase();
    ensure!(
        ![
            "denied",
            "not allowed",
            "permission required",
            "requires approval",
            "blocked",
            "permissions.allow",
            "requires permission"
        ]
        .iter()
        .any(|needle| diagnostic.contains(needle)),
        "agy tool permission denied; check the CLI permission settings"
    );
    output.exit_reason = TerminalExitReason::Completed;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn run(
    spec: TerminalCommandSpec,
    binding: &Path,
    values: &TerminalTemplateValues,
    resume: bool,
    sink: Option<TerminalEventSink>,
) -> TerminalSupervisorResult {
    run_controlled(
        spec,
        binding,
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
    binding: &Path,
    values: &TerminalTemplateValues,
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
        exit_reason: TerminalExitReason::IoError,
        error: None,
    };
    if let Err(err) = drive(
        &spec,
        binding,
        values,
        resume,
        sink.as_ref(),
        &mut result,
        control,
        telemetry,
    )
    .await
    {
        result.error = Some(format!("{err:#}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    const ID: &str = "c3b66b04-872b-4fbe-a3a4-058a026ef20a";

    #[test]
    fn agy_rejects_wrong_sessions_and_duplicate_results() {
        let mut stream = Stream::default();
        let init = json!({"event":"init","conversation_id":ID});
        assert!(stream.accept(init.clone(), Some("other"), None).is_err());
        stream.accept(init, None, None).expect("init");
        assert!(
            stream
                .accept(
                    json!({"event":"step_update","step_update":{"conversation_id":"other"}}),
                    None,
                    None
                )
                .is_err()
        );
        assert!(stream.accept(json!({"event":"result","result":{"status":"ERROR","error":"authentication required"}}),None,None).is_err());
        let result = json!({"event":"result","result":{"status":"SUCCESS","conversation_id":ID,"response":"done"}});
        stream.accept(result.clone(), None, None).expect("result");
        assert_eq!(stream.reply.as_deref(), Some("done"));
        assert!(stream.accept(result, None, None).is_err());
    }

    fn spec(program: String, cwd: &Path) -> TerminalCommandSpec {
        TerminalCommandSpec {
            program,
            cwd: cwd.to_owned(),
            args: vec![],
            stdin: None,
            env: Default::default(),
            timeout: Duration::from_secs(90),
            max_output_bytes: 1024 * 1024,
        }
    }

    #[tokio::test]
    async fn agy_process_checks_status_limits_and_bindings() {
        let dir = tempfile::tempdir().expect("workspace");
        let binding = dir.path().join("conversation");
        let values = TerminalTemplateValues {
            full_prompt: "fresh".into(),
            prompt: "resume".into(),
            ..Default::default()
        };
        let init = json!({"event":"init","conversation_id":ID});
        let result = json!({"event":"result","result":{"status":"SUCCESS","conversation_id":ID,"response":"done"}});
        #[cfg(windows)]
        let path = dir.path().join("fixture.cmd");
        #[cfg(unix)]
        let path = dir.path().join("fixture");
        for (complete, code, denied, success) in [
            (false, 0, false, false),
            (true, 2, false, false),
            (true, 0, true, false),
            (true, 0, false, true),
        ] {
            #[cfg(windows)]
            let script = format!(
                "@echo off\r\nset /p line=\r\necho {init}\r\n{}\r\n{}\r\nexit /b {code}\r\n",
                if complete {
                    format!("echo {result}")
                } else {
                    String::new()
                },
                if denied {
                    "echo permission denied 1>&2"
                } else {
                    ""
                }
            );
            #[cfg(unix)]
            let script = format!(
                "#!/bin/sh\ncat >/dev/null\necho '{init}'\n{}\n{}\nexit {code}\n",
                if complete {
                    format!("echo '{result}'")
                } else {
                    String::new()
                },
                if denied {
                    "echo permission denied >&2"
                } else {
                    ""
                }
            );
            std::fs::write(&path, script).expect("fixture");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                    .expect("mode");
            }
            let mut command = spec(path.to_string_lossy().into_owned(), dir.path());
            let output = run(command.clone(), &binding, &values, false, None).await;
            assert_eq!(
                output.exit_reason.is_success(),
                success,
                "{:?}",
                output.error
            );
            assert!(!binding.exists());
            command.max_output_bytes = 10;
            assert!(
                !run(command, &binding, &values, false, None)
                    .await
                    .exit_reason
                    .is_success()
            );
        }
        let spec = spec(path.to_string_lossy().into_owned(), dir.path());
        assert!(
            run(spec.clone(), &binding, &values, true, None)
                .await
                .exit_reason
                .is_success()
        );
        assert_eq!(std::fs::read_to_string(&binding).expect("binding"), ID);
        let other = uuid::Uuid::now_v7().to_string();
        std::fs::write(&binding, &other).expect("other");
        assert!(
            !run(spec, &binding, &values, true, None)
                .await
                .exit_reason
                .is_success()
        );
        assert_eq!(std::fs::read_to_string(&binding).expect("unchanged"), other);
    }

    #[tokio::test]
    #[ignore = "requires authenticated SAVFOX_TEST_AGY binary and model access"]
    async fn agy_real_two_turns() {
        let dir = tempfile::tempdir().expect("workspace");
        let spec = spec(
            std::env::var("SAVFOX_TEST_AGY").expect("agy path"),
            dir.path(),
        );
        let binding = dir.path().join("id");
        for prompt in [
            "No tools. Remember the token PEAR749. Reply with only that token.",
            "No tools. Return only the token I previously asked you to remember.",
        ] {
            let values = TerminalTemplateValues {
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
            assert!(output.stdout.contains("PEAR749"), "unexpected reply");
            assert!(binding.exists());
            assert!(
                telemetry.usage.is_some_and(|usage| usage.total_tokens > 0),
                "no usage snapshot"
            );
        }
    }
}
