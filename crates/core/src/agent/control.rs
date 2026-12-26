use std::sync::{Arc, Weak};

use savfox_protocol::SessionId;
use savfox_protocol::protocol::Op;
use savfox_protocol::user_input::UserInput;
use tokio::sync::watch;

use crate::SavfoxSession;
use crate::agent::AgentStatus;
use crate::agent::guards::Guards;
use crate::error::{Result as SavfoxResult, SavfoxError};
use crate::session_manager::{NewSession, SessionManagerState};

/// Control-plane handle for multi-agent operations.
/// `AgentControl` is held by each session (via `SessionServices`). It provides capability to
/// spawn new agents and the inter-agent communication layer.
/// An `AgentControl` instance is shared per "user session" which means the same `AgentControl`
/// is used for every sub-agent spawned by Savfox. By doing so, we make sure the guards are
/// scoped to a user session.
#[derive(Clone, Default)]
pub(crate) struct AgentControl {
    /// Weak handle back to the global session registry/state.
    /// This is `Weak` to avoid reference cycles and shadow persistence of the form
    /// `SessionManagerState -> SavfoxSession -> Session -> SessionServices ->
    /// SessionManagerState`.
    manager: Weak<SessionManagerState>,
    state: Arc<Guards>,
    // Only spawned sessions receive a limit. Root requests use an unrestricted handle.
    reported_token_limit: Option<u64>,
}

impl AgentControl {
    /// Construct a new `AgentControl` that can spawn/message agents via the given manager state.
    pub(crate) fn new(manager: Weak<SessionManagerState>) -> Self {
        Self {
            manager,
            ..Default::default()
        }
    }

    fn child_control(&self, configured_limit: Option<u64>) -> SavfoxResult<Self> {
        let child = Self {
            reported_token_limit: self.reported_token_limit.or(configured_limit),
            ..self.clone()
        };
        child.check_model_request()?;
        Ok(child)
    }

    pub(crate) fn check_model_request(&self) -> SavfoxResult<()> {
        self.state
            .check_reported_token_limit(self.reported_token_limit)
    }

    /// Recheck after the scheduler grants a dispatch slot. Another child may
    /// have consumed the remaining allowance while this call was queued.
    pub(crate) fn check_tool_start(&self, name: &str) -> SavfoxResult<()> {
        match name {
            "wait" | "close_agent" => Ok(()),
            _ => self
                .state
                .check_reported_token_limit(self.reported_token_limit),
        }
    }

    pub(crate) fn record_reported_tokens(&self, tokens: i64) {
        if self.reported_token_limit.is_some()
            && let Ok(tokens) = u64::try_from(tokens)
        {
            self.state.record_reported_tokens(tokens);
        }
    }

    /// Spawn a new agent session and submit the initial prompt.
    pub(crate) async fn spawn_agent(
        &self,
        config: crate::config::Config,
        prompt: String,
        session_source: Option<savfox_protocol::protocol::SessionSource>,
    ) -> SavfoxResult<SessionId> {
        let new_session = self.spawn_agent_session(config, session_source).await?;
        self.send_prompt(new_session.session_id, prompt).await?;
        Ok(new_session.session_id)
    }

    pub(crate) async fn spawn_agent_session(
        &self,
        config: crate::config::Config,
        session_source: Option<savfox_protocol::protocol::SessionSource>,
    ) -> SavfoxResult<NewSession> {
        let state = self.upgrade()?;
        let child = self.child_control(config.agent_max_reported_tokens)?;
        let reservation = self.state.reserve_spawn_slot(config.agent_max_sessions)?;

        // The same `AgentControl` is sent to spawn the session.
        let new_session = match session_source {
            Some(session_source) => {
                state
                    .spawn_new_session_with_source(config, child, session_source)
                    .await?
            }
            None => state.spawn_new_session(config, child).await?,
        };
        reservation.commit(new_session.session_id, Arc::downgrade(&new_session.session));

        // Notify a new session has been created. This notification will be processed by clients
        // to subscribe or drain this newly created session.
        // TODO(jif) add helper for drain
        state.notify_session_created(&new_session.session);

        Ok(new_session)
    }

