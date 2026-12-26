use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::Context;
use pretty_assertions::assert_eq;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, CustomNotification, CustomRequest, Implementation,
    InitializeRequestParams, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    JsonRpcVersion2_0, ProtocolVersion, RequestId,
};
use savfox_mcp_server::SavfoxToolCallParam;
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub struct McpProcess {
    next_request_id: AtomicI64,
    /// Retain this child process until the client is dropped. The Tokio runtime
    /// will make a "best effort" to reap the process after it exits, but it is
    /// not a guarantee. See the `kill_on_drop` documentation for details.
    #[allow(dead_code)]
    process: Child,
    stdin: ChildStdin,
    inbox: Inbox<BufReader<ChildStdout>>,
}

impl McpProcess {
    pub async fn new(savfox_home: &Path) -> anyhow::Result<Self> {
        Self::new_with_env(savfox_home, &[]).await
    }

    /// Creates a new MCP process, allowing tests to override or remove
    /// specific environment variables for the child process only.
    ///
    /// Pass a tuple of (key, Some(value)) to set/override, or (key, None) to
    /// remove a variable from the child's environment.
    pub async fn new_with_env(
        savfox_home: &Path,
        env_overrides: &[(&str, Option<&str>)],
    ) -> anyhow::Result<Self> {
        let program = savfox_utils::cargo_bin::cargo_bin("savfox-mcp-server")
            .context("should find binary for savfox-mcp-server")?;
        let mut cmd = Command::new(program);

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.env("SAVFOX_HOME", savfox_home);
        cmd.env("RUST_LOG", "debug");

        for (k, v) in env_overrides {
            match v {
                Some(val) => {
                    cmd.env(k, val);
                }
                None => {
                    cmd.env_remove(k);
                }
            }
        }

        let mut process = cmd
            .kill_on_drop(true)
            .spawn()
            .context("savfox-mcp-server proc should start")?;
        let stdin = process
            .stdin
            .take()
            .ok_or_else(|| anyhow::format_err!("mcp should have stdin fd"))?;
        let stdout = process
            .stdout
            .take()
            .ok_or_else(|| anyhow::format_err!("mcp should have stdout fd"))?;
        let stdout = BufReader::new(stdout);

        // Forward child's stderr to our stderr so failures are visible even
        // when stdout/stderr are captured by the test harness.
        if let Some(stderr) = process.stderr.take() {
            let mut stderr_reader = BufReader::new(stderr).lines();
            tokio::spawn(async move {
                while let Ok(Some(line)) = stderr_reader.next_line().await {
                    eprintln!("[mcp stderr] {line}");
                }
            });
        }
        Ok(Self {
            next_request_id: AtomicI64::new(0),
            process,
            stdin,
            inbox: Inbox::new(stdout),
        })
    }

