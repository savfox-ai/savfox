//! Connection manager for Model Context Protocol (MCP) servers.
//!
//! The [`McpConnectionManager`] owns one [`savfox_mcp_client::RmcpClient`] per
//! configured server (keyed by the *server name*). It offers convenience
//! helpers to query the available tools across *all* servers and returns them
//! in a single aggregated map using the fully-qualified tool name
//! `"<server><MCP_TOOL_NAME_DELIMITER><tool>"` as the key.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures::future::{BoxFuture, FutureExt, Shared};
use rmcp::model::{
    ClientCapabilities, Implementation, InitializeRequestParams, ListResourceTemplatesResult,
    ListResourcesResult, PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams,
    ReadResourceResult, RequestId, Resource, ResourceTemplate, Tool,
};
use savfox_mcp_client::{
    ElicitationResponse, OAuthCredentialsStoreMode, PendingClient, RmcpClient, SendElicitation,
};
use savfox_protocol::approvals::ElicitationRequestEvent;
use savfox_protocol::mcp::{CallToolResult, RequestId as ProtocolRequestId};
use savfox_protocol::protocol::{
    Event, EventMsg, McpStartupCompleteEvent, McpStartupFailure, McpStartupStatus,
    McpStartupUpdateEvent, SandboxPolicy,
};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, instrument, warn};

use crate::async_utils::{CancelErr, OrCancelExt};
use crate::config::types::{McpServerConfig, McpServerTransportConfig};
use crate::mcp::SAVFOX_APPS_MCP_SERVER_NAME;
use crate::mcp::auth::McpAuthStatusEntry;
use crate::savfox::INITIAL_SUBMIT_ID;

/// Delimiter used to separate the server name from the tool name in a fully
/// qualified tool name.
///
/// OpenAI requires tool names to conform to `^[a-zA-Z0-9_-]+$`, so we must
/// choose a delimiter from this character set.
const MCP_TOOL_NAME_DELIMITER: &str = "__";
const MAX_TOOL_NAME_LENGTH: usize = 64;

/// Default timeout for initializing MCP server & initially listing tools.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for individual tool calls.
const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(60);

/// The Responses API requires tool names to match `^[a-zA-Z0-9_-]+$`.
/// MCP server/tool names are user-controlled, so sanitize the fully-qualified
/// name we expose to the model by replacing any disallowed character with `_`.
fn sanitize_responses_api_tool_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            sanitized.push(c);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        "_".to_owned()
    } else {
        sanitized
    }
}

fn sha1_hex(s: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(s.as_bytes());
    let sha1 = hasher.finalize();
    sha1.iter().map(|b| format!("{b:02x}")).collect::<String>()
}

fn qualify_tools<I>(tools: I) -> HashMap<String, ToolInfo>
where
    I: IntoIterator<Item = ToolInfo>,
{
    let mut used_names = HashSet::new();
    let mut seen_raw_names = HashSet::new();
    let mut qualified_tools = HashMap::new();
    for tool in tools {
        let qualified_name_raw = format!(
            "mcp{}{}{}{}",
            MCP_TOOL_NAME_DELIMITER, tool.server_name, MCP_TOOL_NAME_DELIMITER, tool.tool_name
        );
        if !seen_raw_names.insert(qualified_name_raw.clone()) {
            warn!("skipping duplicated tool {}", qualified_name_raw);
            continue;
        }

        // Start from a "pretty" name (sanitized), then deterministically disambiguate on
        // collisions by appending a hash of the *raw* (unsanitized) qualified name. This
        // ensures tools like `foo.bar` and `foo_bar` don't collapse to the same key.
        let mut qualified_name = sanitize_responses_api_tool_name(&qualified_name_raw);

        // Enforce length constraints early; use the raw name for the hash input so the
        // output remains stable even when sanitization changes.
        if qualified_name.len() > MAX_TOOL_NAME_LENGTH {
            let sha1_str = sha1_hex(&qualified_name_raw);
            let prefix_len = MAX_TOOL_NAME_LENGTH - sha1_str.len();
            qualified_name = format!("{}{}", &qualified_name[..prefix_len], sha1_str);
        }

        if used_names.contains(&qualified_name) {
            warn!("skipping duplicated tool {}", qualified_name);
            continue;
        }

        used_names.insert(qualified_name.clone());
        qualified_tools.insert(qualified_name, tool);
    }

    qualified_tools
}

#[derive(Clone)]
pub(crate) struct ToolInfo {
    pub(crate) server_name: String,
    pub(crate) tool_name: String,
    pub(crate) tool: Tool,
    pub(crate) connector_id: Option<String>,
    pub(crate) connector_name: Option<String>,
}

type ResponderMap = HashMap<(String, RequestId), oneshot::Sender<ElicitationResponse>>;

#[derive(Clone, Default)]
struct ElicitationRequestManager {
    requests: Arc<Mutex<ResponderMap>>,
}

impl ElicitationRequestManager {
    async fn resolve(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> Result<()> {
        self.requests
            .lock()
            .await
            .remove(&(server_name, id))
            .ok_or_else(|| anyhow!("elicitation request not found"))?
            .send(response)
            .map_err(|e| anyhow!("failed to send elicitation response: {e:?}"))
    }

    fn make_sender(
        &self,
        server_name: String,
        tx_event: crate::event_queue::EventSender,
    ) -> SendElicitation {
        let elicitation_requests = self.requests.clone();
        Box::new(move |id, elicitation| {
            let elicitation_requests = elicitation_requests.clone();
            let tx_event = tx_event.clone();
            let server_name = server_name.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                {
                    let mut lock = elicitation_requests.lock().await;
                    lock.insert((server_name.clone(), id.clone()), tx);
                }
                let _ = tx_event
                    .send(Event {
                        id: "mcp_elicitation_request".to_owned(),
                        msg: EventMsg::ElicitationRequest(ElicitationRequestEvent {
                            server_name,
                            id: match id.clone() {
                                rmcp::model::NumberOrString::String(value) => {
                                    ProtocolRequestId::String(value.to_string())
                                }
                                rmcp::model::NumberOrString::Number(value) => {
                                    ProtocolRequestId::Integer(value)
                                }
                            },
                            message: match &elicitation {
                                rmcp::model::ElicitRequestParams::FormElicitationParams {
                                    message,
                                    ..
                                } => message.clone(),
                                rmcp::model::ElicitRequestParams::UrlElicitationParams {
                                    message,
                                    ..
                                } => message.clone(),
                                _ => "MCP server requested unsupported elicitation".to_owned(),
                            },
                        }),
                    })
                    .await;
                rx.await
                    .context("elicitation request channel closed unexpectedly")
            }
            .boxed()
        })
    }
}

