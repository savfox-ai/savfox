//! One ordered drain per session. Streaming producers share a byte and entry
//! budget. Approvals, final results and startup events never wait for that budget:
//! startup runs before a receiver exists and some control paths hold session locks.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_channel::{RecvError, SendError};
use tokio::sync::Notify;

use crate::protocol::{Event, EventMsg};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_DELTAS: usize = 256;
const BATCH: usize = 16 * 1024;

#[derive(Default)]
struct Queue {
    events: VecDeque<Event>,
    bytes: usize,
    deltas: usize,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    space: Notify,
}

#[derive(Clone)]
pub(crate) struct EventSender(Arc<Shared>, async_channel::Sender<()>);
pub(crate) enum EventReceiver {
    Direct(async_channel::Receiver<Event>),
    Session(SessionReceiver),
}

impl EventReceiver {
    pub(crate) async fn recv(&self) -> Result<Event, RecvError> {
        match self {
            Self::Direct(rx) => rx.recv().await,
            Self::Session(rx) => rx.recv().await,
        }
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&self) -> Result<Event, async_channel::TryRecvError> {
        match self {
            Self::Direct(rx) => rx.try_recv(),
            Self::Session(rx) => rx.pop().ok_or(async_channel::TryRecvError::Empty),
        }
    }
}

pub(crate) struct SessionReceiver(Arc<Shared>, async_channel::Receiver<()>);

pub(crate) fn channel() -> (EventSender, EventReceiver) {
    let shared = Arc::new(Shared::default());
    let (tx, rx) = async_channel::bounded(1);
    (
        EventSender(shared.clone(), tx),
        EventReceiver::Session(SessionReceiver(shared, rx)),
    )
}

pub(crate) fn delta_bytes(msg: &EventMsg) -> Option<usize> {
    Some(match msg {
        EventMsg::AgentMessageDelta(e) => e.delta.len(),
        EventMsg::AgentMessageContentDelta(e) => e.delta.len(),
        EventMsg::AgentReasoningDelta(e) => e.delta.len(),
        EventMsg::AgentReasoningRawContentDelta(e) => e.delta.len(),
        EventMsg::ReasoningContentDelta(e) => e.delta.len(),
        EventMsg::ReasoningRawContentDelta(e) => e.delta.len(),
        EventMsg::PlanDelta(e) => e.delta.len(),
        EventMsg::ExecCommandOutputDelta(e) => e.chunk.len(),
        _ => return None,
    })
}

fn merge(previous: &mut Event, next: &Event, bytes: usize) -> bool {
    if previous.id != next.id || delta_bytes(&previous.msg).is_none_or(|n| n + bytes > BATCH) {
        return false;
    }
    use EventMsg::{
        AgentMessageContentDelta, AgentMessageDelta, AgentReasoningDelta,
        AgentReasoningRawContentDelta, ExecCommandOutputDelta, PlanDelta, ReasoningContentDelta,
        ReasoningRawContentDelta,
    };
    match (&mut previous.msg, &next.msg) {
        (AgentMessageDelta(a), AgentMessageDelta(b)) => a.delta.push_str(&b.delta),
        (AgentReasoningDelta(a), AgentReasoningDelta(b)) => a.delta.push_str(&b.delta),
        (AgentReasoningRawContentDelta(a), AgentReasoningRawContentDelta(b)) => {
            a.delta.push_str(&b.delta)
        }
        (AgentMessageContentDelta(a), AgentMessageContentDelta(b))
            if a.session_id == b.session_id && a.turn_id == b.turn_id && a.item_id == b.item_id =>
        {
            a.delta.push_str(&b.delta)
        }
        (PlanDelta(a), PlanDelta(b))
            if a.session_id == b.session_id && a.turn_id == b.turn_id && a.item_id == b.item_id =>
        {
            a.delta.push_str(&b.delta)
        }
        (ReasoningContentDelta(a), ReasoningContentDelta(b))
            if a.session_id == b.session_id
                && a.turn_id == b.turn_id
                && a.item_id == b.item_id
                && a.summary_index == b.summary_index =>
        {
            a.delta.push_str(&b.delta)
        }
        (ReasoningRawContentDelta(a), ReasoningRawContentDelta(b))
            if a.session_id == b.session_id
                && a.turn_id == b.turn_id
                && a.item_id == b.item_id
                && a.content_index == b.content_index =>
        {
            a.delta.push_str(&b.delta)
        }
        (ExecCommandOutputDelta(a), ExecCommandOutputDelta(b))
            if a.call_id == b.call_id && a.stream == b.stream =>
        {
            a.chunk.extend_from_slice(&b.chunk)
        }
        _ => return false,
    }
    true
}