    /// Performs the initialization handshake with the MCP server.
    pub async fn initialize(&mut self) -> anyhow::Result<()> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);

        let capabilities = ClientCapabilities::builder().enable_elicitation().build();
        let client_info =
            Implementation::new("elicitation test", "0.0.0").with_title("Elicitation Test");
        let params = InitializeRequestParams::new(capabilities, client_info)
            .with_protocol_version(ProtocolVersion::V_2025_03_26);
        let params_value = serde_json::to_value(params)?;

        self.send_jsonrpc_message(JsonRpcMessage::Request(JsonRpcRequest {
            jsonrpc: JsonRpcVersion2_0,
            id: RequestId::Number(request_id),
            request: CustomRequest::new("initialize", Some(params_value)),
        }))
        .await?;

        let initialized = self
            .read_stream_until_response_message(RequestId::Number(request_id))
            .await?;
        let os_info = os_info::get();
        let build_version = env!("CARGO_PKG_VERSION");
        let originator = savfox_core::default_client::originator().value;
        let user_agent = format!(
            "{originator}/{build_version} ({} {}; {}) {} (elicitation test; 0.0.0)",
            os_info.os_type(),
            os_info.version(),
            os_info.architecture().unwrap_or("unknown"),
            savfox_core::terminal::user_agent()
        );
        let JsonRpcResponse {
            jsonrpc,
            id,
            result,
        } = initialized;
        assert_eq!(jsonrpc, JsonRpcVersion2_0);
        assert_eq!(id, RequestId::Number(request_id));
        assert_eq!(
            result,
            json!({
                "capabilities": {
                    "tools": {
                        "listChanged": true
                    },
                },
                "serverInfo": {
                    "name": "savfox-mcp-server",
                    "title": "Savfox",
                    "version": build_version,
                    "user_agent": user_agent
                },
                "protocolVersion": ProtocolVersion::V_2025_03_26
            })
        );

        // Send notifications/initialized to ack the response.
        self.send_jsonrpc_message(JsonRpcMessage::Notification(JsonRpcNotification {
            jsonrpc: JsonRpcVersion2_0,
            notification: CustomNotification::new("notifications/initialized", None),
        }))
        .await?;

        Ok(())
    }

    /// Returns the id used to make the request so it can be used when
    /// correlating notifications.
    pub async fn send_savfox_tool_call(
        &mut self,
        params: SavfoxToolCallParam,
    ) -> anyhow::Result<i64> {
        let savfox_tool_call_params = CallToolRequestParams::new("savfox").with_arguments(
            match serde_json::to_value(params)? {
                serde_json::Value::Object(map) => map,
                _ => unreachable!("params serialize to object"),
            },
        );
        self.send_request(
            "tools/call",
            Some(serde_json::to_value(savfox_tool_call_params)?),
        )
        .await
    }

    pub async fn send_ping(&mut self) -> anyhow::Result<RequestId> {
        self.send_request("ping", Some(json!({})))
            .await
            .map(RequestId::Number)
    }

    async fn send_request(
        &mut self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<i64> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);

        let message = JsonRpcMessage::Request(JsonRpcRequest {
            jsonrpc: JsonRpcVersion2_0,
            id: RequestId::Number(request_id),
            request: CustomRequest::new(method, params),
        });
        self.send_jsonrpc_message(message).await?;
        Ok(request_id)
    }

    pub async fn send_response(
        &mut self,
        id: RequestId,
        result: serde_json::Value,
    ) -> anyhow::Result<()> {
        self.send_jsonrpc_message(JsonRpcMessage::Response(JsonRpcResponse {
            jsonrpc: JsonRpcVersion2_0,
            id,
            result,
        }))
        .await
    }

    async fn send_jsonrpc_message(
        &mut self,
        message: JsonRpcMessage<CustomRequest, serde_json::Value, CustomNotification>,
    ) -> anyhow::Result<()> {
        eprintln!("writing message to stdin: {message:?}");
        let payload = serde_json::to_string(&message)?;
        self.stdin.write_all(payload.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        Ok(())
    }

    pub async fn read_stream_until_request_message(
        &mut self,
    ) -> anyhow::Result<JsonRpcRequest<CustomRequest>> {
        let JsonRpcMessage::Request(request) = self
            .inbox
            .take(|msg| matches!(msg, JsonRpcMessage::Request(_)))
            .await?
        else {
            unreachable!()
        };
        Ok(request)
    }

    pub async fn read_stream_until_response_message(
        &mut self,
        request_id: RequestId,
    ) -> anyhow::Result<JsonRpcResponse<serde_json::Value>> {
        self.inbox.response(request_id).await
    }

    pub async fn read_stream_until_legacy_task_complete_notification(
        &mut self,
    ) -> anyhow::Result<JsonRpcNotification<CustomNotification>> {
        let msg = self.inbox.take(|msg| matches!(msg,
            JsonRpcMessage::Notification(n) if n.notification.method == "savfox/event"
                && n.notification.params.as_ref().and_then(|p| p.pointer("/msg/type")).and_then(|v| v.as_str()) == Some("task_complete")
        )).await?;
        let JsonRpcMessage::Notification(notification) = msg else {
            unreachable!()
        };
        Ok(notification)
    }
}

type Message = JsonRpcMessage<CustomRequest, serde_json::Value, CustomNotification>;

// An outer timeout can cancel a wait mid-frame. Keep that partial frame
// across waits, separately from complete messages owned by another waiter.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING_MESSAGES: usize = 1024;

struct Inbox<R> {
    input: R,
    frame: Vec<u8>,
    pending: VecDeque<Message>,
}

