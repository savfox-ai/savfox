//! Turn-scoped state and active turn metadata scaffolding.

use std::collections::HashMap;
use std::sync::Arc;

use indexmap::IndexMap;
use savfox_protocol::dynamic_tools::DynamicToolResponse;
use savfox_protocol::models::ResponseInputItem;
use savfox_protocol::request_user_input::RequestUserInputResponse;
use savfox_protocol::user_input::UserInput;
use tokio::sync::{Mutex, Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::protocol::ReviewDecision;
use crate::savfox::TurnContext;
use crate::tasks::SessionTask;

/// Metadata about the currently running turn.
pub(crate) struct ActiveTurn {
    pub(crate) tasks: IndexMap<String, RunningTask>,
    pub(crate) turn_state: Arc<Mutex<TurnState>>,
}

impl Default for ActiveTurn {
    fn default() -> Self {
        Self {
            tasks: IndexMap::new(),
            turn_state: Arc::new(Mutex::new(TurnState::default())),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskKind {
    Regular,
    Review,
    Compact,
}

pub(crate) struct RunningTask {
    pub(crate) input_write:
        Option<futures::future::Shared<futures::future::BoxFuture<'static, ()>>>,
    pub(crate) opening_input: Option<Vec<UserInput>>,
    pub(crate) done: Arc<Notify>,
    pub(crate) kind: TaskKind,
    pub(crate) task: Arc<dyn SessionTask>,
    pub(crate) cancellation_token: CancellationToken,
    pub(crate) handle: Arc<AbortOnDropHandle<()>>,
    pub(crate) turn_context: Arc<TurnContext>,
    // Timer recorded when the task drops to capture the full turn duration.
    pub(crate) _timer: Option<savfox_otel::Timer>,
}

impl ActiveTurn {
    pub(crate) fn add_task(&mut self, task: RunningTask) {
        let sub_id = task.turn_context.sub_id.clone();
        self.tasks.insert(sub_id, task);
    }

    pub(crate) fn remove_task(&mut self, sub_id: &str) -> Option<RunningTask> {
        self.tasks.swap_remove(sub_id)
    }

    pub(crate) fn drain_tasks(&mut self) -> Vec<RunningTask> {
        self.tasks.drain(..).map(|(_, task)| task).collect()
    }
}

/// Mutable state for a single turn.
#[derive(Default)]
pub(crate) struct TurnState {
    pending_approvals: HashMap<String, oneshot::Sender<ReviewDecision>>,
    pending_user_input: HashMap<String, oneshot::Sender<RequestUserInputResponse>>,
    pending_dynamic_tools: HashMap<String, oneshot::Sender<DynamicToolResponse>>,
    pending_input: Vec<PendingInput>,
}

enum PendingInput {
    Accepted(ResponseInputItem),
    ToolContext(ResponseInputItem),
}

impl TurnState {
    pub(crate) fn insert_pending_approval(
        &mut self,
        key: String,
        tx: oneshot::Sender<ReviewDecision>,
    ) -> Option<oneshot::Sender<ReviewDecision>> {
        self.pending_approvals.insert(key, tx)
    }

    pub(crate) fn remove_pending_approval(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<ReviewDecision>> {
        self.pending_approvals.remove(key)
    }

    pub(crate) fn pending_approval_key_if_unambiguous(&self) -> Option<String> {
        let mut keys = self.pending_approvals.keys();
        let first = keys.next()?.clone();
        if keys.next().is_some() {
            None
        } else {
            Some(first)
        }
    }

    pub(crate) fn has_pending_approval(&self, key: &str) -> bool {
        self.pending_approvals.contains_key(key)
    }

    pub(crate) fn clear_pending(&mut self) {
        self.pending_approvals.clear();
        self.pending_user_input.clear();
        self.pending_dynamic_tools.clear();
    }

    pub(crate) fn insert_pending_user_input(
        &mut self,
        key: String,
        tx: oneshot::Sender<RequestUserInputResponse>,
    ) -> Option<oneshot::Sender<RequestUserInputResponse>> {
        self.pending_user_input.insert(key, tx)
    }

    pub(crate) fn remove_pending_user_input(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<RequestUserInputResponse>> {
        self.pending_user_input.remove(key)
    }

    pub(crate) fn insert_pending_dynamic_tool(
        &mut self,
        key: String,
        tx: oneshot::Sender<DynamicToolResponse>,
    ) -> Option<oneshot::Sender<DynamicToolResponse>> {
        self.pending_dynamic_tools.insert(key, tx)
    }

    pub(crate) fn remove_pending_dynamic_tool(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<DynamicToolResponse>> {
        self.pending_dynamic_tools.remove(key)
    }

    pub(crate) fn push_accepted_input(&mut self, input: ResponseInputItem) {
        self.pending_input.push(PendingInput::Accepted(input));
    }

    pub(crate) fn push_tool_context(&mut self, input: ResponseInputItem) {
        self.pending_input.push(PendingInput::ToolContext(input));
    }

    pub(crate) fn take_pending_input(
        &mut self,
        include_tool_context: bool,
    ) -> Vec<ResponseInputItem> {
        self.pending_input
            .drain(..)
            .filter_map(|pending| match pending {
                PendingInput::Accepted(item) => Some(item),
                PendingInput::ToolContext(item) => include_tool_context.then_some(item),
            })
            .collect()
    }

    pub(crate) fn has_pending_input(&self) -> bool {
        !self.pending_input.is_empty()
    }
}

impl ActiveTurn {
    /// Detach accepted messages exactly once and discard transient tool context.
    pub(crate) async fn take_interrupted_input(&self) -> Vec<ResponseInputItem> {
        let mut ts = self.turn_state.lock().await;
        ts.clear_pending();
        ts.take_pending_input(false)
    }
}