    /// Send a `user` prompt to an existing agent session.
    pub(crate) async fn send_prompt(
        &self,
        agent_id: SessionId,
        prompt: String,
    ) -> SavfoxResult<String> {
        let state = self.upgrade()?;
        let session = self.owned_session(&state, agent_id).await?;
        let result = state
            .send_op(
                &session,
                Op::UserInput {
                    items: vec![UserInput::Text {
                        text: prompt,
                        // Agent control prompts are plain text with no UI text elements.
                        text_elements: Vec::new(),
                    }],
                    final_output_json_schema: None,
                },
            )
            .await;
        if matches!(result, Err(SavfoxError::InternalAgentDied)) {
            self.remove_owned_session(&state, &session).await;
        }
        result
    }

    /// Interrupt the current task for an existing agent session.
    pub(crate) async fn interrupt_agent(&self, agent_id: SessionId) -> SavfoxResult<String> {
        let state = self.upgrade()?;
        let session = self.owned_session(&state, agent_id).await?;
        state.send_op(&session, Op::Interrupt).await
    }

    /// Submit a shutdown request to an existing agent session.
    pub(crate) async fn shutdown_agent(&self, agent_id: SessionId) -> SavfoxResult<()> {
        let state = self.upgrade()?;
        let session = self.owned_session(&state, agent_id).await?;
        let result = if session.agent_status().await == AgentStatus::Shutdown {
            Ok(())
        } else {
            state.send_op(&session, Op::Shutdown {}).await.map(|_| ())
        };
        self.remove_owned_session(&state, &session).await;
        result
    }

    /// Fetch the last known status for `agent_id`, returning `NotFound` when unavailable.
    pub(crate) async fn get_status(&self, agent_id: SessionId) -> AgentStatus {
        let Ok(state) = self.upgrade() else {
            // No agent available if upgrade fails.
            return AgentStatus::NotFound;
        };
        let Ok(session) = self.owned_session(&state, agent_id).await else {
            return AgentStatus::NotFound;
        };
        session.agent_status().await
    }

    /// Subscribe to status updates for `agent_id`, yielding the latest value and changes.
    pub(crate) async fn subscribe_status(
        &self,
        agent_id: SessionId,
    ) -> SavfoxResult<watch::Receiver<AgentStatus>> {
        let state = self.upgrade()?;
        let session = self.owned_session(&state, agent_id).await?;
        Ok(session.subscribe_status())
    }

    async fn owned_session(
        &self,
        state: &SessionManagerState,
        id: SessionId,
    ) -> SavfoxResult<Arc<SavfoxSession>> {
        let registered = self
            .state
            .spawned_session(id)
            .ok_or(SavfoxError::SessionNotFound(id))?;
        // A resumed session can reuse the ID with a different handle and owner.
        if let Ok(session) = state.get_session(id).await
            && registered.ptr_eq(&Arc::downgrade(&session))
        {
            return Ok(session);
        }
        self.state.release_spawned_session(id, &registered);
        Err(SavfoxError::SessionNotFound(id))
    }

    async fn remove_owned_session(
        &self,
        state: &SessionManagerState,
        session: &Arc<SavfoxSession>,
    ) {
        state.remove_session_if_same(session).await;
        self.state
            .release_spawned_session(session.id(), &Arc::downgrade(session));
    }