impl<R: AsyncBufRead + Unpin> Inbox<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            frame: Vec::new(),
            pending: VecDeque::new(),
        }
    }

    async fn take(&mut self, matches: impl Fn(&Message) -> bool) -> anyhow::Result<Message> {
        if let Some(i) = self.pending.iter().position(&matches) {
            return self.pending.remove(i).context("missing buffered message");
        }
        loop {
            // read_until appends to the retained buffer even on cancellation.
            // Count the delimiter and use one extra byte to detect overflow
            // while an unterminated producer is still holding stdout open.
            let remaining = MAX_FRAME_BYTES + 1 - self.frame.len();
            (&mut self.input)
                .take(remaining as u64)
                .read_until(b'\n', &mut self.frame)
                .await?;
            anyhow::ensure!(
                self.frame.len() <= MAX_FRAME_BYTES,
                "MCP test frame exceeded {MAX_FRAME_BYTES} bytes"
            );
            anyhow::ensure!(
                !self.frame.is_empty(),
                "MCP stdout closed while awaiting message"
            );
            let parsed = serde_json::from_slice(&self.frame);
            self.frame.clear();
            let msg: Message = parsed?;
            if let JsonRpcMessage::Error(error) = &msg
                && error.id.is_none()
            {
                anyhow::bail!("uncorrelated MCP error: {:?}", error.error);
            }
            if matches(&msg) {
                return Ok(msg);
            }
            anyhow::ensure!(
                self.pending.len() < MAX_PENDING_MESSAGES,
                "MCP test inbox exceeded {MAX_PENDING_MESSAGES} unmatched messages"
            );
            self.pending.push_back(msg);
        }
    }

    async fn response(
        &mut self,
        id: RequestId,
    ) -> anyhow::Result<JsonRpcResponse<serde_json::Value>> {
        let message = self
            .take(|msg| match msg {
                JsonRpcMessage::Response(r) => r.id == id,
                JsonRpcMessage::Error(e) => e.id.as_ref() == Some(&id),
                _ => false,
            })
            .await?;
        match message {
            JsonRpcMessage::Response(response) => Ok(response),
            JsonRpcMessage::Error(error) => {
                anyhow::bail!("MCP request {id:?} failed: {:?}", error.error)
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn responses_preserve_interleaved_requests_notifications_and_errors() {
    let input =
        br#"{"jsonrpc":"2.0","method":"savfox/event","params":{"msg":{"type":"task_complete"}}}
{"jsonrpc":"2.0","id":7,"method":"elicitation/create","params":{}}
{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"bad input"}}
{"jsonrpc":"2.0","id":3,"result":{"queued":true}}
{"jsonrpc":"2.0","id":1,"result":{}}
"#;
    let mut inbox = Inbox::new(&input[..]);
    inbox
        .response(RequestId::Number(1))
        .await
        .expect("first response");
    let error = inbox
        .response(RequestId::Number(2))
        .await
        .expect_err("matching error must fail");
    assert!(error.to_string().contains("bad input"));
    assert_eq!(
        inbox
            .response(RequestId::Number(3))
            .await
            .expect("buffered response")
            .result,
        json!({"queued":true})
    );
    assert!(matches!(
        inbox.take(|_| true).await.expect("buffered notification"),
        JsonRpcMessage::Notification(_)
    ));
    assert!(matches!(
        inbox.take(|_| true).await.expect("buffered request"),
        JsonRpcMessage::Request(_)
    ));
    assert!(inbox.pending.is_empty());
}

#[tokio::test]
async fn cancellation_preserves_partial_frames() -> anyhow::Result<()> {
    let (mut writer, reader) = tokio::io::duplex(256);
    let mut inbox = Inbox::new(BufReader::new(reader));
    writer.write_all(br#"{"jsonrpc":"2.0","id":1,"res"#).await?;
    tokio::select! {
        biased;
        result = inbox.response(RequestId::Number(1)) => anyhow::bail!("incomplete frame returned {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    writer.write_all(b"ult\":true}\n").await?;
    drop(writer);
    assert_eq!(
        inbox.response(RequestId::Number(1)).await?.result,
        json!(true)
    );
    let eof = inbox.response(RequestId::Number(2)).await.expect_err("EOF");
    assert!(eof.to_string().contains("stdout closed"));
    Ok(())
}

#[tokio::test]
async fn unmatched_traffic_is_bounded() {
    let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"progress\"}\n";
    let input = line.repeat(MAX_PENDING_MESSAGES + 1);
    let mut inbox = Inbox::new(&input[..]);
    let error = inbox
        .response(RequestId::Number(1))
        .await
        .expect_err("queue must stop growing");
    assert!(error.to_string().contains("unmatched messages"));
    assert_eq!(inbox.pending.len(), MAX_PENDING_MESSAGES);
}

#[tokio::test]
async fn oversized_unterminated_frame_fails_before_eof() -> anyhow::Result<()> {
    let (mut writer, reader) = tokio::io::duplex(MAX_FRAME_BYTES + 1);
    let mut inbox = Inbox::new(BufReader::new(reader));
    writer.write_all(&vec![b' '; MAX_FRAME_BYTES + 1]).await?;
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), inbox.take(|_| true))
        .await?
        .expect_err("oversized frame");
    assert!(error.to_string().contains("frame exceeded"));
    assert_eq!(inbox.frame.len(), MAX_FRAME_BYTES + 1);
    Ok(())
}
