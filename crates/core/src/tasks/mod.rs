mod compact;
mod ghost_snapshot;
mod regular;
mod review;
mod undo;
mod user_shell;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
pub(crate) use compact::CompactTask;
pub(crate) use ghost_snapshot::GhostSnapshotTask;
pub(crate) use regular::RegularTask;
pub(crate) use review::ReviewTask;
use savfox_protocol::models::{ContentItem, ResponseInputItem, ResponseItem};
use savfox_protocol::protocol::RolloutItem;
use savfox_protocol::user_input::UserInput;
use tokio::select;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{Instrument, Span, trace, warn};
pub(crate) use undo::UndoTask;
pub(crate) use user_shell::UserShellCommandTask;

use crate::AuthManager;
use crate::models_manager::manager::ModelsManager;
use crate::protocol::{EventMsg, TurnAbortReason, TurnAbortedEvent, TurnCompleteEvent};
use crate::savfox::{Session, TurnContext};
use crate::session_prefix::TURN_ABORTED_OPEN_TAG;
use crate::state::{ActiveTurn, RunningTask, TaskKind};

const GRACEFULL_INTERRUPTION_TIMEOUT_MS: u64 = 100;
const TURN_ABORTED_INTERRUPTED_GUIDANCE: &str = "The user interrupted the previous turn on purpose. If any tools/commands were aborted, they may have partially executed; verify current state before retrying.";

/// Thin wrapper that exposes the parts of [`Session`] task runners need.
#[derive(Clone)]
pub(crate) struct SessionTaskContext {
    session: Arc<Session>,
}

impl SessionTaskContext {
    pub(crate) fn new(session: Arc<Session>) -> Self {
        Self { session }
    }

    pub(crate) fn clone_session(&self) -> Arc<Session> {
        Arc::clone(&self.session)
    }

    pub(crate) fn auth_manager(&self) -> Arc<AuthManager> {
        Arc::clone(&self.session.services.auth_manager)
    }

    pub(crate) fn models_manager(&self) -> Arc<ModelsManager> {
        Arc::clone(&self.session.services.models_manager)
    }
}

/// Async task that drives a [`Session`] turn.
///
/// Implementations encapsulate a specific Savfox workflow (regular chat,
/// reviews, ghost snapshots, etc.). Each task instance is owned by a
/// [`Session`] and executed on a background Tokio task. The trait is
/// intentionally small: implementers identify themselves via
/// [`SessionTask::kind`], perform their work in [`SessionTask::run`], and may
/// release resources in [`SessionTask::abort`].
// async-trait adds must_use to futures already covered by that lint.
#[allow(clippy::double_must_use)]
#[async_trait]
pub(crate) trait SessionTask: Send + Sync + 'static {
    /// Describes the type of work the task performs so the session can
    /// surface it in telemetry and UI.
    fn kind(&self) -> TaskKind;

    /// Executes the task until completion or cancellation.
    ///
    /// Implementations typically stream protocol events using `session` and
    /// `ctx`, returning an optional final agent message when finished. The
    /// provided `cancellation_token` is cancelled when the session requests an
    /// abort; implementers should watch for it and terminate quickly once it
    /// fires. Returning [`Some`] yields a final message that
    /// [`Session::on_task_finished`] will emit to the client.
    async fn run(
        self: Arc<Self>,
        session: Arc<SessionTaskContext>,
        ctx: Arc<TurnContext>,
        input: Vec<UserInput>,
        cancellation_token: CancellationToken,
    ) -> Option<String>;

    /// Time allowed for execution-layer cleanup before forcibly dropping the task.
    fn graceful_interruption_timeout(&self) -> Duration {
        Duration::from_millis(GRACEFULL_INTERRUPTION_TIMEOUT_MS)
    }

    /// Gives the task a chance to perform cleanup after an abort.
    ///
    /// The default implementation is a no-op; override this if additional
    /// teardown or notifications are required once
    /// [`Session::abort_all_tasks`] cancels the task.
    async fn abort(&self, session: Arc<SessionTaskContext>, ctx: Arc<TurnContext>) {
        let _ = (session, ctx);
    }
}

