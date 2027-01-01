//! Turn-scoped state and active turn metadata scaffolding.

use std::collections::HashMap;
use std::sync::Arc;

use indexmap::IndexMap;
use savfox_protocol::approvals::ExecPolicyAmendment;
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

pub(crate) struct PendingApproval {
    pub(crate) turn_id: String,
    pub(crate) patch: bool,
    pub(crate) amendment: Option<ExecPolicyAmendment>,
    pub(crate) sender: oneshot::Sender<ReviewDecision>,
}

/// Mutable state for a single turn.
#[derive(Default)]
pub(crate) struct TurnState {
    pending_approvals: HashMap<String, PendingApproval>,
    approval_issued: bool,
    input_issued: bool,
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
        approval: PendingApproval,
        escalation: bool,
    ) -> String {
        self.pending_approvals.retain(|_, p| !p.sender.is_closed());
        // Keep the original turn key for the first ordinary prompt only.
        // Never reuse it after a reply, withdrawal or sandbox escalation.
        let id = if escalation {
            format!("retry-{}", uuid::Uuid::new_v4())
        } else if self.approval_issued {
            uuid::Uuid::new_v4().to_string()
        } else {
            approval.turn_id.clone()
        };
        self.approval_issued = true;
        self.pending_approvals.insert(id.clone(), approval);
        id
    }

    pub(crate) fn claim_approval(&mut self, id: &str, patch: bool) -> Option<PendingApproval> {
        if self.pending_approvals.get(id)?.patch != patch {
            return None;
        }
        self.pending_approvals
            .remove(id)
            .filter(|p| !p.sender.is_closed())
    }

    pub(crate) fn textual_approval(&self, target: Option<&str>) -> Option<(String, bool)> {
        let mut live = self
            .pending_approvals
            .iter()
            .filter(|(_, p)| !p.sender.is_closed());
        let (id, pending) = if let Some(key) = target {
            live.find(|(id, _)| id.as_str() == key)?
        } else {
            let (id, p) = live.next()?;
            if live.next().is_some() || id != &p.turn_id {
                return None;
            }
            (id, p)
        };
        Some((id.clone(), pending.patch))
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
    ) -> String {
        self.pending_user_input.retain(|_, tx| !tx.is_closed());
        let id = if self.input_issued {
            uuid::Uuid::new_v4().to_string()
        } else {
            key
        };
        self.input_issued = true;
        self.pending_user_input.insert(id.clone(), tx);
        id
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

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn register(
        state: &mut TurnState,
        patch: bool,
        escalation: bool,
    ) -> (String, oneshot::Receiver<ReviewDecision>) {
        let (sender, rx) = oneshot::channel();
        let pending = PendingApproval {
            turn_id: "turn".to_owned(),
            patch,
            amendment: None,
            sender,
        };
        (state.insert_pending_approval(pending, escalation), rx)
    }

    #[test]
    fn parallel_prompts_accept_only_their_own_live_reply() {
        let mut state = TurnState::default();
        let (first, mut a) = register(&mut state, false, false);
        let (second, mut b) = register(&mut state, false, false);
        let (patch, mut c) = register(&mut state, true, false);
        assert!(state.textual_approval(None).is_none());
        assert!(state.claim_approval(&patch, false).is_none());
        for (id, is_patch, answer) in [
            (&second, false, ReviewDecision::Denied),
            (&patch, true, ReviewDecision::Approved),
            (&first, false, ReviewDecision::ApprovedForSession),
        ] {
            state
                .claim_approval(id, is_patch)
                .expect("live")
                .sender
                .send(answer)
                .expect("deliver");
            assert!(state.claim_approval(id, is_patch).is_none());
        }
        assert_eq!(a.try_recv(), Ok(ReviewDecision::ApprovedForSession));
        assert_eq!(b.try_recv(), Ok(ReviewDecision::Denied));
        assert_eq!(c.try_recv(), Ok(ReviewDecision::Approved));
        let (retry, receiver) = register(&mut state, false, true);
        assert_ne!(first, retry);
        assert!(state.claim_approval(&first, false).is_none());
        assert!(state.textual_approval(None).is_none());
        assert!(state.textual_approval(Some(&retry)).is_some());
        drop(receiver);
        assert!(state.claim_approval(&retry, false).is_none());
    }

    #[test]
    fn parallel_user_questions_are_independent() {
        let mut state = TurnState::default();
        let (a, _a) = oneshot::channel();
        let (b, _b) = oneshot::channel();
        let first = state.insert_pending_user_input("turn".into(), a);
        let second = state.insert_pending_user_input("turn".into(), b);
        assert_ne!(first, second);
        assert!(state.remove_pending_user_input(&second).is_some());
        assert!(state.remove_pending_user_input(&second).is_none());
        assert!(state.remove_pending_user_input(&first).is_some());
    }
}