impl EventSender {
    pub(crate) async fn send(&self, event: Event) -> Result<(), SendError<Event>> {
        let size = delta_bytes(&event.msg);
        loop {
            let space = self.0.space.notified();
            {
                let mut q = self
                    .0
                    .queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.1.is_closed() {
                    return Err(SendError(event));
                }
                // Admit a single oversized frame on its own so it can always make progress.
                if size.is_none_or(|n| {
                    q.deltas == 0 || (q.deltas < MAX_DELTAS && q.bytes + n <= MAX_BYTES)
                }) {
                    if let Some(n) = size {
                        q.bytes += n;
                        if q.events
                            .back_mut()
                            .is_some_and(|prev| merge(prev, &event, n))
                        {
                            return Ok(());
                        }
                        q.deltas += 1;
                    }
                    q.events.push_back(event);
                    let _ = self.1.try_send(());
                    return Ok(());
                }
            }
            tokio::select! {
                _ = space => {},
                _ = self.1.closed() => return Err(SendError(event)),
            }
        }
    }
}

impl SessionReceiver {
    fn pop(&self) -> Option<Event> {
        let mut q = self
            .0
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let event = q.events.pop_front()?;
        if let Some(n) = delta_bytes(&event.msg) {
            q.deltas -= 1;
            q.bytes -= n;
            self.0.space.notify_waiters();
        }
        Some(event)
    }

    pub(crate) async fn recv(&self) -> Result<Event, RecvError> {
        loop {
            if let Some(event) = self.pop() {
                return Ok(event);
            }
            self.1.recv().await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::protocol::AgentMessageDeltaEvent;

    fn delta(id: &str, text: &str) -> Event {
        Event {
            id: id.to_owned(),
            msg: EventMsg::AgentMessageDelta(AgentMessageDeltaEvent {
                delta: text.to_owned(),
            }),
        }
    }

    #[tokio::test]
    async fn slow_drain_preserves_order_and_does_not_block_control() {
        let (tx, rx) = channel();
        tx.send(delta("a", "你")).await.unwrap();
        tx.send(delta("a", "好")).await.unwrap();
        tx.send(delta("b", &"x".repeat(MAX_BYTES - 6)))
            .await
            .unwrap();
        let blocked = tx.send(delta("b", "cancel"));
        tokio::pin!(blocked);
        assert!(futures::poll!(&mut blocked).is_pending());
        tx.send(Event {
            id: "b".into(),
            msg: EventMsg::ShutdownComplete,
        })
        .await
        .unwrap();
        assert!(
            matches!(rx.recv().await.unwrap().msg, EventMsg::AgentMessageDelta(d) if d.delta == "你好")
        );
        assert_eq!(
            delta_bytes(&rx.recv().await.unwrap().msg),
            Some(MAX_BYTES - 6)
        );
        assert!(matches!(
            rx.recv().await.unwrap().msg,
            EventMsg::ShutdownComplete
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn drain_and_disconnect_wake_blocked_senders() {
        let (tx, rx) = channel();
        let text = "x".repeat(MAX_BYTES);
        tx.send(delta("a", &text)).await.unwrap();
        let pending = tx.send(delta("b", &text));
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        rx.recv().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap();
        let last = tx.send(delta("c", "x"));
        tokio::pin!(last);
        assert!(futures::poll!(&mut last).is_pending());
        drop(rx);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), last)
                .await
                .unwrap()
                .is_err()
        );
    }
}
