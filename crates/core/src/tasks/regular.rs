use std::sync::Arc;

use async_trait::async_trait;
use savfox_protocol::user_input::UserInput;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, trace_span};

use super::{SessionTask, SessionTaskContext};
use crate::savfox::{TurnContext, run_turn};
use crate::state::TaskKind;

#[derive(Clone, Copy, Default)]
pub(crate) struct RegularTask;

#[async_trait]
impl SessionTask for RegularTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    async fn run(
        self: Arc<Self>,
        session: Arc<SessionTaskContext>,
        ctx: Arc<TurnContext>,
        input: Vec<UserInput>,
        cancellation_token: CancellationToken,
    ) -> Option<String> {
        let sess = session.clone_session();
        // A reader can be waiting for network I/O or an elicitation response.
        // Never queue an exclusive writer ahead of the readers needed to resolve it.
        // A busy manager defers opportunistic recovery to a later turn.
        if !cancellation_token.is_cancelled()
            && let Ok(mut manager) = sess.services.mcp_connection_manager.try_write()
        {
            manager.retry_http_startups(&crate::SandboxState {
                sandbox_policy: ctx.sandbox_policy.clone(),
                savfox_linux_sandbox_exe: ctx.savfox_linux_sandbox_exe.clone(),
                sandbox_cwd: ctx.cwd.clone(),
            });
        }
        let run_turn_span = trace_span!("run_turn");
        sess.set_server_reasoning_included(false).await;
        sess.services
            .otel_manager
            .apply_traceparent_parent(&run_turn_span);
        run_turn(sess, ctx, input, cancellation_token)
            .instrument(run_turn_span)
            .await
    }
}