#[derive(Clone)]
struct ManagedClient {
    client: Arc<RmcpClient>,
    tools: Vec<ToolInfo>,
    tool_filter: ToolFilter,
    tool_timeout: Option<Duration>,
    server_supports_sandbox_state_capability: bool,
}

impl ManagedClient {
    /// Returns once the server has ack'd the sandbox state update.
    async fn notify_sandbox_state_change(&self, sandbox_state: &SandboxState) -> Result<()> {
        if !self.server_supports_sandbox_state_capability {
            return Ok(());
        }

        let _response = self
            .client
            .send_custom_request(
                MCP_SANDBOX_STATE_METHOD,
                Some(serde_json::to_value(sandbox_state)?),
            )
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
struct AsyncManagedClient {
    restart: Option<Arc<dyn Fn() -> AsyncManagedClient + Send + Sync>>,
    cancel: CancellationToken,
    failures: u32,
    client: Shared<BoxFuture<'static, Result<ManagedClient, StartupOutcomeError>>>,
}

impl AsyncManagedClient {
    fn new(
        server_name: String,
        config: McpServerConfig,
        store_mode: OAuthCredentialsStoreMode,
        cancel_token: CancellationToken,
        tx_event: crate::event_queue::EventSender,
        elicitation_requests: ElicitationRequestManager,
    ) -> Self {
        let cancel = cancel_token.clone();
        let restart = if matches!(
            config.transport,
            McpServerTransportConfig::StreamableHttp { .. }
        ) {
            let name = server_name.clone();
            let config = config.clone();
            let token = cancel_token.clone();
            let tx = tx_event.clone();
            let requests = elicitation_requests.clone();
            Some(Arc::new(move || {
                Self::new(
                    name.clone(),
                    config.clone(),
                    store_mode,
                    token.clone(),
                    tx.clone(),
                    requests.clone(),
                )
            }) as Arc<dyn Fn() -> Self + Send + Sync>)
        } else {
            None
        };
        let tool_filter = ToolFilter::from_config(&config);
        let fut = async move {
            if let Err(error) = validate_mcp_server_name(&server_name) {
                return Err(error.into());
            }

            let started = tokio::time::Instant::now();
            let client = make_rmcp_client(&server_name, config.transport, store_mode).await;
            debug!(
                server = %server_name,
                phase = "transport",
                elapsed_ms = started.elapsed().as_millis(),
                success = client.is_ok(),
                "MCP startup phase finished"
            );
            let client = client?;
            match start_server_task(
                server_name,
                client,
                config
                    .startup_timeout_sec
                    .unwrap_or(DEFAULT_STARTUP_TIMEOUT),
                config.tool_timeout_sec.unwrap_or(DEFAULT_TOOL_TIMEOUT),
                tool_filter,
                tx_event,
                elicitation_requests,
            )
            .or_cancel(&cancel_token)
            .await
            {
                Ok(result) => result,
                Err(CancelErr::Cancelled) => Err(StartupOutcomeError::Cancelled),
            }
        };
        Self {
            cancel,
            restart,
            failures: 0,
            client: fut.boxed().shared(),
        }
    }

    // Replace only the failed generation under the manager lock. Every reader
    // then awaits the same fresh handshake, including all discovery pages.
    fn retry_http_startup(&mut self, sandbox: &SandboxState) -> bool {
        let Some(restart) = &self.restart else {
            return false;
        };
        let Some(Err(StartupOutcomeError::Failed {
            retry: Some(retry), ..
        })) = self.client.peek()
        else {
            return false;
        };
        if self.cancel.is_cancelled() || !retry.due(self.failures) {
            return false;
        }
        let mut next = restart();
        next.failures = self.failures.saturating_add(1);
        let fresh = next.client;
        let sandbox = sandbox.clone();
        let cancel = next.cancel.clone();
        next.client = async move {
            let managed = fresh.await?;
            if cancel.is_cancelled() {
                return Err(StartupOutcomeError::Cancelled);
            }
            if let Err(error) = managed.notify_sandbox_state_change(&sandbox).await {
                warn!("Failed to send sandbox state after MCP recovery: {error:#}");
            }
            Ok(managed)
        }
        .boxed()
        .shared();
        *self = next;
        true
    }

    async fn client(&self) -> Result<ManagedClient, StartupOutcomeError> {
        self.client.clone().await
    }

    async fn notify_sandbox_state_change(&self, sandbox_state: &SandboxState) -> Result<()> {
        let managed = self.client().await?;
        managed.notify_sandbox_state_change(sandbox_state).await
    }
}

pub const MCP_SANDBOX_STATE_CAPABILITY: &str = "savfox/sandbox-state";

/// Custom MCP request to push sandbox state updates.
/// When used, the `params` field of the notification is [`SandboxState`].
pub const MCP_SANDBOX_STATE_METHOD: &str = "savfox/sandbox-state/update";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxState {
    pub sandbox_policy: SandboxPolicy,
    pub savfox_linux_sandbox_exe: Option<PathBuf>,
    pub sandbox_cwd: PathBuf,
}

/// A thin wrapper around a set of running [`RmcpClient`] instances.
#[derive(Default)]
pub(crate) struct McpConnectionManager {
    clients: HashMap<String, AsyncManagedClient>,
    elicitation_requests: ElicitationRequestManager,
}

impl McpConnectionManager {
    pub(crate) fn retry_http_startups(&mut self, sandbox: &SandboxState) {
        for client in self.clients.values_mut() {
            if client.retry_http_startup(sandbox) {
                // Start polling outside this synchronous critical section.
                tokio::spawn(client.client.clone());
            }
        }
    }

    pub async fn initialize(
        &mut self,
        mcp_servers: &HashMap<String, McpServerConfig>,
        store_mode: OAuthCredentialsStoreMode,
        auth_entries: HashMap<String, McpAuthStatusEntry>,
        tx_event: crate::event_queue::EventSender,
        cancel_token: CancellationToken,
        initial_sandbox_state: SandboxState,
    ) {
        if cancel_token.is_cancelled() {
            return;
        }
        let mut clients = HashMap::new();
        let mut join_set = JoinSet::new();
        let elicitation_requests = ElicitationRequestManager::default();
        let mcp_servers = mcp_servers.clone();
        for (server_name, cfg) in mcp_servers.into_iter().filter(|(_, cfg)| cfg.enabled) {
            let cancel_token = cancel_token.child_token();
            let _ = emit_update(
                &tx_event,
                McpStartupUpdateEvent {
                    server: server_name.clone(),
                    status: McpStartupStatus::Starting,
                },
            )
            .await;
            let async_managed_client = AsyncManagedClient::new(
                server_name.clone(),
                cfg,
                store_mode,
                cancel_token.clone(),
                tx_event.clone(),
                elicitation_requests.clone(),
            );
            clients.insert(server_name.clone(), async_managed_client.clone());
            let tx_event = tx_event.clone();
            let auth_entry = auth_entries.get(&server_name).cloned();
            let sandbox_state = initial_sandbox_state.clone();
            join_set.spawn(async move {
                let outcome = async_managed_client.client().await;
                if cancel_token.is_cancelled() {
                    return (server_name, Err(StartupOutcomeError::Cancelled));
                }
                let status = match &outcome {
                    Ok(_) => {
                        // Send sandbox state notification immediately after Ready
                        if let Err(e) = async_managed_client
                            .notify_sandbox_state_change(&sandbox_state)
                            .await
                        {
                            warn!(
                                "Failed to notify sandbox state to MCP server {server_name}: {e:#}",
                            );
                        }
                        McpStartupStatus::Ready
                    }
                    Err(error) => {
                        let error_str = mcp_init_error_display(
                            server_name.as_str(),
                            auth_entry.as_ref(),
                            error,
                        );
                        McpStartupStatus::Failed { error: error_str }
                    }
                };

                let _ = emit_update(
                    &tx_event,
                    McpStartupUpdateEvent {
                        server: server_name.clone(),
                        status,
                    },
                )
                .await;

                (server_name, outcome)
            });
        }
        self.clients = clients;
        self.elicitation_requests = elicitation_requests.clone();
        tokio::spawn(async move {
            let outcomes = join_set.join_all().await;
            let mut summary = McpStartupCompleteEvent::default();
            for (server_name, outcome) in outcomes {
                match outcome {
                    Ok(_) => summary.ready.push(server_name),
                    Err(StartupOutcomeError::Cancelled) => summary.cancelled.push(server_name),
                    Err(StartupOutcomeError::Failed { error, .. }) => {
                        summary.failed.push(McpStartupFailure {
                            server: server_name,
                            error,
                        })
                    }
                }
            }
            let _ = tx_event
                .send(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::McpStartupComplete(summary),
                })
                .await;
        });
    }

    async fn client_by_name(&self, name: &str) -> Result<ManagedClient> {
        self.clients
            .get(name)
            .ok_or_else(|| anyhow!("unknown MCP server '{name}'"))?
            .client()
            .await
            .context("failed to get client")
    }

    pub async fn resolve_elicitation(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> Result<()> {
        self.elicitation_requests
            .resolve(server_name, id, response)
            .await
    }

    pub(crate) async fn wait_for_server_ready(&self, server_name: &str, timeout: Duration) -> bool {
        let Some(async_managed_client) = self.clients.get(server_name) else {
            return false;
        };

        match tokio::time::timeout(timeout, async_managed_client.client()).await {
            Ok(Ok(_)) => true,
            Ok(Err(_)) | Err(_) => false,
        }
    }

    /// Returns a single map that contains all tools. Each key is the
    /// fully-qualified name for the tool.
    #[instrument(level = "trace", skip_all)]
    pub async fn list_all_tools(&self) -> HashMap<String, ToolInfo> {
        let mut tools = HashMap::new();
        for (server_name, managed_client) in &self.clients {
            let client = if server_name == SAVFOX_APPS_MCP_SERVER_NAME {
                // Avoid blocking on savfox_apps_mcp startup; use tools only when ready.
                match managed_client.client.clone().now_or_never() {
                    Some(Ok(client)) => Some(client),
                    _ => None,
                }
            } else {
                managed_client.client().await.ok()
            };
            if let Some(client) = client {
                tools.extend(qualify_tools(filter_tools(
                    client.tools,
                    client.tool_filter,
                )));
            }
        }
        tools
    }

    /// Returns a single map that contains all resources. Each key is the
    /// server name and the value is a vector of resources.
    pub async fn list_all_resources(&self) -> HashMap<String, Vec<Resource>> {
        let mut join_set = JoinSet::new();

        for (server_name, client) in &self.clients {
            let server_name = server_name.clone();
            let client = client.clone();
            join_set.spawn(async move {
                let result = async {
                    let managed = client.client().await?;
                    collect_pages(
                        "resources/list",
                        managed.tool_timeout,
                        |params, remaining| managed.client.list_resources(params, remaining),
                        |page| (page.resources, page.next_cursor),
                    )
                    .await
                }
                .await;
                (server_name, result)
            });
        }

        let mut aggregated: HashMap<String, Vec<Resource>> = HashMap::new();

        while let Some(join_res) = join_set.join_next().await {
            match join_res {
                Ok((server_name, Ok(resources))) => {
                    aggregated.insert(server_name, resources);
                }
                Ok((server_name, Err(err))) => {
                    warn!("Failed to list resources for MCP server '{server_name}': {err:#}");
                }
                Err(err) => {
                    warn!("Task panic when listing resources for MCP server: {err:#}");
                }
            }
        }

        aggregated
    }

    /// Returns a single map that contains all resource templates. Each key is the
    /// server name and the value is a vector of resource templates.
    pub async fn list_all_resource_templates(&self) -> HashMap<String, Vec<ResourceTemplate>> {
        let mut join_set = JoinSet::new();

        for (server_name, client) in &self.clients {
            let server_name = server_name.clone();
            let client = client.clone();
            join_set.spawn(async move {
                let result = async {
                    let managed = client.client().await?;
                    collect_pages(
                        "resources/templates/list",
                        managed.tool_timeout,
                        |params, remaining| {
                            managed.client.list_resource_templates(params, remaining)
                        },
                        |page| (page.resource_templates, page.next_cursor),
                    )
                    .await
                }
                .await;
                (server_name, result)
            });
        }

        let mut aggregated: HashMap<String, Vec<ResourceTemplate>> = HashMap::new();

        while let Some(join_res) = join_set.join_next().await {
            match join_res {
                Ok((server_name, Ok(templates))) => {
                    aggregated.insert(server_name, templates);
                }
                Ok((server_name, Err(err))) => {
                    warn!(
                        "Failed to list resource templates for MCP server '{server_name}': {err:#}"
                    );
                }
                Err(err) => {
                    warn!("Task panic when listing resource templates for MCP server: {err:#}");
                }
            }
        }

        aggregated
    }

    /// Invoke the tool indicated by the (server, tool) pair.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<CallToolResult> {
        let client = self.client_by_name(server).await?;
        if !client.tool_filter.allows(tool) {
            return Err(anyhow!(
                "tool '{tool}' is disabled for MCP server '{server}'"
            ));
        }

        let result: rmcp::model::CallToolResult = client
            .client
            .call_tool(tool.to_owned(), arguments, client.tool_timeout)
            .await
            .with_context(|| format!("tool call failed for `{server}/{tool}`"))?;

        let content = result
            .content
            .into_iter()
            .map(|content| {
                serde_json::to_value(content)
                    .unwrap_or_else(|_| serde_json::Value::String("<content>".to_owned()))
            })
            .collect();

        Ok(CallToolResult {
            content,
            structured_content: result.structured_content,
            is_error: result.is_error,
            meta: result.meta.and_then(|meta| serde_json::to_value(meta).ok()),
        })
    }

    /// List resources from the specified server.
    pub async fn list_resources(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourcesResult> {
        let managed = self.client_by_name(server).await?;
        let timeout = managed.tool_timeout;

        managed
            .client
            .list_resources(params, timeout)
            .await
            .with_context(|| format!("resources/list failed for `{server}`"))
    }

    /// List resource templates from the specified server.
    pub async fn list_resource_templates(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourceTemplatesResult> {
        let managed = self.client_by_name(server).await?;
        let client = managed.client.clone();
        let timeout = managed.tool_timeout;

        client
            .list_resource_templates(params, timeout)
            .await
            .with_context(|| format!("resources/templates/list failed for `{server}`"))
    }

    /// Read a resource from the specified server.
    pub async fn read_resource(
        &self,
        server: &str,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult> {
        let managed = self.client_by_name(server).await?;
        let client = managed.client.clone();
        let timeout = managed.tool_timeout;
        let uri = params.uri.clone();

        client
            .read_resource(params, timeout)
            .await
            .with_context(|| format!("resources/read failed for `{server}` ({uri})"))
    }

    pub async fn parse_tool_name(&self, tool_name: &str) -> Option<(String, String)> {
        self.list_all_tools()
            .await
            .get(tool_name)
            .map(|tool| (tool.server_name.clone(), tool.tool_name.clone()))
    }

    pub async fn notify_sandbox_state_change(&self, sandbox_state: &SandboxState) -> Result<()> {
        let mut join_set = JoinSet::new();

        for async_managed_client in self.clients.values() {
            let sandbox_state = sandbox_state.clone();
            let async_managed_client = async_managed_client.clone();
            join_set.spawn(async move {
                async_managed_client
                    .notify_sandbox_state_change(&sandbox_state)
                    .await
            });
        }

        while let Some(join_res) = join_set.join_next().await {
            match join_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!("Failed to notify sandbox state change to MCP server: {err:#}");
                }
                Err(err) => {
                    warn!("Task panic when notifying sandbox state change to MCP server: {err:#}");
                }
            }
        }

        Ok(())
    }
}

async fn emit_update(
    tx_event: &crate::event_queue::EventSender,
    update: McpStartupUpdateEvent,
) -> Result<(), async_channel::SendError<Event>> {
    tx_event
        .send(Event {
            id: INITIAL_SUBMIT_ID.to_owned(),
            msg: EventMsg::McpStartupUpdate(update),
        })
        .await
}

/// A tool is allowed to be used if both are true:
/// 1. enabled is None (no allowlist is set) or the tool is explicitly enabled.
/// 2. The tool is not explicitly disabled.
#[derive(Default, Clone)]
pub(crate) struct ToolFilter {
    enabled: Option<HashSet<String>>,
    disabled: HashSet<String>,
}

impl ToolFilter {
    fn from_config(cfg: &McpServerConfig) -> Self {
        let enabled = cfg
            .enabled_tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect::<HashSet<_>>());
        let disabled = cfg
            .disabled_tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect::<HashSet<_>>())
            .unwrap_or_default();

        Self { enabled, disabled }
    }

