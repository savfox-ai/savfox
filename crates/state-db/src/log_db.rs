//! Tracing log export into the state SQLite database.
//!
//! This module provides a `tracing_subscriber::Layer` that captures events and
//! inserts them into the `logs` table in `state.sqlite`. The writer runs in a
//! background task and batches inserts to keep logging overhead low.
//!
//! ## Usage
//!
//! ```no_run
//! use savfox_state_db::log_db;
//! use tracing_subscriber::prelude::*;
//!
//! # async fn example(state_db: std::sync::Arc<savfox_state_db::StateRuntime>) {
//! let layer = log_db::start(state_db);
//! let _ = tracing_subscriber::registry().with(layer).try_init();
//! # }
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::SignedDuration as ChronoDuration;
use tokio::sync::mpsc;
use tracing::Event;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

use crate::{LogEntry, StateRuntime};

const LOG_QUEUE_CAPACITY: usize = 512;
const LOG_BATCH_SIZE: usize = 64;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const LOG_RETENTION_DAYS: i64 = 90;

/// Counts dropped log entries without recursively emitting tracing events.
#[derive(Debug, Default)]
pub struct LogLossCounters {
    queue_full: AtomicU64,
    writer_closed: AtomicU64,
    insert_failed: AtomicU64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct LogLossSnapshot {
    pub queue_full: u64,
    pub writer_closed: u64,
    pub insert_failed: u64,
}

impl LogLossCounters {
    #[must_use]
    pub fn snapshot(&self) -> LogLossSnapshot {
        LogLossSnapshot {
            queue_full: self.queue_full.load(Ordering::Relaxed),
            writer_closed: self.writer_closed.load(Ordering::Relaxed),
            insert_failed: self.insert_failed.load(Ordering::Relaxed),
        }
    }
}

pub struct LogDbLayer {
    sender: mpsc::Sender<LogEntry>,
    losses: Arc<LogLossCounters>,
}

impl LogDbLayer {
    /// Retain the counters before installing this layer into a subscriber.
    #[must_use]
    pub fn losses(&self) -> Arc<LogLossCounters> {
        Arc::clone(&self.losses)
    }

    fn enqueue(&self, entry: LogEntry) {
        let counter = match self.sender.try_send(entry) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(_)) => &self.losses.queue_full,
            Err(mpsc::error::TrySendError::Closed(_)) => &self.losses.writer_closed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[must_use]
pub fn start(state_db: std::sync::Arc<StateRuntime>) -> LogDbLayer {
    let (sender, receiver) = mpsc::channel(LOG_QUEUE_CAPACITY);
    let losses = Arc::new(LogLossCounters::default());
    tokio::spawn(run_inserter(
        Arc::clone(&state_db),
        receiver,
        Arc::clone(&losses),
    ));
    tokio::spawn(run_retention_cleanup(state_db));

    LogDbLayer { sender, losses }
}

impl<S> Layer<S> for LogDbLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &Attributes<'_>,
        id: &Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = SpanFieldVisitor::default();
        attrs.record(&mut visitor);

        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanLogContext {
                session_id: visitor.session_id,
            });
        }
    }

    fn on_record(
        &self,
        id: &Id,
        values: &Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = SpanFieldVisitor::default();
        values.record(&mut visitor);

        if visitor.session_id.is_none() {
            return;
        }

        if let Some(span) = ctx.span(id) {
            let mut extensions = span.extensions_mut();
            if let Some(log_context) = extensions.get_mut::<SpanLogContext>() {
                log_context.session_id = visitor.session_id;
            } else {
                extensions.insert(SpanLogContext {
                    session_id: visitor.session_id,
                });
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let metadata = event.metadata();
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let session_id = visitor
            .session_id
            .clone()
            .or_else(|| event_session_id(event, &ctx));

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| Duration::ZERO);
        let entry = LogEntry {
            ts: now.as_secs() as i64,
            ts_nanos: now.subsec_nanos() as i64,
            level: metadata.level().as_str().to_owned(),
            target: metadata.target().to_owned(),
            message: visitor.message,
            session_id,
            module_path: metadata.module_path().map(str::to_owned),
            file: metadata.file().map(str::to_owned),
            line: metadata.line().map(|line| line as i64),
        };

        self.enqueue(entry);
    }
}

#[derive(Clone, Debug, Default)]
struct SpanLogContext {
    session_id: Option<String>,
}

#[derive(Default)]
struct SpanFieldVisitor {
    session_id: Option<String>,
}

impl SpanFieldVisitor {
    fn record_field(&mut self, field: &Field, value: String) {
        if field.name() == "session_id" && self.session_id.is_none() {
            self.session_id = Some(value);
        }
    }
}