    fn upgrade(&self) -> SavfoxResult<Arc<SessionManagerState>> {
        self.manager
            .upgrade()
            .ok_or_else(|| SavfoxError::UnsupportedOperation("session manager dropped".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use assert_matches::assert_matches;
    use pretty_assertions::assert_eq;
    use savfox_protocol::config_types::ModeKind;
    use savfox_protocol::protocol::{
        ErrorEvent, EventMsg, TurnAbortReason, TurnAbortedEvent, TurnCompleteEvent,
        TurnStartedEvent,
    };
    use tempfile::TempDir;
    use toml::Value as TomlValue;

    use super::*;
    use crate::agent::agent_status_from_event;
    use crate::config::{Config, ConfigBuilder};
    use crate::{SavfoxAuth, SavfoxSession, SessionManager};

    async fn test_config_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> (TempDir, Config) {
        let home = TempDir::new().expect("create temp dir");
        let mut config = ConfigBuilder::default()
            .savfox_home(home.path().to_path_buf())
            .cli_overrides(cli_overrides)
            .build()
            .await
            .expect("load default test config");
        config.model = Some("test-model".to_owned());
        (home, config)
    }

    async fn test_config() -> (TempDir, Config) {
        test_config_with_cli_overrides(Vec::new()).await
    }

    struct AgentControlHarness {
        _home: TempDir,
        config: Config,
        manager: SessionManager,
        control: AgentControl,
    }

    impl AgentControlHarness {
        async fn new() -> Self {
            let (home, config) = test_config().await;
            let manager = SessionManager::with_models_provider_and_home(
                SavfoxAuth::from_api_key("dummy"),
                config.model_provider.clone(),
                config.savfox_home.clone(),
            );
            let control = manager.agent_control();
            Self {
                _home: home,
                config,
                manager,
                control,
            }
        }

        async fn start_session(&self) -> (SessionId, Arc<SavfoxSession>) {
            let new_session = self
                .control
                .spawn_agent_session(self.config.clone(), None)
                .await
                .expect("start session");
            (new_session.session_id, new_session.session)
        }
    }

    #[tokio::test]
    async fn lagged_agent_listener_claims_live_and_closed_children_once() {
        let harness = AgentControlHarness::new().await;
        let root = harness
            .manager
            .start_session(harness.config.clone())
            .await
            .expect("root");
        let (first, _) = harness.start_session().await;
        let mut feed = harness.manager.subscribe_agent_sessions().await;
        assert_eq!(feed.recv().await.expect("snapshot").0, first);
        let mut expected = std::collections::HashSet::new();
        for _ in 0..4 {
            let (id, _) = harness.start_session().await;
            expected.insert(id);
            harness.control.shutdown_agent(id).await.expect("shutdown");
        }
        let (live, _) = harness.start_session().await;
        expected.insert(live);
        while !expected.is_empty() {
            let (id, session) =
                tokio::time::timeout(std::time::Duration::from_secs(5), feed.recv())
                    .await
                    .expect("timely")
                    .expect("agent");
            assert!(expected.remove(&id));
            if id != live {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !matches!(
                        session.next_event().await.expect("event").msg,
                        crate::protocol::EventMsg::ShutdownComplete
                    ) {}
                })
                .await
                .expect("queued terminal event");
            }
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), feed.recv())
                .await
                .is_err()
        );
        harness.control.shutdown_agent(first).await.expect("first");
        harness.control.shutdown_agent(live).await.expect("live");
        root.session
            .submit(crate::protocol::Op::Shutdown)
            .await
            .expect("root");
    }

    #[tokio::test]
    async fn controls_are_scoped_to_the_root_that_spawned_the_session() {
        let harness = AgentControlHarness::new().await;
        let (id, _) = harness.start_session().await;
        let other = harness.manager.agent_control();
        assert_eq!(other.get_status(id).await, AgentStatus::NotFound);
        assert_matches!(other.subscribe_status(id).await, Err(SavfoxError::SessionNotFound(target)) if target == id);
        assert_matches!(other.interrupt_agent(id).await, Err(SavfoxError::SessionNotFound(target)) if target == id);
        assert_matches!(other.send_prompt(id, "hello".into()).await, Err(SavfoxError::SessionNotFound(target)) if target == id);
        assert_matches!(other.shutdown_agent(id).await, Err(SavfoxError::SessionNotFound(target)) if target == id);
        assert!(harness.manager.captured_ops().is_empty());
        assert_eq!(
            harness.control.get_status(id).await,
            AgentStatus::PendingInit
        );
        harness.control.shutdown_agent(id).await.unwrap();
        assert_eq!(harness.control.get_status(id).await, AgentStatus::NotFound);
    }

    #[tokio::test]
    async fn retiring_a_child_keeps_a_resumed_session_with_the_same_id() {
        use savfox_protocol::protocol::{InitialHistory, ResumedHistory};
        let mut harness = AgentControlHarness::new().await;
        harness.config.ephemeral = true;
        harness.config.agent_max_sessions = Some(1);
        let (id, child) = harness.start_session().await;
        let resumed = harness
            .manager
            .resume_session_with_history(
                harness.config.clone(),
                InitialHistory::Resumed(ResumedHistory {
                    conversation_id: id,
                    history: Vec::new(),
                    rollout_path: harness.config.savfox_home.join("session.jsonl"),
                }),
                crate::AuthManager::from_auth_for_testing(SavfoxAuth::from_api_key("dummy")),
            )
            .await
            .unwrap();
        assert_eq!(resumed.session_id, id);
        assert!(!Arc::ptr_eq(&resumed.session, &child));
        let state = harness.control.upgrade().unwrap();
        state.remove_session_if_same(&child).await;
        assert_eq!(harness.control.get_status(id).await, AgentStatus::NotFound);
        assert!(Arc::ptr_eq(
            &harness.manager.get_session(id).await.unwrap(),
            &resumed.session
        ));
        let (next, _) = harness.start_session().await;
        harness.control.shutdown_agent(next).await.unwrap();
        child.submit(Op::Shutdown).await.unwrap();
        resumed.session.submit(Op::Shutdown).await.unwrap();
    }

    #[tokio::test]
    async fn closing_an_already_stopped_child_releases_its_slot() {
        let mut harness = AgentControlHarness::new().await;
        harness.config.agent_max_sessions = Some(1);
        let (id, child) = harness.start_session().await;
        let mut status = harness.control.subscribe_status(id).await.unwrap();
        child.submit(Op::Shutdown).await.unwrap();
        let _ = status
            .wait_for(|value| value == &AgentStatus::Shutdown)
            .await
            .unwrap();
        harness.control.shutdown_agent(id).await.unwrap();
        assert_eq!(harness.control.get_status(id).await, AgentStatus::NotFound);
        let (next, _) = harness.start_session().await;
        harness.control.shutdown_agent(next).await.unwrap();
    }

    #[tokio::test]
    async fn send_prompt_errors_when_manager_dropped() {
        let control = AgentControl::default();
        let err = control
            .send_prompt(SessionId::new(), "hello".to_owned())
            .await
            .expect_err("send_prompt should fail without a manager");
        assert_eq!(
            err.to_string(),
            "unsupported operation: session manager dropped"
        );
    }

    #[tokio::test]
    async fn get_status_returns_not_found_without_manager() {
        let control = AgentControl::default();
        let got = control.get_status(SessionId::new()).await;
        assert_eq!(got, AgentStatus::NotFound);
    }

    #[tokio::test]
    async fn on_event_updates_status_from_task_started() {
        let status = agent_status_from_event(&EventMsg::TurnStarted(TurnStartedEvent {
            model_context_window: None,
            collaboration_mode_kind: ModeKind::Custom,
        }));
        assert_eq!(status, Some(AgentStatus::Running));
    }

    #[tokio::test]
    async fn on_event_updates_status_from_task_complete() {
        let status = agent_status_from_event(&EventMsg::TurnComplete(TurnCompleteEvent {
            last_agent_message: Some("done".to_owned()),
        }));
        let expected = AgentStatus::Completed(Some("done".to_owned()));
        assert_eq!(status, Some(expected));
    }

    #[tokio::test]
    async fn on_event_updates_status_from_error() {
        let status = agent_status_from_event(&EventMsg::Error(ErrorEvent {
            message: "boom".to_owned(),
            savfox_error_info: None,
        }));

        let expected = AgentStatus::Errored("boom".to_owned());
        assert_eq!(status, Some(expected));
    }

    #[tokio::test]
    async fn on_event_updates_status_from_turn_aborted() {
        let status = agent_status_from_event(&EventMsg::TurnAborted(TurnAbortedEvent {
            reason: TurnAbortReason::Interrupted,
        }));

        let expected = AgentStatus::Errored("Interrupted".to_owned());
        assert_eq!(status, Some(expected));
    }

    #[tokio::test]
    async fn on_event_updates_status_from_shutdown_complete() {
        let status = agent_status_from_event(&EventMsg::ShutdownComplete);
        assert_eq!(status, Some(AgentStatus::Shutdown));
    }

    #[tokio::test]
    async fn spawn_agent_errors_when_manager_dropped() {
        let control = AgentControl::default();
        let (_home, config) = test_config().await;
        let err = control
            .spawn_agent(config, "hello".to_owned(), None)
            .await
            .expect_err("spawn_agent should fail without a manager");
        assert_eq!(
            err.to_string(),
            "unsupported operation: session manager dropped"
        );
    }

    #[tokio::test]
    async fn send_prompt_errors_when_session_missing() {
        let harness = AgentControlHarness::new().await;
        let session_id = SessionId::new();
        let err = harness
            .control
            .send_prompt(session_id, "hello".to_owned())
            .await
            .expect_err("send_prompt should fail for missing session");
        assert_matches!(err, SavfoxError::SessionNotFound(id) if id == session_id);
    }

    #[tokio::test]
    async fn get_status_returns_not_found_for_missing_session() {
        let harness = AgentControlHarness::new().await;
        let status = harness.control.get_status(SessionId::new()).await;
        assert_eq!(status, AgentStatus::NotFound);
    }

    #[tokio::test]
    async fn get_status_returns_pending_init_for_new_session() {
        let harness = AgentControlHarness::new().await;
        let (session_id, _) = harness.start_session().await;
        let status = harness.control.get_status(session_id).await;
        assert_eq!(status, AgentStatus::PendingInit);
    }

    #[tokio::test]
    async fn subscribe_status_errors_for_missing_session() {
        let harness = AgentControlHarness::new().await;
        let session_id = SessionId::new();
        let err = harness
            .control
            .subscribe_status(session_id)
            .await
            .expect_err("subscribe_status should fail for missing session");
        assert_matches!(err, SavfoxError::SessionNotFound(id) if id == session_id);
    }

    #[tokio::test]
    async fn subscribe_status_updates_on_shutdown() {
        let harness = AgentControlHarness::new().await;
        let (session_id, session) = harness.start_session().await;
        let mut status_rx = harness
            .control
            .subscribe_status(session_id)
            .await
            .expect("subscribe_status should succeed");
        assert_eq!(status_rx.borrow().clone(), AgentStatus::PendingInit);

        let _ = session
            .submit(Op::Shutdown {})
            .await
            .expect("shutdown should submit");

        let _ = status_rx.changed().await;
        assert_eq!(status_rx.borrow().clone(), AgentStatus::Shutdown);
    }

    #[tokio::test]
    async fn send_prompt_submits_user_message() {
        let harness = AgentControlHarness::new().await;
        let (session_id, _session) = harness.start_session().await;

        let submission_id = harness
            .control
            .send_prompt(session_id, "hello from tests".to_owned())
            .await
            .expect("send_prompt should succeed");
        assert!(!submission_id.is_empty());
        let expected = (
            session_id,
            Op::UserInput {
                items: vec![UserInput::Text {
                    text: "hello from tests".to_owned(),
                    text_elements: Vec::new(),
                }],
                final_output_json_schema: None,
            },
        );
        let captured = harness
            .manager
            .captured_ops()
            .into_iter()
            .find(|entry| *entry == expected);
        assert_eq!(captured, Some(expected));
    }

    #[tokio::test]
    async fn spawn_agent_creates_session_and_sends_prompt() {
        let harness = AgentControlHarness::new().await;
        let session_id = harness
            .control
            .spawn_agent(harness.config.clone(), "spawned".to_owned(), None)
            .await
            .expect("spawn_agent should succeed");
        let _session = harness
            .manager
            .get_session(session_id)
            .await
            .expect("session should be registered");
        let expected = (
            session_id,
            Op::UserInput {
                items: vec![UserInput::Text {
                    text: "spawned".to_owned(),
                    text_elements: Vec::new(),
                }],
                final_output_json_schema: None,
            },
        );
        let captured = harness
            .manager
            .captured_ops()
            .into_iter()
            .find(|entry| *entry == expected);
        assert_eq!(captured, Some(expected));
    }

    #[test]
    fn reported_token_limit_is_rechecked_for_queued_tools() {
        let root = AgentControl::default();
        let child = root.child_control(Some(2)).expect("child");
        let sibling = root.child_control(Some(2)).expect("sibling");
        child.check_tool_start("shell").expect("initial admission");
        sibling.record_reported_tokens(2);
        for tool in [
            "shell",
            "exec_command",
            "apply_patch",
            "mcp/server/tool",
            "spawn_agent",
        ] {
            assert!(child.check_tool_start(tool).is_err(), "{tool}");
            root.check_tool_start(tool).expect("root remains available");
        }
        child.check_tool_start("wait").expect("allow collection");
        child
            .check_tool_start("close_agent")
            .expect("allow cleanup");
    }

    #[test]
    fn reported_token_limit_is_shared_by_children_and_excludes_root_usage() {
        let root = AgentControl::default();
        let child = root.child_control(Some(10)).unwrap();
        let sibling = root.child_control(Some(10)).unwrap();
        root.record_reported_tokens(100);
        child.record_reported_tokens(-1);
        child.record_reported_tokens(9);
        sibling.check_model_request().unwrap();
        sibling.record_reported_tokens(1);
        assert!(child.check_model_request().is_err());
        assert!(root.child_control(Some(10)).is_err());
        assert!(child.child_control(None).is_err());
        root.check_model_request().unwrap();
        let other = AgentControl::default();
        assert!(other.child_control(Some(0)).is_err());
        other
            .child_control(Some(10))
            .unwrap()
            .check_model_request()
            .unwrap();
        let unlimited = other.child_control(None).unwrap();
        unlimited.record_reported_tokens(i64::MAX);
        unlimited.check_model_request().unwrap();
    }

    #[tokio::test]
    async fn completed_child_usage_stops_followup_requests_and_sibling_spawns() {
        use core_test_support::responses::{
            ev_assistant_message, ev_completed_with_tokens, mount_sse_once, sse, start_mock_server,
        };
        let server = start_mock_server().await;
        let response = mount_sse_once(
            &server,
            sse(vec![
                ev_assistant_message("msg", "first result"),
                ev_completed_with_tokens("r1", 10),
            ]),
        )
        .await;
        let (_home, mut config) = test_config().await;
        config.agent_max_reported_tokens = Some(10);
        config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
        config.model_provider.stream_max_retries = Some(0);
        config.model_provider.request_max_retries = Some(0);
        let manager = SessionManager::with_models_provider_and_home(
            SavfoxAuth::from_api_key("test"),
            config.model_provider.clone(),
            config.savfox_home.clone(),
        );
        let control = manager.agent_control();
        let id = control
            .spawn_agent(config.clone(), "first".into(), None)
            .await
            .unwrap();
        let session = manager.get_session(id).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                match session.next_event().await.unwrap().msg {
                    EventMsg::TurnComplete(_) => break,
                    EventMsg::Error(err) => panic!("first request failed: {}", err.message),
                    _ => {}
                }
            }
            let err = control
                .spawn_agent(config, "sibling".into(), None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("agents.max_reported_tokens"));
            control.send_prompt(id, "followup".into()).await.unwrap();
            loop {
                if let EventMsg::Error(err) = session.next_event().await.unwrap().msg {
                    assert!(
                        err.message.contains("agents.max_reported_tokens"),
                        "{}",
                        err.message
                    );
                    break;
                }
            }
        })
        .await
        .expect("child turns should finish");
        assert_eq!(response.requests().len(), 1);
        control.shutdown_agent(id).await.unwrap();
    }

    #[tokio::test]
    async fn zero_token_limit_blocks_spawn_before_creating_a_session() {
        let (_home, config) = test_config_with_cli_overrides(vec![(
            "agents.max_reported_tokens".to_owned(),
            TomlValue::Integer(0),
        )])
        .await;
        let manager = SessionManager::with_models_provider_and_home(
            SavfoxAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.savfox_home.clone(),
        );
        let err = manager
            .agent_control()
            .spawn_agent(config, "hello".to_owned(), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("agents.max_reported_tokens is 0"));
        assert!(!err.is_retryable());
    }

    #[tokio::test]
    async fn spawn_agent_respects_max_sessions_limit() {
        let max_sessions = 1usize;
        let (_home, config) = test_config_with_cli_overrides(vec![(
            "agents.max_sessions".to_owned(),
            TomlValue::Integer(max_sessions as i64),
        )])
        .await;
        let manager = SessionManager::with_models_provider_and_home(
            SavfoxAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.savfox_home.clone(),
        );
        let control = manager.agent_control();

        let _ = manager
            .start_session(config.clone())
            .await
            .expect("start session");

        let first_agent_id = control
            .spawn_agent(config.clone(), "hello".to_owned(), None)
            .await
            .expect("spawn_agent should succeed");

        let err = control
            .spawn_agent(config, "hello again".to_owned(), None)
            .await
            .expect_err("spawn_agent should respect max sessions");
        let SavfoxError::AgentLimitReached {
            max_sessions: seen_max_sessions,
        } = err
        else {
            panic!("expected SavfoxError::AgentLimitReached");
        };
        assert_eq!(seen_max_sessions, max_sessions);

        let _ = control
            .shutdown_agent(first_agent_id)
            .await
            .expect("shutdown agent");
    }

    #[tokio::test]
    async fn spawn_agent_releases_slot_after_shutdown() {
        let max_sessions = 1usize;
        let (_home, config) = test_config_with_cli_overrides(vec![(
            "agents.max_sessions".to_owned(),
            TomlValue::Integer(max_sessions as i64),
        )])
        .await;
        let manager = SessionManager::with_models_provider_and_home(
            SavfoxAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.savfox_home.clone(),
        );
        let control = manager.agent_control();

        let first_agent_id = control
            .spawn_agent(config.clone(), "hello".to_owned(), None)
            .await
            .expect("spawn_agent should succeed");
        let _ = control
            .shutdown_agent(first_agent_id)
            .await
            .expect("shutdown agent");

        let second_agent_id = control
            .spawn_agent(config.clone(), "hello again".to_owned(), None)
            .await
            .expect("spawn_agent should succeed after shutdown");
        let _ = control
            .shutdown_agent(second_agent_id)
            .await
            .expect("shutdown agent");
    }

    #[tokio::test]
    async fn spawn_agent_limit_shared_across_clones() {
        let max_sessions = 1usize;
        let (_home, config) = test_config_with_cli_overrides(vec![(
            "agents.max_sessions".to_owned(),
            TomlValue::Integer(max_sessions as i64),
        )])
        .await;
        let manager = SessionManager::with_models_provider_and_home(
            SavfoxAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.savfox_home.clone(),
        );
        let control = manager.agent_control();
        let cloned = control.clone();

        let first_agent_id = cloned
            .spawn_agent(config.clone(), "hello".to_owned(), None)
            .await
            .expect("spawn_agent should succeed");

        let err = control
            .spawn_agent(config, "hello again".to_owned(), None)
            .await
            .expect_err("spawn_agent should respect shared guard");
        let SavfoxError::AgentLimitReached { max_sessions } = err else {
            panic!("expected SavfoxError::AgentLimitReached");
        };
        assert_eq!(max_sessions, 1);

        let _ = control
            .shutdown_agent(first_agent_id)
            .await
            .expect("shutdown agent");
    }
}