    fn allows(&self, tool_name: &str) -> bool {
        if let Some(enabled) = &self.enabled
            && !enabled.contains(tool_name)
        {
            return false;
        }

        !self.disabled.contains(tool_name)
    }
}

fn filter_tools(tools: Vec<ToolInfo>, filter: ToolFilter) -> Vec<ToolInfo> {
    tools
        .into_iter()
        .filter(|tool| filter.allows(&tool.tool_name))
        .collect()
}

fn normalize_savfox_apps_tool_title(
    server_name: &str,
    connector_name: Option<&str>,
    value: &str,
) -> String {
    if server_name != SAVFOX_APPS_MCP_SERVER_NAME {
        return value.to_owned();
    }

    let Some(connector_name) = connector_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return value.to_owned();
    };

    let prefix = format!("{connector_name}_");
    if let Some(stripped) = value.strip_prefix(&prefix)
        && !stripped.is_empty()
    {
        return stripped.to_owned();
    }

    value.to_owned()
}

fn resolve_bearer_token(
    server_name: &str,
    bearer_token_env_var: Option<&str>,
) -> Result<Option<String>> {
    let Some(env_var) = bearer_token_env_var else {
        return Ok(None);
    };

    match env::var(env_var) {
        Ok(value) => {
            if value.is_empty() {
                Err(anyhow!(
                    "Environment variable {env_var} for MCP server '{server_name}' is empty"
                ))
            } else {
                Ok(Some(value))
            }
        }
        Err(env::VarError::NotPresent) => Err(anyhow!(
            "Environment variable {env_var} for MCP server '{server_name}' is not set"
        )),
        Err(env::VarError::NotUnicode(_)) => Err(anyhow!(
            "Environment variable {env_var} for MCP server '{server_name}' contains invalid Unicode"
        )),
    }
}