impl Visit for SpanFieldVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_field(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_field(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_field(field, value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_field(field, value.to_string());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_field(field, value.to_owned());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.record_field(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_field(field, format!("{value:?}"));
    }
}

fn event_session_id<S>(
    event: &Event<'_>,
    ctx: &tracing_subscriber::layer::Context<'_, S>,
) -> Option<String>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    let mut session_id = None;
    if let Some(scope) = ctx.event_scope(event) {
        for span in scope.from_root() {
            let extensions = span.extensions();
            if let Some(log_context) = extensions.get::<SpanLogContext>()
                && log_context.session_id.is_some()
            {
                session_id = log_context.session_id.clone();
            }
        }
    }
    session_id
}

async fn run_inserter(
    state_db: std::sync::Arc<StateRuntime>,
    mut receiver: mpsc::Receiver<LogEntry>,
    losses: Arc<LogLossCounters>,
) {
    let mut buffer = Vec::with_capacity(LOG_BATCH_SIZE);
    let mut ticker = tokio::time::interval(LOG_FLUSH_INTERVAL);
    loop {
        tokio::select! {
            maybe_entry = receiver.recv() => {
                if let Some(entry) = maybe_entry {
                    buffer.push(entry);
                    if buffer.len() >= LOG_BATCH_SIZE {
                        flush(&state_db, &mut buffer, &losses).await;
                    }
                } else {
                    flush(&state_db, &mut buffer, &losses).await;
                    break;
                }
            }
            _ = ticker.tick() => {
                flush(&state_db, &mut buffer, &losses).await;
            }
        }
    }
}

async fn flush(state_db: &StateRuntime, buffer: &mut Vec<LogEntry>, losses: &LogLossCounters) {
    if buffer.is_empty() {
        return;
    }
    if state_db.insert_logs(buffer).await.is_err() {
        losses
            .insert_failed
            .fetch_add(buffer.len() as u64, Ordering::Relaxed);
    }
    buffer.clear();
}

async fn run_retention_cleanup(state_db: std::sync::Arc<StateRuntime>) {
    let Some(cutoff) = arkret_canonical::Timestamp::now()
        .checked_sub(ChronoDuration::from_hours(24 * (LOG_RETENTION_DAYS)))
    else {
        return;
    };
    let _ = state_db.delete_logs_before(cutoff.as_second()).await;
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
    session_id: Option<String>,
}

impl MessageVisitor {
    fn record_field(&mut self, field: &Field, value: String) {
        if field.name() == "message" && self.message.is_none() {
            self.message = Some(value.clone());
        }
        if field.name() == "session_id" && self.session_id.is_none() {
            self.session_id = Some(value);
        }
    }
}

impl Visit for MessageVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_field(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_field(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_field(field, value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_field(field, value.to_string());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_field(field, value.to_owned());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.record_field(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_field(field, format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> LogEntry {
        LogEntry {
            ts: 1,
            ts_nanos: 0,
            level: "INFO".into(),
            target: "test".into(),
            message: None,
            session_id: None,
            module_path: None,
            file: None,
            line: None,
        }
    }

    #[tokio::test]
    async fn counts_queue_and_batch_losses_without_blocking_or_retrying() -> anyhow::Result<()> {
        let (sender, receiver) = mpsc::channel(1);
        let layer = LogDbLayer {
            sender,
            losses: Arc::default(),
        };
        let losses = layer.losses();
        layer.enqueue(entry());
        layer.enqueue(entry());
        drop(receiver);
        layer.enqueue(entry());

        let home = tempfile::tempdir()?;
        let db = StateRuntime::init(home.path().to_owned(), "test".into(), None).await?;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(home.path().join(crate::runtime::STATE_DB_FILENAME));
        let pool = sqlx::SqlitePool::connect_with(options).await?;
        sqlx::query(
            "CREATE TRIGGER fail_logs BEFORE INSERT ON logs BEGIN SELECT RAISE(ABORT, 'test'); END",
        )
        .execute(&pool)
        .await?;
        let mut batch = vec![entry(), entry()];
        flush(&db, &mut batch, &losses).await;
        assert!(batch.is_empty());
        sqlx::query("DROP TRIGGER fail_logs").execute(&pool).await?;
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(entry())?;
        drop(tx);
        run_inserter(db, rx, Arc::clone(&losses)).await;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM logs")
                .fetch_one(&pool)
                .await?,
            1
        );
        assert_eq!(
            losses.snapshot(),
            LogLossSnapshot {
                queue_full: 1,
                writer_closed: 1,
                insert_failed: 2
            }
        );
        Ok(())
    }
}
