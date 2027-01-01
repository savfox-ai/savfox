use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use rmcp::model::{
    ClientCapabilities, ClientConfig, ClientRequest, CustomRequest, ElicitRequestParams,
    ElicitResult, ElicitationAction, Implementation, ServerResult,
};
use rmcp::service::RunningService;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use rmcp::{ClientHandler, ErrorData as McpError, RoleClient, Service};
use savfox_core::protocol::SandboxPolicy;
use savfox_core::{MCP_SANDBOX_STATE_METHOD, SandboxState};
use savfox_utils::cargo_bin::find_resource;
use serde_json::json;
use tokio::process::Command;

pub async fn create_transport<P>(
    savfox_home: P,
    dotslash_cache: P,
) -> anyhow::Result<TokioChildProcess>
where
    P: AsRef<Path>,
{
    let mcp_executable = savfox_utils::cargo_bin::cargo_bin("savfox-exec-mcp-server")?;
    let execve_wrapper = savfox_utils::cargo_bin::cargo_bin("savfox-execve-wrapper")?;

    // `bash` is a test resource rather than a binary target, so we must use
    // `find_resource!` to locate it instead of `cargo_bin()`.
    let bash = find_resource!("../suite/bash")?;

    // Need to ensure the artifact associated with the bash DotSlash file is
    // available before it is run in a read-only sandbox.
    let status = Command::new("dotslash")
        .arg("--")
        .arg("fetch")
        .arg(bash.clone())
        .env("DOTSLASH_CACHE", dotslash_cache.as_ref())
        .status()
        .await?;
    assert!(status.success(), "dotslash fetch failed: {status:?}");

    let transport = TokioChildProcess::new(Command::new(&mcp_executable).configure(|cmd| {
        cmd.arg("--bash").arg(bash);
        cmd.arg("--execve").arg(&execve_wrapper);
        cmd.env("SAVFOX_HOME", savfox_home.as_ref());
        cmd.env("DOTSLASH_CACHE", dotslash_cache.as_ref());

        // Important: pipe stdio so rmcp can speak JSON-RPC over stdin/stdout
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());

        // Optional but very helpful while debugging:
        cmd.stderr(Stdio::inherit());
    }))?;

    Ok(transport)
}

pub async fn write_default_execpolicy<P>(policy: &str, savfox_home: P) -> anyhow::Result<()>
where
    P: AsRef<Path>,
{
    let policy_dir = savfox_home.as_ref().join("rules");
    tokio::fs::create_dir_all(&policy_dir).await?;
    tokio::fs::write(policy_dir.join("default.rules"), policy).await?;
    Ok(())
}

pub async fn notify_readable_sandbox<P, S>(
    sandbox_cwd: P,
    savfox_linux_sandbox_exe: Option<PathBuf>,
    service: &RunningService<RoleClient, S>,
) -> anyhow::Result<ServerResult>
where
    P: AsRef<Path>,
    S: Service<RoleClient> + ClientHandler,
{
    let sandbox_state = SandboxState {
        sandbox_policy: SandboxPolicy::ReadOnly,
        savfox_linux_sandbox_exe,
        sandbox_cwd: sandbox_cwd.as_ref().to_path_buf(),
    };
    send_sandbox_state_update(sandbox_state, service).await
}

pub async fn notify_writable_sandbox_only_one_folder<P, S>(
    writable_folder: P,
    savfox_linux_sandbox_exe: Option<PathBuf>,
    service: &RunningService<RoleClient, S>,
) -> anyhow::Result<ServerResult>
where
    P: AsRef<Path>,
    S: Service<RoleClient> + ClientHandler,
{
    let sandbox_state = SandboxState {
        sandbox_policy: SandboxPolicy::WorkspaceWrite {
            // Note that sandbox_cwd will already be included as a writable root
            // when the sandbox policy is expanded.
            writable_roots: vec![],
            network_access: false,
            // Disable writes to temp dir because this is a test, so
            // writable_folder is likely also under /tmp and we want to be
            // strict about what is writable.
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
        },
        savfox_linux_sandbox_exe,
        sandbox_cwd: writable_folder.as_ref().to_path_buf(),
    };
    send_sandbox_state_update(sandbox_state, service).await
}

