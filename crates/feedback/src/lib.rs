use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use savfox_protocol::SessionId;
use savfox_protocol::protocol::SessionSource;
use tracing::field::Visit;
use tracing::{Event, Level};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::registry::LookupSpan;

const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
const SENTRY_DSN: &str = "https://16e47df1f53e9e013c69a959ecc60c0f@o4510988884377600.ingest.us.sentry.io/4510988887130113";
const UPLOAD_TIMEOUT_SECS: u64 = 10;
const FEEDBACK_TAGS_TARGET: &str = "feedback_tags";
const MAX_FEEDBACK_TAGS: usize = 64;

#[derive(Clone)]
pub struct SavfoxFeedback {
    inner: Arc<FeedbackInner>,
}

impl Default for SavfoxFeedback {
    fn default() -> Self {
        Self::new()
    }
}

impl SavfoxFeedback {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_MAX_BYTES)
    }

    pub(crate) fn with_capacity(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(FeedbackInner::new(max_bytes)),
        }
    }

    pub fn make_writer(&self) -> FeedbackMakeWriter {
        FeedbackMakeWriter {
            inner: self.inner.clone(),
        }
    }

    /// Returns a [`tracing_subscriber`] layer that captures full-fidelity logs into this feedback
    /// ring buffer.
    ///
    /// This is intended for initialization code so call sites don't have to duplicate the exact
    /// `fmt::layer()` configuration and filter logic.
    pub fn logger_layer<S>(&self) -> impl Layer<S> + Send + Sync + 'static
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        tracing_subscriber::fmt::layer()
            .with_writer(self.make_writer())
            .with_ansi(false)
            .with_target(false)
            // Capture everything, regardless of the caller's `RUST_LOG`, so feedback includes the
            // full trace when the user uploads a report.
            .with_filter(Targets::new().with_default(Level::TRACE))
    }

    /// Returns a [`tracing_subscriber`] layer that collects structured metadata for feedback.
    ///
    /// Events with `target: "feedback_tags"` are treated as key/value tags to attach to feedback
    /// uploads later.
    pub fn metadata_layer<S>(&self) -> impl Layer<S> + Send + Sync + 'static
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        FeedbackMetadataLayer {
            inner: self.inner.clone(),
        }
        .with_filter(Targets::new().with_target(FEEDBACK_TAGS_TARGET, Level::TRACE))
    }

    pub fn snapshot(&self, session_id: Option<SessionId>) -> SavfoxLogSnapshot {
        let bytes = {
            let guard = self.inner.ring.lock().expect("mutex poisoned");
            guard.snapshot_bytes()
        };
        let tags = {
            let guard = self.inner.tags.lock().expect("mutex poisoned");
            guard.clone()
        };
        SavfoxLogSnapshot {
            bytes,
            tags,
            session_id: session_id
                .map(|id| id.to_string())
                .unwrap_or("no-active-session-".to_string() + &SessionId::new().to_string()),
        }
    }
}

struct FeedbackInner {
    ring: Mutex<RingBuffer>,
    tags: Mutex<BTreeMap<String, String>>,
}

impl FeedbackInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            ring: Mutex::new(RingBuffer::new(max_bytes)),
            tags: Mutex::new(BTreeMap::new()),
        }
    }
}

#[derive(Clone)]
pub struct FeedbackMakeWriter {
    inner: Arc<FeedbackInner>,
}

impl<'a> MakeWriter<'a> for FeedbackMakeWriter {
    type Writer = FeedbackWriter;

    fn make_writer(&'a self) -> Self::Writer {
        FeedbackWriter {
            inner: self.inner.clone(),
        }
    }
}

pub struct FeedbackWriter {
    inner: Arc<FeedbackInner>,
}

impl Write for FeedbackWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.ring.lock().map_err(|_| io::ErrorKind::Other)?;
        guard.push_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RingBuffer {
    max: usize,
    buf: VecDeque<u8>,
}

impl RingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            max: capacity,
            buf: VecDeque::with_capacity(capacity),
        }
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        // If the incoming chunk is larger than capacity, keep only the trailing bytes.
        if data.len() >= self.max {
            self.buf.clear();
            let start = data.len() - self.max;
            self.buf.extend(data[start..].iter().copied());
            return;
        }

        // Evict from the front if we would exceed capacity.
        let needed = self.len() + data.len();
        if needed > self.max {
            let to_drop = needed - self.max;
            for _ in 0..to_drop {
                let _ = self.buf.pop_front();
            }
        }

        self.buf.extend(data.iter().copied());
    }

    fn snapshot_bytes(&self) -> Vec<u8> {
        self.buf.iter().copied().collect()
    }
}

pub struct SavfoxLogSnapshot {
    bytes: Vec<u8>,
    tags: BTreeMap<String, String>,
    pub session_id: String,
}