#[derive(Clone, Debug)]
struct HttpStartupRetry {
    failed_at: tokio::time::Instant,
    requested: Duration,
}

impl HttpStartupRetry {
    fn due(&self, failures: u32) -> bool {
        let local = if failures == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs((1u64 << failures.min(6)).min(60))
        };
        self.failed_at.elapsed() >= local.max(self.requested)
    }

    fn from_error(error: &anyhow::Error) -> Option<Self> {
        use rmcp::service::{ClientInitializeError, ServiceError};
        use rmcp::transport::streamable_http_client::StreamableHttpError;
        let transport = match error.downcast_ref::<ClientInitializeError>() {
            Some(ClientInitializeError::TransportError { error, .. }) => error,
            _ => match error.downcast_ref::<ServiceError>()? {
                ServiceError::TransportSend(error) => error,
                _ => return None,
            },
        };
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(transport.error.as_ref());
        while let Some(cause) = source {
            if let Some(error) = cause.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
                let (status, hint) = match error {
                    StreamableHttpError::HttpStatus(meta) => {
                        (meta.status, meta.retry_after.as_deref())
                    }
                    StreamableHttpError::Client(err) => (err.status()?.as_u16(), None),
                    _ => return None,
                };
                return Self::for_status(status, hint);
            }
            source = cause.source();
        }
        None
    }

    fn for_status(status: u16, hint: Option<&str>) -> Option<Self> {
        if !matches!(status, 408 | 429 | 500 | 502 | 503 | 504) {
            return None;
        }
        let mut headers = http::HeaderMap::new();
        if let Some(value) = hint.and_then(|s| s.parse().ok()) {
            headers.insert(http::header::RETRY_AFTER, value);
        }
        Some(Self {
            failed_at: tokio::time::Instant::now(),
            requested: savfox_http_client::retry_after(&headers).unwrap_or_default(),
        })
    }
}