impl Session {
    pub async fn spawn_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<UserInput>,
        task: T,
    ) {
        self.abort_all_tasks(TurnAbortReason::Replaced).await;
        self.seed_initial_context_if_needed(turn_context.as_ref())
            .await;

        let task: Arc<dyn SessionTask> = Arc::new(task);
        let task_kind = task.kind();
        let opening_input = (task_kind == TaskKind::Regular).then(|| input.clone());

        let cancellation_token = CancellationToken::new();
        let done = Arc::new(Notify::new());
        let (start, ready) = oneshot::channel();

        let done_clone = Arc::clone(&done);
        let handle = {
            let session_ctx = Arc::new(SessionTaskContext::new(Arc::clone(self)));
            let ctx = Arc::clone(&turn_context);
            let task_for_run = Arc::clone(&task);
            let task_cancellation_token = cancellation_token.child_token();
            let session_span = Span::current();
            tokio::spawn(
                async move {
                    // Publish task ownership before even an immediately ready
                    // task can finish and try to remove itself.
                    if ready.await.is_err() {
                        return;
                    }
                    let ctx_for_finish = Arc::clone(&ctx);
                    let last_agent_message = task_for_run
                        .run(
                            Arc::clone(&session_ctx),
                            ctx,
                            input,
                            task_cancellation_token.child_token(),
                        )
                        .await;
                    session_ctx.clone_session().flush_rollout().await;
                    if !task_cancellation_token.is_cancelled() {
                        // Emit completion uniformly from spawn site so all tasks share the same
                        // lifecycle.
                        let sess = session_ctx.clone_session();
                        sess.on_task_finished(ctx_for_finish, last_agent_message)
                            .await;
                    }
                    done_clone.notify_waiters();
                }
                .instrument(session_span),
            )
        };

        let timer = turn_context
            .client
            .get_otel_manager()
            .start_timer("savfox.turn.e2e_duration_ms", &[])
            .ok();

        let running_task = RunningTask {
            input_write: None,
            opening_input,
            done,
            handle: Arc::new(AbortOnDropHandle::new(handle)),
            kind: task_kind,
            task,
            cancellation_token,
            turn_context: Arc::clone(&turn_context),
            _timer: timer,
        };
        self.register_new_active_task(running_task).await;
        let _ = start.send(());
    }

    pub async fn abort_all_tasks(self: &Arc<Self>, reason: TurnAbortReason) {
        let turn = self.active_turn.lock().await.take();
        if let Some(turn) = turn {
            self.abort_detached_turn(turn, reason).await;
        }
        self.close_unified_exec_processes().await;
    }

    /// Runs on the submission coordinator, which prevents another submission
    /// from starting a new turn until cancellation and process cleanup finish.
    pub(crate) async fn interrupt_turn(self: &Arc<Self>, turn_id: &str) -> bool {
        let turn = {
            let mut active = self.active_turn.lock().await;
            if !active
                .as_ref()
                .is_some_and(|turn| turn.tasks.contains_key(turn_id))
            {
                return false;
            }
            let Some(turn) = active.take() else {
                return false;
            };
            turn
        };
        self.abort_detached_turn(turn, TurnAbortReason::Interrupted)
            .await;
        self.close_unified_exec_processes().await;
        true
    }

    pub async fn on_task_finished(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        last_agent_message: Option<String>,
    ) {
        let mut active = self.active_turn.lock().await;
        // Completion and targeted cancellation race for ownership of the task.
        // Once cancellation took it, only TurnAborted may finish that turn.
        let Some(at) = active.as_mut() else {
            return;
        };
        if !at
            .tasks
            .get(&turn_context.sub_id)
            .is_some_and(|task| Arc::ptr_eq(&task.turn_context, &turn_context))
        {
            return;
        }
        let Some(finished_task) = at.remove_task(&turn_context.sub_id) else {
            return;
        };
        // A submission can still reach the queue after the final model event
        // while the task is flushing. Preserve those messages on normal exit too.
        let should_close_processes = at.tasks.is_empty();
        let late = if should_close_processes {
            at.take_interrupted_input()
                .await
                .into_iter()
                .map(ResponseItem::from)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if should_close_processes {
            // Keep the turn locked until its processes are gone: a new turn
            // must not start before this session-wide process cleanup finishes.
            // terminate_all_processes only takes the process-store lock, never
            // active_turn, so this ordering cannot recursively lock the turn.
            self.close_unified_exec_processes().await;
            *active = None;
        }
        drop(active);
        if !late.is_empty() {
            self.record_conversation_items(&turn_context, &late).await;
            self.flush_rollout().await;
        }
        let event = EventMsg::TurnComplete(TurnCompleteEvent { last_agent_message });
        self.send_event(turn_context.as_ref(), event).await;
        // The RunningTask owns this task's AbortOnDropHandle. Keep it alive
        // across cleanup and terminal-event delivery so a pending await above
        // cannot abort the task that is completing itself.
        drop(finished_task);
    }

    async fn register_new_active_task(&self, task: RunningTask) {
        let mut active = self.active_turn.lock().await;
        let mut turn = ActiveTurn::default();
        turn.add_task(task);
        *active = Some(turn);
    }

    async fn abort_detached_turn(self: &Arc<Self>, mut turn: ActiveTurn, reason: TurnAbortReason) {
        let mut pending = turn.take_interrupted_input().await;
        for task in turn.drain_tasks() {
            self.handle_task_abort(task, reason.clone(), std::mem::take(&mut pending))
                .await;
        }
    }

    async fn close_unified_exec_processes(&self) {
        self.services
            .unified_exec_manager
            .terminate_all_processes()
            .await;
    }

    async fn handle_task_abort(
        self: &Arc<Self>,
        task: RunningTask,
        reason: TurnAbortReason,
        pending: Vec<ResponseInputItem>,
    ) {
        let sub_id = task.turn_context.sub_id.clone();
        if task.cancellation_token.is_cancelled() {
            return;
        }

        trace!(task_kind = ?task.kind, sub_id, "aborting running task");
        task.cancellation_token.cancel();
        let session_task = task.task;
        let cleanup_timeout = session_task.graceful_interruption_timeout();

        select! {
            _ = task.done.notified() => {
            },
            _ = tokio::time::sleep(cleanup_timeout) => {
                warn!("task {sub_id} didn't complete gracefully after {}ms", cleanup_timeout.as_millis());
            }
        }

        task.handle.abort();
        if let Some(write) = task.input_write {
            // Resume the same write if forced cancellation dropped its first waiter.
            write.await;
        }

        let session_ctx = Arc::new(SessionTaskContext::new(Arc::clone(self)));
        session_task
            .abort(session_ctx, Arc::clone(&task.turn_context))
            .await;

        let mut retained: Vec<ResponseItem> = task
            .opening_input
            .filter(|items| !items.is_empty())
            .map(crate::input::prepare_user_input)
            .into_iter()
            .chain(pending)
            .map(ResponseItem::from)
            .collect();
        if reason == TurnAbortReason::Interrupted {
            let marker = ResponseItem::Message {
                id: None,
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: format!(
                        "{TURN_ABORTED_OPEN_TAG}\n{TURN_ABORTED_INTERRUPTED_GUIDANCE}\n</turn_aborted>"
                    ),
                }],
                end_turn: None,
                phase: None,
            };
            retained.push(marker);
        }
        if !retained.is_empty() {
            self.record_into_history(&retained, task.turn_context.as_ref())
                .await;
            let items = retained
                .into_iter()
                .map(RolloutItem::ResponseItem)
                .collect::<Vec<_>>();
            self.persist_rollout_items(&items).await;
            self.flush_rollout().await;
        }

        let event = EventMsg::TurnAborted(TurnAbortedEvent { reason });
        self.send_event(task.turn_context.as_ref(), event).await;
    }
}

#[cfg(test)]
mod tests {}