impl SavfoxLogSnapshot {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn save_to_temp_file(&self) -> io::Result<PathBuf> {
        let dir = std::env::temp_dir();
        let filename = format!("savfox-feedback-{}.log", self.session_id);
        let path = dir.join(filename);
        fs::write(&path, self.as_bytes())?;
        Ok(path)
    }

    /// Upload feedback to Sentry with optional attachments.
    pub fn upload_feedback(
        &self,
        classification: &str,
        reason: Option<&str>,
        include_logs: bool,
        rollout_path: Option<&std::path::Path>,
        session_source: Option<SessionSource>,
    ) -> Result<()> {
        use std::collections::BTreeMap;
        use std::str::FromStr;

        use sentry::protocol::{Attachment, Envelope, EnvelopeItem, Event, Level};
        use sentry::transports::DefaultTransportFactory;
        use sentry::types::Dsn;
        use sentry::{Client, ClientOptions};

        // Resolve requested attachments before creating a transport.
        let rollout = rollout_attachment(include_logs, rollout_path)?;

        // Build Sentry client
        let mut client_options = ClientOptions::new().transport(DefaultTransportFactory {});
        client_options.dsn =
            Some(Dsn::from_str(SENTRY_DSN).map_err(|e| anyhow!("invalid DSN: {e}"))?);
        let client = Client::from_config(client_options);

        let cli_version = env!("CARGO_PKG_VERSION");
        let mut tags = BTreeMap::from([
            (String::from("session_id"), self.session_id.to_string()),
            (String::from("classification"), classification.to_string()),
            (String::from("cli_version"), cli_version.to_string()),
        ]);
        if let Some(source) = session_source.as_ref() {
            tags.insert(String::from("session_source"), source.to_string());
        }
        if let Some(r) = reason {
            tags.insert(String::from("reason"), r.to_string());
        }

        let reserved = [
            "session_id",
            "classification",
            "cli_version",
            "session_source",
            "reason",
        ];
        for (key, value) in &self.tags {
            if reserved.contains(&key.as_str()) {
                continue;
            }
            if let Entry::Vacant(entry) = tags.entry(key.clone()) {
                entry.insert(value.clone());
            }
        }

        let level = match classification {
            "bug" | "bad_result" => Level::Error,
            _ => Level::Info,
        };

        let mut envelope = Envelope::new();
        let title = format!(
            "[{}]: Savfox session {}",
            display_classification(classification),
            self.session_id
        );

        let mut event = Event {
            level,
            message: Some(title.clone()),
            tags,
            ..Default::default()
        };
        if let Some(r) = reason {
            use sentry::protocol::{Exception, Values};

            event.exception = Values::from(vec![Exception {
                ty: title.clone(),
                value: Some(r.to_string()),
                ..Default::default()
            }]);
        }
        envelope.add_item(EnvelopeItem::Event(Box::new(event)));

        if include_logs {
            envelope.add_item(EnvelopeItem::Attachment(Attachment {
                buffer: self.bytes.clone(),
                filename: String::from("savfox-logs.log"),
                content_type: Some("text/plain".to_string()),
                ty: None,
            }));
        }

        if let Some(attachment) = rollout {
            envelope.add_item(EnvelopeItem::Attachment(attachment));
        }

        client.send_envelope(envelope);
        anyhow::ensure!(
            client.flush(Some(Duration::from_secs(UPLOAD_TIMEOUT_SECS))),
            "feedback queue did not flush in time, delivery is unconfirmed"
        );
        Ok(())
    }
}

fn rollout_attachment(
    include_logs: bool,
    path: Option<&std::path::Path>,
) -> Result<Option<sentry::protocol::Attachment>> {
    let Some(path) = path.filter(|_| include_logs) else {
        return Ok(None);
    };
    let file = fs::File::open(path).context("open requested feedback rollout")?;
    let (mut buffer, truncated) =
        rollout_tail(file, DEFAULT_MAX_BYTES as u64).context("read requested feedback rollout")?;
    let filename = if truncated && buffer.is_empty() {
        buffer = b"Rollout omitted because the snapshot has no complete records within the attachment limit.".to_vec();
        "rollout.omitted.txt".to_owned()
    } else if truncated {
        "rollout.truncated.jsonl".to_owned()
    } else {
        path.file_name().map_or_else(
            || "rollout.jsonl".to_owned(),
            |s| s.to_string_lossy().into_owned(),
        )
    };
    Ok(Some(sentry::protocol::Attachment {
        buffer,
        filename,
        content_type: Some("text/plain".to_owned()),
        ty: None,
    }))
}