#[derive(Debug, Clone, thiserror::Error)]
enum StartupOutcomeError {
    #[error("MCP startup cancelled")]
    Cancelled,
    // We can't store the original error here because anyhow::Error doesn't implement
    // `Clone`.
    #[error("MCP startup failed: {error}")]
    Failed {
        error: String,
        retry: Option<HttpStartupRetry>,
    },
}

impl From<anyhow::Error> for StartupOutcomeError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed {
            retry: HttpStartupRetry::from_error(&error),
            error: error.to_string(),
        }
    }
}

async fn start_server_task(
    server_name: String,
    client: PendingClient,
    startup_timeout: Duration,
    tool_timeout: Duration,
    tool_filter: ToolFilter,
    tx_event: crate::event_queue::EventSender,
    elicitation_requests: ElicitationRequestManager,
) -> Result<ManagedClient, StartupOutcomeError> {
    let params = {
        // https://modelcontextprotocol.io/specification/2025-06-18/client/elicitation#capabilities
        // indicates this should be an empty object.
        let caps = ClientCapabilities::builder().enable_elicitation().build();
        let client_info = Implementation::new("savfox-mcp-client", env!("CARGO_PKG_VERSION"))
            .with_title("Savfox");
        InitializeRequestParams::new(caps, client_info)
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
    };

    let send_elicitation = elicitation_requests.make_sender(server_name.clone(), tx_event);

    let ((client, initialize_result), tools) = initialize_and_discover(
        &server_name,
        startup_timeout,
        async move {
            let (client, info) = client.initialize(params, None, send_elicitation).await?;
            Ok((Arc::new(client), info))
        },
        |(client, _), params, remaining| {
            let client = Arc::clone(client);
            async move {
                client
                    .list_tools_with_connector_ids(params, remaining)
                    .await
            }
        },
    )
    .await?;

    let server_supports_sandbox_state_capability = initialize_result
        .capabilities
        .experimental
        .as_ref()
        .and_then(|exp| exp.get(MCP_SANDBOX_STATE_CAPABILITY))
        .is_some();

    let managed = ManagedClient {
        client,
        tools,
        tool_timeout: Some(tool_timeout),
        tool_filter,
        server_supports_sandbox_state_capability,
    };

    Ok(managed)
}

async fn initialize_and_discover<T, F>(
    server_name: &str,
    timeout: Duration,
    initialize: impl Future<Output = Result<T>>,
    mut list_page: impl FnMut(&T, Option<PaginatedRequestParams>, Option<Duration>) -> F,
) -> Result<(T, Vec<ToolInfo>)>
where
    F: Future<Output = Result<savfox_mcp_client::ListToolsWithConnectorIdResult>>,
{
    let started = tokio::time::Instant::now();
    let initialized = tokio::time::timeout(timeout, initialize)
        .await
        .map_err(|_| anyhow!("timed out handshaking with MCP server after {timeout:?}"))
        .and_then(|result| result);
    debug!(server = %server_name, phase = "initialize", elapsed_ms = started.elapsed().as_millis(),
        success = initialized.is_ok(), "MCP startup phase finished");
    let initialized = initialized?;

    let remaining = timeout.saturating_sub(started.elapsed());
    let discovery_started = tokio::time::Instant::now();
    let discovery = list_tools_for_client(server_name, Some(remaining), |params, timeout| {
        list_page(&initialized, params, timeout)
    })
    .await;
    debug!(server = %server_name, phase = "tools/list", elapsed_ms = discovery_started.elapsed().as_millis(),
        success = discovery.is_ok(), tool_count = discovery.as_ref().ok().map(|tools| tools.len()),
        "MCP startup phase finished");
    Ok((initialized, discovery?))
}

async fn make_rmcp_client(
    server_name: &str,
    transport: McpServerTransportConfig,
    store_mode: OAuthCredentialsStoreMode,
) -> Result<PendingClient, StartupOutcomeError> {
    match transport {
        McpServerTransportConfig::Stdio {
            command,
            args,
            env,
            env_vars,
            cwd,
        } => {
            let command_os: OsString = command.into();
            let args_os: Vec<OsString> = args.into_iter().map(Into::into).collect();
            RmcpClient::new_stdio_client(command_os, args_os, env, &env_vars, cwd)
                .await
                .map_err(|err| StartupOutcomeError::from(anyhow!(err)))
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            http_headers,
            env_http_headers,
            bearer_token_env_var,
        } => {
            let resolved_bearer_token =
                match resolve_bearer_token(server_name, bearer_token_env_var.as_deref()) {
                    Ok(token) => token,
                    Err(error) => return Err(error.into()),
                };
            RmcpClient::new_streamable_http_client(
                server_name,
                &url,
                resolved_bearer_token,
                http_headers,
                env_http_headers,
                store_mode,
            )
            .await
            .map_err(StartupOutcomeError::from)
        }
    }
}