async fn send_sandbox_state_update<S>(
    sandbox_state: SandboxState,
    service: &RunningService<RoleClient, S>,
) -> anyhow::Result<ServerResult>
where
    S: Service<RoleClient> + ClientHandler,
{
    let response = service
        .send_request(ClientRequest::CustomRequest(CustomRequest::new(
            MCP_SANDBOX_STATE_METHOD,
            Some(serde_json::to_value(sandbox_state)?),
        )))
        .await?;
    Ok(response)
}

pub struct InteractiveClient {
    pub elicitations_to_accept: HashSet<String>,
    pub elicitation_requests: Arc<Mutex<Vec<ElicitRequestParams>>>,
}

// Match the execution form independently of its human-readable prompt.
// The only supported content is an optional string reason.
fn execution_prompt(request: &ElicitRequestParams) -> Option<&str> {
    let ElicitRequestParams::FormElicitationParams {
        message,
        requested_schema,
        ..
    } = request
    else {
        return None;
    };
    if requested_schema.title.as_deref() != Some("Execution Permission Request")
        || requested_schema.properties.len() != 1
        || requested_schema
            .required
            .as_ref()
            .is_some_and(|fields| !fields.is_empty())
    {
        return None;
    }
    let reason = serde_json::to_value(requested_schema.properties.get("reason")?).ok()?;
    (reason["type"] == "string").then_some(message)
}

impl InteractiveClient {
    fn record_and_answer(&self, request: ElicitRequestParams) -> ElicitResult {
        let mut history = self.elicitation_requests.lock().unwrap();
        let accept = execution_prompt(&request).is_some_and(|message| {
            self.elicitations_to_accept.contains(message)
                && !history
                    .iter()
                    .any(|old| execution_prompt(old) == Some(message))
        });
        history.push(request);
        if accept {
            ElicitResult::new(ElicitationAction::Accept).with_content(json!({}))
        } else {
            ElicitResult::new(ElicitationAction::Decline)
        }
    }
}

impl ClientHandler for InteractiveClient {
    fn get_info(&self) -> ClientConfig {
        let capabilities = ClientCapabilities::builder().enable_elicitation().build();
        ClientConfig::new(capabilities, Implementation::from_build_env())
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: rmcp::service::RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<ElicitResult, McpError>> + Send + '_ {
        let answer = self.record_and_answer(request);
        async move { Ok(answer) }
    }
}

#[test]
fn only_the_first_matching_execution_form_is_accepted() -> anyhow::Result<()> {
    let client = InteractiveClient {
        elicitations_to_accept: HashSet::from(["run?".to_owned()]),
        elicitation_requests: Default::default(),
    };
    let url = ElicitRequestParams::UrlElicitationParams {
        meta: None,
        message: "run?".to_owned(),
        url: "https://example.org/".to_owned(),
        elicitation_id: "id".to_owned(),
    };
    let form = |name| -> anyhow::Result<_> {
        Ok(ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: "run?".to_owned(),
            requested_schema: rmcp::model::ElicitationSchema::builder()
                .title("Execution Permission Request")
                .optional_string(name)
                .build()
                .map_err(anyhow::Error::msg)?,
        })
    };
    for request in [url, form("wrong")?] {
        assert_eq!(
            client.record_and_answer(request).action,
            ElicitationAction::Decline
        );
    }
    let reply = client.record_and_answer(form("reason")?);
    assert_eq!(reply.action, ElicitationAction::Accept);
    assert_eq!(reply.content, Some(json!({})));
    assert_eq!(
        client.record_and_answer(form("reason")?).action,
        ElicitationAction::Decline
    );
    assert_eq!(client.elicitation_requests.lock().unwrap().len(), 4);
    Ok(())
}