// Take a snapshot of the current extent even if the session is still appending.
// Inspect the preceding byte so an exact line boundary keeps the entire record.
fn rollout_tail(mut input: impl Read + Seek, limit: u64) -> io::Result<(Vec<u8>, bool)> {
    let end = input.seek(SeekFrom::End(0))?;
    let start = end.saturating_sub(limit.saturating_add(1));
    input.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    input.take(end - start).read_to_end(&mut bytes)?;
    if end > limit {
        let skip = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        bytes.drain(..skip);
    }
    // A live writer can stop mid-record at the snapshot boundary. Keep a
    // complete final JSON value even when its newline hasn't been written yet.
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        let tail = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if serde_json::from_slice::<serde_json::Value>(&bytes[tail..]).is_err() {
            bytes.truncate(tail);
            return Ok((bytes, true));
        }
    }
    Ok((bytes, end > limit))
}

fn display_classification(classification: &str) -> String {
    match classification {
        "bug" => "Bug".to_string(),
        "bad_result" => "Bad result".to_string(),
        "good_result" => "Good result".to_string(),
        _ => "Other".to_string(),
    }
}

#[derive(Clone)]
struct FeedbackMetadataLayer {
    inner: Arc<FeedbackInner>,
}

impl<S> Layer<S> for FeedbackMetadataLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        // This layer is filtered by `Targets`, but keep the guard anyway in case it is used without
        // the filter.
        if event.metadata().target() != FEEDBACK_TAGS_TARGET {
            return;
        }

        let mut visitor = FeedbackTagsVisitor::default();
        event.record(&mut visitor);
        if visitor.tags.is_empty() {
            return;
        }

        let mut guard = self.inner.tags.lock().expect("mutex poisoned");
        for (key, value) in visitor.tags {
            if guard.len() >= MAX_FEEDBACK_TAGS && !guard.contains_key(&key) {
                continue;
            }
            guard.insert(key, value);
        }
    }
}

#[derive(Default)]
struct FeedbackTagsVisitor {
    tags: BTreeMap<String, String>,
}

impl Visit for FeedbackTagsVisitor {
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.tags
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    use super::*;

    #[test]
    fn rollout_tail_respects_record_boundaries() {
        let data = "one\n\u{4e8c}\nlast\n".as_bytes();
        let read = |limit| rollout_tail(io::Cursor::new(data), limit);
        assert_eq!(read(13).unwrap(), (data.to_vec(), false));
        assert_eq!(
            read(9).unwrap(),
            ("\u{4e8c}\nlast\n".as_bytes().to_vec(), true)
        );
        assert_eq!(read(8).unwrap(), (b"last\n".to_vec(), true));
        assert_eq!(read(4).unwrap(), (Vec::new(), true));
        assert_eq!(read(u64::MAX).unwrap(), (data.to_vec(), false));
        assert_eq!(
            rollout_tail(io::Cursor::new(b"oversized"), 4).unwrap(),
            (Vec::new(), true)
        );
    }

    #[test]
    fn rollout_tail_keeps_only_a_complete_final_record() {
        let completed = b"{\"result\":1}\n{\"result\":2}";
        let read =
            |data: &[u8]| rollout_tail(io::Cursor::new(data), u64::MAX).expect("read snapshot");
        assert_eq!(read(completed), (completed.to_vec(), false));
        let (bytes, truncated) = read(&completed[..completed.len() - 1]);
        assert!(truncated);
        assert_eq!(bytes, b"{\"result\":1}\n");
        assert_eq!(read(b"{\"result\":"), (Vec::new(), true));
        assert_eq!(
            rollout_tail(io::Cursor::new(completed), 12).expect("read bounded snapshot"),
            (b"{\"result\":2}".to_vec(), true)
        );
    }

    #[test]
    fn rollout_is_never_opened_without_consent() {
        let missing = std::env::temp_dir().join(SessionId::new().to_string());
        assert!(rollout_attachment(false, Some(&missing)).unwrap().is_none());
        assert!(rollout_attachment(true, Some(&missing)).is_err());
        assert!(rollout_attachment(true, None).unwrap().is_none());
    }

    #[test]
    fn ring_buffer_drops_front_when_full() {
        let fb = SavfoxFeedback::with_capacity(8);
        {
            let mut w = fb.make_writer().make_writer();
            w.write_all(b"abcdefgh").unwrap();
            w.write_all(b"ij").unwrap();
        }
        let snap = fb.snapshot(None);
        // Capacity 8: after writing 10 bytes, we should keep the last 8.
        pretty_assertions::assert_eq!(std::str::from_utf8(snap.as_bytes()).unwrap(), "cdefghij");
    }

    #[test]
    fn metadata_layer_records_tags_from_feedback_target() {
        let fb = SavfoxFeedback::new();
        let _guard = tracing_subscriber::registry()
            .with(fb.metadata_layer())
            .set_default();

        tracing::info!(target: FEEDBACK_TAGS_TARGET, model = "gpt-5", cached = true, "tags");

        let snap = fb.snapshot(None);
        pretty_assertions::assert_eq!(snap.tags.get("model").map(String::as_str), Some("gpt-5"));
        pretty_assertions::assert_eq!(snap.tags.get("cached").map(String::as_str), Some("true"));
    }
}