async fn list_tools_for_client<F>(
    server_name: &str,
    timeout: Option<Duration>,
    list_page: impl FnMut(Option<PaginatedRequestParams>, Option<Duration>) -> F,
) -> Result<Vec<ToolInfo>>
where
    F: std::future::Future<Output = Result<savfox_mcp_client::ListToolsWithConnectorIdResult>>,
{
    let tools = collect_pages("tools/list", timeout, list_page, |page| {
        (page.tools, page.next_cursor)
    })
    .await?;
    Ok(tools
        .into_iter()
        .map(|tool| {
            let connector_name = tool.connector_name;
            let mut tool_def = tool.tool;
            if let Some(title) = tool_def.title.as_deref() {
                let normalized_title =
                    normalize_savfox_apps_tool_title(server_name, connector_name.as_deref(), title);
                if tool_def.title.as_deref() != Some(normalized_title.as_str()) {
                    tool_def.title = Some(normalized_title);
                }
            }
            ToolInfo {
                server_name: server_name.to_owned(),
                tool_name: tool_def.name.to_string(),
                tool: tool_def,
                connector_id: tool.connector_id,
                connector_name,
            }
        })
        .collect())
}

async fn collect_pages<F, P, T>(
    method: &str,
    timeout: Option<Duration>,
    mut list_page: impl FnMut(Option<PaginatedRequestParams>, Option<Duration>) -> F,
    split_page: impl Fn(P) -> (Vec<T>, Option<String>),
) -> Result<Vec<T>>
where
    F: std::future::Future<Output = Result<P>>,
{
    let started = tokio::time::Instant::now();
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut params = None;
    loop {
        let remaining = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
        anyhow::ensure!(
            remaining != Some(Duration::ZERO),
            "{method} request timed out"
        );
        let request = list_page(params, remaining);
        let page = match remaining {
            Some(remaining) => tokio::time::timeout(remaining, request)
                .await
                .with_context(|| format!("{method} request timed out"))??,
            None => request.await?,
        };
        let (entries, next) = split_page(page);
        items.extend(entries);
        let Some(cursor) = next else {
            return Ok(items);
        };
        anyhow::ensure!(
            seen.insert(cursor.clone()),
            "MCP {method} returned a repeated cursor"
        );
        params = Some(PaginatedRequestParams::default().with_cursor(Some(cursor)));
    }
}

fn validate_mcp_server_name(server_name: &str) -> Result<()> {
    let re = regex_lite::Regex::new(r"^[a-zA-Z0-9_-]+$")?;
    if !re.is_match(server_name) {
        return Err(anyhow!(
            "Invalid MCP server name '{server_name}': must match pattern {pattern}",
            pattern = re.as_str()
        ));
    }
    Ok(())
}

fn mcp_init_error_display(
    server_name: &str,
    entry: Option<&McpAuthStatusEntry>,
    err: &StartupOutcomeError,
) -> String {
    if let Some(McpServerTransportConfig::StreamableHttp {
        url,
        bearer_token_env_var,
        http_headers,
        ..
    }) = &entry.map(|entry| &entry.config.transport)
        && url == "https://api.githubcopilot.com/mcp/"
        && bearer_token_env_var.is_none()
        && http_headers.as_ref().map(HashMap::is_empty).unwrap_or(true)
    {
        format!(
            "GitHub MCP does not support OAuth. Log in by adding a personal access token (https://github.com/settings/personal-access-tokens) to your environment and config.toml:\n[mcp_servers.{server_name}]\nbearer_token_env_var = SAVFOX_GITHUB_PERSONAL_ACCESS_TOKEN"
        )
    } else if is_mcp_client_auth_required_error(err) {
        format!(
            "The {server_name} MCP server is not logged in. Run `savfox mcp login {server_name}`."
        )
    } else if is_mcp_client_startup_timeout_error(err) {
        let startup_timeout_secs = match entry {
            Some(entry) => match entry.config.startup_timeout_sec {
                Some(timeout) => timeout,
                None => DEFAULT_STARTUP_TIMEOUT,
            },
            None => DEFAULT_STARTUP_TIMEOUT,
        }
        .as_secs();
        format!(
            "MCP client for `{server_name}` timed out after {startup_timeout_secs} seconds. Add or adjust `startup_timeout_sec` in your config.toml:\n[mcp_servers.{server_name}]\nstartup_timeout_sec = XX"
        )
    } else {
        format!("MCP client for `{server_name}` failed to start: {err:#}")
    }
}

fn is_mcp_client_auth_required_error(error: &StartupOutcomeError) -> bool {
    match error {
        StartupOutcomeError::Failed { error, .. } => error.contains("Auth required"),
        _ => false,
    }
}

fn is_mcp_client_startup_timeout_error(error: &StartupOutcomeError) -> bool {
    match error {
        StartupOutcomeError::Failed { error, .. } => {
            error.contains("request timed out")
                || error.contains("timed out handshaking with MCP server")
        }
        _ => false,
    }
}

#[cfg(test)]
mod mcp_init_error_display_tests {}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use rmcp::model::JsonObject;
    use savfox_protocol::protocol::McpAuthStatus;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn http_startup_backoff_respects_retry_after_and_rejects_auth_errors() {
        for status in [400, 401, 403, 404, 501] {
            assert!(HttpStartupRetry::for_status(status, None).is_none());
        }
        let retry = HttpStartupRetry::for_status(429, Some("10")).unwrap();
        assert!(!retry.due(0));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(retry.due(1));
        assert!(!retry.due(4));
    }

    #[tokio::test]
    async fn http_startup_recovers_once_and_discovers_tools() {
        use serde_json::json;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST")).respond_with(|request: &wiremock::Request| {
            let body: serde_json::Value = request.body_json().unwrap();
            let result = match body["method"].as_str() {
                Some("initialize") => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"test","version":"1"}}),
                Some("tools/list") => json!({"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}),
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
        }).mount(&server).await;
        let (tx, _rx) = crate::event_queue::channel();
        let mut client = AsyncManagedClient::new(
            "startup_test".to_owned(),
            McpServerConfig {
                transport: McpServerTransportConfig::StreamableHttp {
                    url: server.uri(),
                    bearer_token_env_var: None,
                    http_headers: None,
                    env_http_headers: None,
                },
                enabled: true,
                disabled_reason: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
                enabled_tools: None,
                disabled_tools: None,
                scopes: None,
            },
            OAuthCredentialsStoreMode::File,
            CancellationToken::new(),
            tx,
            ElicitationRequestManager::default(),
        );
        let sandbox = SandboxState {
            sandbox_policy: SandboxPolicy::ReadOnly,
            savfox_linux_sandbox_exe: None,
            sandbox_cwd: std::env::temp_dir(),
        };
        assert!(client.client().await.is_err());
        assert!(
            client.retry_http_startup(&sandbox),
            "{:?}",
            client
                .client
                .peek()
                .and_then(|result| result.as_ref().err())
        );
        assert!(!client.retry_http_startup(&sandbox));
        let ready = client.client().await.unwrap();
        assert_eq!(ready.tools[0].tool_name, "ping");
        assert!(!client.retry_http_startup(&sandbox));
    }

    // Simulate a server with a slow handshake and two tool-list pages.
    async fn delayed_startup(
        handshake_secs: u64,
    ) -> Result<(rmcp::model::InitializeResult, Vec<ToolInfo>)> {
        initialize_and_discover(
            "slow",
            Duration::from_secs(10),
            async {
                tokio::time::sleep(Duration::from_secs(handshake_secs)).await;
                Ok(rmcp::model::InitializeResult::new(Default::default()))
            },
            |_, params, _| async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let next_cursor = if let Some(params) = params {
                    assert_eq!(params.cursor.as_deref(), Some("last"));
                    None
                } else {
                    Some("last".into())
                };
                Ok(savfox_mcp_client::ListToolsWithConnectorIdResult {
                    next_cursor,
                    tools: Vec::new(),
                })
            },
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn startup_shares_one_timeout_across_handshake_and_all_pages() {
        let started = tokio::time::Instant::now();
        delayed_startup(5).await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(9));

        let started = tokio::time::Instant::now();
        let err = delayed_startup(7)
            .await
            .err()
            .expect("last page exceeds the deadline");
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert_eq!(err.to_string(), "tools/list request timed out");
        assert!(is_mcp_client_startup_timeout_error(&err.into()));

        let started = tokio::time::Instant::now();
        let err = delayed_startup(11)
            .await
            .err()
            .expect("handshake exceeds the deadline");
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert!(is_mcp_client_startup_timeout_error(&err.into()));
    }

    #[tokio::test(start_paused = true)]
    async fn startup_can_be_cancelled_during_discovery() {
        let token = CancellationToken::new();
        let started = tokio::time::Instant::now();
        let (outcome, ()) = tokio::join!(delayed_startup(3).or_cancel(&token), async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            token.cancel();
        });
        assert!(matches!(outcome, Err(CancelErr::Cancelled)));
        assert_eq!(started.elapsed(), Duration::from_secs(4));
    }

    #[tokio::test]
    async fn startup_discovers_later_pages_and_preserves_connector_metadata() {
        use savfox_mcp_client::{ListToolsWithConnectorIdResult, ToolWithConnectorId};
        let mut calls = 0;
        let tools = list_tools_for_client(
            "sample",
            Some(Duration::from_secs(1)),
            |params, remaining| {
                calls += 1;
                assert!(remaining.is_some_and(|d| d <= Duration::from_secs(1)));
                let cursor = params.and_then(|p| p.cursor);
                let (name, next) = match cursor.as_deref() {
                    None => ("first", Some("second-page".to_owned())),
                    Some("second-page") => ("second", None),
                    other => panic!("unexpected cursor {other:?}"),
                };
                std::future::ready(Ok(ListToolsWithConnectorIdResult {
                    next_cursor: next,
                    tools: vec![ToolWithConnectorId {
                        tool: create_test_tool("sample", name).tool,
                        connector_id: Some(name.into()),
                        connector_name: None,
                    }],
                }))
            },
        )
        .await
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(tools[1].tool_name, "second");
        assert_eq!(tools[1].connector_id.as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn startup_rejects_cursor_cycles_and_times_out_incomplete_discovery() {
        let err = list_tools_for_client("test", None, |_, _| {
            std::future::ready(Ok(savfox_mcp_client::ListToolsWithConnectorIdResult {
                next_cursor: Some("again".into()),
                tools: Vec::new(),
            }))
        })
        .await
        .err()
        .expect("discovery must fail");
        assert!(err.to_string().contains("repeated cursor"));
        let err = list_tools_for_client("test", Some(Duration::from_millis(10)), |_, _| {
            std::future::pending()
        })
        .await
        .err()
        .expect("discovery must fail");
        assert!(err.to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn resource_discovery_rejects_non_adjacent_cursor_cycles() {
        for method in ["resources/list", "resources/templates/list"] {
            let result = collect_pages(
                method,
                None,
                |params, _| {
                    let cursor = params.and_then(|p| p.cursor);
                    let next = if cursor.as_deref() == Some("a") {
                        "b"
                    } else {
                        "a"
                    };
                    std::future::ready(Ok((vec![1], Some(next.to_owned()))))
                },
                |page| page,
            )
            .await;
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("MCP {method} returned a repeated cursor")
            );
        }
    }

    fn create_test_tool(server_name: &str, tool_name: &str) -> ToolInfo {
        ToolInfo {
            server_name: server_name.to_owned(),
            tool_name: tool_name.to_owned(),
            tool: Tool::new_with_raw(
                tool_name.to_owned(),
                Some(format!("Test tool: {tool_name}").into()),
                Arc::new(JsonObject::default()),
            ),
            connector_id: None,
            connector_name: None,
        }
    }

    #[test]
    fn test_qualify_tools_short_non_duplicated_names() {
        let tools = vec![
            create_test_tool("server1", "tool1"),
            create_test_tool("server1", "tool2"),
        ];

        let qualified_tools = qualify_tools(tools);

        assert_eq!(qualified_tools.len(), 2);
        assert!(qualified_tools.contains_key("mcp__server1__tool1"));
        assert!(qualified_tools.contains_key("mcp__server1__tool2"));
    }

    #[test]
    fn test_qualify_tools_duplicated_names_skipped() {
        let tools = vec![
            create_test_tool("server1", "duplicate_tool"),
            create_test_tool("server1", "duplicate_tool"),
        ];

        let qualified_tools = qualify_tools(tools);

        // Only the first tool should remain, the second is skipped
        assert_eq!(qualified_tools.len(), 1);
        assert!(qualified_tools.contains_key("mcp__server1__duplicate_tool"));
    }

    #[test]
    fn test_qualify_tools_long_names_same_server() {
        let server_name = "my_server";

        let tools = vec![
            create_test_tool(
                server_name,
                "extremely_lengthy_function_name_that_absolutely_surpasses_all_reasonable_limits",
            ),
            create_test_tool(
                server_name,
                "yet_another_extremely_lengthy_function_name_that_absolutely_surpasses_all_reasonable_limits",
            ),
        ];

        let qualified_tools = qualify_tools(tools);

        assert_eq!(qualified_tools.len(), 2);

        let mut keys: Vec<_> = qualified_tools.keys().cloned().collect();
        keys.sort();

        assert_eq!(keys[0].len(), 64);
        assert_eq!(
            keys[0],
            "mcp__my_server__extremel119a2b97664e41363932dc84de21e2ff1b93b3e9"
        );

        assert_eq!(keys[1].len(), 64);
        assert_eq!(
            keys[1],
            "mcp__my_server__yet_anot419a82a89325c1b477274a41f8c65ea5f3a7f341"
        );
    }

    #[test]
    fn test_qualify_tools_sanitizes_invalid_characters() {
        let tools = vec![create_test_tool("server.one", "tool.two")];

        let qualified_tools = qualify_tools(tools);

        assert_eq!(qualified_tools.len(), 1);
        let (qualified_name, tool) = qualified_tools.into_iter().next().expect("one tool");
        assert_eq!(qualified_name, "mcp__server_one__tool_two");

        // The key is sanitized for OpenAI, but we keep original parts for the actual MCP call.
        assert_eq!(tool.server_name, "server.one");
        assert_eq!(tool.tool_name, "tool.two");

        assert!(
            qualified_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "qualified name must be Responses API compatible: {qualified_name:?}"
        );
    }

    #[test]
    fn tool_filter_allows_by_default() {
        let filter = ToolFilter::default();

        assert!(filter.allows("any"));
    }

    #[test]
    fn tool_filter_applies_enabled_list() {
        let filter = ToolFilter {
            enabled: Some(HashSet::from(["allowed".to_owned()])),
            disabled: HashSet::new(),
        };

        assert!(filter.allows("allowed"));
        assert!(!filter.allows("denied"));
    }

    #[test]
    fn tool_filter_applies_disabled_list() {
        let filter = ToolFilter {
            enabled: None,
            disabled: HashSet::from(["blocked".to_owned()]),
        };

        assert!(!filter.allows("blocked"));
        assert!(filter.allows("open"));
    }

    #[test]
    fn tool_filter_applies_enabled_then_disabled() {
        let filter = ToolFilter {
            enabled: Some(HashSet::from(["keep".to_owned(), "remove".to_owned()])),
            disabled: HashSet::from(["remove".to_owned()]),
        };

        assert!(filter.allows("keep"));
        assert!(!filter.allows("remove"));
        assert!(!filter.allows("unknown"));
    }

    #[test]
    fn filter_tools_applies_per_server_filters() {
        let server1_tools = vec![
            create_test_tool("server1", "tool_a"),
            create_test_tool("server1", "tool_b"),
        ];
        let server2_tools = vec![create_test_tool("server2", "tool_a")];
        let server1_filter = ToolFilter {
            enabled: Some(HashSet::from(["tool_a".to_owned(), "tool_b".to_owned()])),
            disabled: HashSet::from(["tool_b".to_owned()]),
        };
        let server2_filter = ToolFilter {
            enabled: None,
            disabled: HashSet::from(["tool_a".to_owned()]),
        };

        let filtered: Vec<_> = filter_tools(server1_tools, server1_filter)
            .into_iter()
            .chain(filter_tools(server2_tools, server2_filter))
            .collect();

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].server_name, "server1");
        assert_eq!(filtered[0].tool_name, "tool_a");
    }

    #[test]
    fn mcp_init_error_display_prompts_for_github_pat() {
        let server_name = "github";
        let entry = McpAuthStatusEntry {
            config: McpServerConfig {
                transport: McpServerTransportConfig::StreamableHttp {
                    url: "https://api.githubcopilot.com/mcp/".to_owned(),
                    bearer_token_env_var: None,
                    http_headers: None,
                    env_http_headers: None,
                },
                enabled: true,
                disabled_reason: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
                enabled_tools: None,
                disabled_tools: None,
                scopes: None,
            },
            auth_status: McpAuthStatus::Unsupported,
        };
        let err: StartupOutcomeError = anyhow::anyhow!("OAuth is unsupported").into();

        let display = mcp_init_error_display(server_name, Some(&entry), &err);

        let expected = format!(
            "GitHub MCP does not support OAuth. Log in by adding a personal access token (https://github.com/settings/personal-access-tokens) to your environment and config.toml:\n[mcp_servers.{server_name}]\nbearer_token_env_var = SAVFOX_GITHUB_PERSONAL_ACCESS_TOKEN"
        );

        assert_eq!(expected, display);
    }

    #[test]
    fn mcp_init_error_display_prompts_for_login_when_auth_required() {
        let server_name = "example";
        let err: StartupOutcomeError = anyhow::anyhow!("Auth required for server").into();

        let display = mcp_init_error_display(server_name, None, &err);

        let expected = format!(
            "The {server_name} MCP server is not logged in. Run `savfox mcp login {server_name}`."
        );

        assert_eq!(expected, display);
    }

    #[test]
    fn mcp_init_error_display_reports_generic_errors() {
        let server_name = "custom";
        let entry = McpAuthStatusEntry {
            config: McpServerConfig {
                transport: McpServerTransportConfig::StreamableHttp {
                    url: "https://example.com".to_owned(),
                    bearer_token_env_var: Some("TOKEN".to_owned()),
                    http_headers: None,
                    env_http_headers: None,
                },
                enabled: true,
                disabled_reason: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
                enabled_tools: None,
                disabled_tools: None,
                scopes: None,
            },
            auth_status: McpAuthStatus::Unsupported,
        };
        let err: StartupOutcomeError = anyhow::anyhow!("boom").into();

        let display = mcp_init_error_display(server_name, Some(&entry), &err);

        let expected = format!("MCP client for `{server_name}` failed to start: {err:#}");

        assert_eq!(expected, display);
    }

    #[test]
    fn mcp_init_error_display_includes_startup_timeout_hint() {
        let server_name = "slow";
        let err: StartupOutcomeError = anyhow::anyhow!("request timed out").into();

        let display = mcp_init_error_display(server_name, None, &err);

        assert_eq!(
            "MCP client for `slow` timed out after 30 seconds. Add or adjust `startup_timeout_sec` in your config.toml:\n[mcp_servers.slow]\nstartup_timeout_sec = XX",
            display
        );
    }
}
