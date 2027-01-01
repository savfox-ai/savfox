use std::collections::VecDeque;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use savfox_core::{find_archived_session_path_by_id_str, find_session_path_by_id_str};
use savfox_protocol::models::{ContentItem, ResponseItem};
use savfox_protocol::protocol::{EventMsg, RolloutItem, RolloutLine};
use savfox_server_protocol::{is_internal_session_message, normalize_session_label};
use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::session::{SessionEntry, SessionStore};
use crate::session_bridge::GatewayChannel;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistorySearch {
    query_id: String,
    text: String,
    before_index: Option<usize>,
}

impl HistorySearch {
    pub(crate) fn parse(value: &Value) -> Result<Self, &'static str> {
        let mut query: Self =
            serde_json::from_value(value.clone()).map_err(|_| "invalid history search")?;
        if query.query_id.trim().is_empty()
            || query.query_id.len() > 128
            || query.text.trim().is_empty()
            || query.text.len() > 512
        {
            return Err("history search requires a query_id (1-128 bytes) and text (1-512 bytes)");
        }
        query.text = query.text.to_lowercase();
        Ok(query)
    }
}

pub(crate) async fn build_history_payload(
    session_ref: &str,
    limit: usize,
    source_channel: Option<&str>,
    session_store: &Arc<SessionStore>,
    channel: &Arc<GatewayChannel>,
    principal: Option<&str>,
    search: Option<HistorySearch>,
) -> Value {
    let query_id = search.as_ref().map(|q| q.query_id.clone());
    let mut result = load_history_payload(
        session_ref,
        limit,
        source_channel,
        session_store,
        channel,
        principal,
        search,
    )
    .await;
    if let Some(id) = query_id {
        result["query_id"] = json!(id);
        if result.get("next_before_index").is_none() {
            result["next_before_index"] = Value::Null;
        }
    }
    result
}

async fn load_history_payload(
    session_ref: &str,
    limit: usize,
    source_channel: Option<&str>,
    session_store: &Arc<SessionStore>,
    channel: &Arc<GatewayChannel>,
    principal: Option<&str>,
    search: Option<HistorySearch>,
) -> Value {
    let entry = session_store.get(session_ref).await;

    let session_id = entry
        .as_ref()
        .map(|v| v.session_id.clone())
        .unwrap_or_else(|| session_ref.to_owned());

    let savfox_home = &channel.config().savfox_home;
    if channel
        .claude_runtime
        .authorize_session(principal, &session_id)
        .await
        .is_err()
    {
        return json!({"error":"Claude chat is outside your execution scope","messages":[]});
    }
    let rollout_path = match resolve_rollout_path(savfox_home, session_ref, entry.as_ref()).await {
        Ok(v) => v,
        Err(err) => {
            return json!({
                "session_ref": session_ref,
                "session_id": session_id,
                "session": entry.as_ref().and_then(|v| serde_json::to_value(v).ok()),
                "messages": [],
                "limit": limit,
                "error": err,
            });
        }
    };

    let Some(path) = rollout_path else {
        return json!({
            "session_ref": session_ref,
            "session_id": session_id,
            "session": entry.as_ref().and_then(|v| serde_json::to_value(v).ok()),
            "messages": [],
            "limit": limit,
            "note": "no rollout file found for this session yet",
        });
    };

    debug!("Loading rollout history from file: {}", path.display());
    let history_entry = entry.clone();
    let history_source = source_channel.map(str::to_owned);
    let history_path = path.clone();
    let searching = search.is_some();
    // Closing the receiver on request cancellation also stops a cold index scan.
    let (stop, guard) = tokio::sync::oneshot::channel();
    let page = tokio::task::spawn_blocking(move || {
        read_page(
            &history_path,
            limit,
            history_entry.as_ref(),
            history_source.as_deref(),
            search.as_ref(),
            Some(&stop),
        )
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
    drop(guard);
    match page {
        Ok(page) => {
            let messages = page.messages;
            let total = page.messages_total;
            debug!(
                "Successfully loaded rollout: rollout_items={}, messages={}",
                page.rollout_items,
                messages.len()
            );
            let mut payload = json!({
                "session_ref": session_ref,
                "session_id": session_id,
                "session": entry.as_ref().and_then(|v| serde_json::to_value(v).ok()),
                "rollout_path": path.to_string_lossy(),
                "rollout_items": page.rollout_items,
                "messages_total": total,
                "source_channel": source_channel,
                "messages": messages,
                "limit": limit,
            });
            if searching {
                payload["next_before_index"] = json!(page.next_before_index);
            }
            payload
        }
        Err(err) => {
            warn!(
                "Failed to load rollout history: path={}, error={}",
                path.display(),
                err
            );
            json!({
                "session_ref": session_ref,
                "session_id": session_id,
                "session": entry.as_ref().and_then(|v| serde_json::to_value(v).ok()),
                "rollout_path": path.to_string_lossy(),
                "messages": [],
                "limit": limit,
                "error": format!("failed to load rollout history: {err}"),
            })
        }
    }
}

struct HistoryPage {
    next_before_index: Option<usize>,
    messages: Vec<Value>,
    messages_total: usize,
    rollout_items: usize,
    #[cfg(test)]
    bytes_read: u64,
    #[cfg(test)]
    index_bytes: u64,
}

#[derive(Clone, Copy)]
struct Position {
    index: usize,
    offset: u64,
    length: usize,
}

#[derive(Default)]
struct RoleIndex {
    response: bool,
    positions: Vec<Position>,
}

impl RoleIndex {
    fn merge(&mut self, mut appended: Self) {
        if appended.response && !self.response {
            // A response supersedes the previously cached fallback events.
            *self = appended;
        } else if self.response == appended.response {
            self.positions.append(&mut appended.positions);
        }
    }

    fn push(&mut self, pos: Position, response: bool) {
        if response && !self.response {
            self.positions.clear();
            self.response = true;
        }
        if response == self.response {
            self.positions.push(pos);
        }
    }
}

// Cache offsets. A short suffix guards against a truncated file growing back between reads.
// Process lifetime is the projection version. A restart rebuilds from the JSONL.
#[derive(Default)]
struct HistoryIndex {
    users: RoleIndex,
    assistants: RoleIndex,
    items: usize,
    session: bool,
    length: u64,
    complete: bool,
    stamp: Option<std::fs::Metadata>,
    tail: Vec<u8>,
}

fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.created()
            .is_ok_and(|created| Some(created) == b.created().ok())
    }
}

struct HistoryReader {
    file: std::fs::File,
    bytes: u64,
}

impl HistoryReader {
    fn read_at(&mut self, start: u64, length: usize) -> std::io::Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; length];
        self.file.read_exact(&mut bytes)?;
        self.bytes += length as u64;
        Ok(bytes)
    }

    fn item(&mut self, pos: Position) -> std::io::Result<RolloutItem> {
        Ok(serde_json::from_slice::<RolloutLine>(&self.read_at(pos.offset, pos.length)?)?.item)
    }

    fn refresh(
        &mut self,
        idx: &mut HistoryIndex,
        stop: Option<&tokio::sync::oneshot::Sender<()>>,
    ) -> std::io::Result<()> {
        let stamp = self.file.metadata()?;
        let size = stamp.len();
        let reusable = idx.stamp.as_ref().is_some_and(|old| {
            same_file(old, &stamp)
                && ((idx.length < size && idx.complete)
                    || (idx.length == size
                        && old
                            .modified()
                            .is_ok_and(|t| Some(t) == stamp.modified().ok())))
        });
        let reusable = reusable
            && self.read_at(idx.length - idx.tail.len() as u64, idx.tail.len())? == idx.tail;
        if reusable && idx.length == size {
            return Ok(());
        }
        // Stage only new offsets. A cancellation, malformed replacement or I/O
        // error must not destroy the last complete index or partly replace a role.
        let mut staged = HistoryIndex::default();
        if reusable {
            staged.length = idx.length;
            staged.items = idx.items;
            staged.session = idx.session;
        }
        if staged.length < size {
            self.file.seek(SeekFrom::Start(staged.length))?;
            let mut reader = std::io::BufReader::new((&mut self.file).take(size - staged.length));
            let mut bytes = Vec::new();
            while staged.length < size {
                check_cancelled(stop)?;
                bytes.clear();
                let length = reader.read_until(b'\n', &mut bytes)?;
                if length == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                let pos = Position {
                    index: staged.items,
                    offset: staged.length,
                    length,
                };
                self.bytes += length as u64;
                staged.length += length as u64;
                staged.complete = bytes.ends_with(b"\n");
                if let Ok(line) = serde_json::from_slice::<RolloutLine>(&bytes) {
                    staged.session |= matches!(line.item, RolloutItem::SessionMeta(_));
                    staged.items += 1;
                    if let Some((role, _, source)) = history_message(&line.item) {
                        let target = if role == "user" {
                            &mut staged.users
                        } else {
                            &mut staged.assistants
                        };
                        target.push(pos, source != "event");
                    }
                }
            }
            let n = size.min(128);
            staged.tail = self.read_at(size - n, n as usize)?;
            staged.stamp = Some(stamp);
        }
        if !staged.session {
            return Err(std::io::Error::other(
                "failed to parse session ID from rollout file",
            ));
        }
        if reusable {
            idx.users.merge(staged.users);
            idx.assistants.merge(staged.assistants);
            idx.length = staged.length;
            idx.items = staged.items;
            idx.complete = staged.complete;
            idx.stamp = staged.stamp;
            idx.tail = staged.tail;
        } else {
            *idx = staged;
        }
        Ok(())
    }
}

fn check_cancelled(stop: Option<&tokio::sync::oneshot::Sender<()>>) -> std::io::Result<()> {
    if stop.is_some_and(|handle| handle.is_closed()) {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

// Serialize access only for the same rollout. Keep the registry lock out of
// file I/O and let cancelled requests leave the wait even during a cold scan.
struct HistoryRead<'a>(&'a Path);

static READERS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
static FINISHED: std::sync::Condvar = std::sync::Condvar::new();

impl<'a> HistoryRead<'a> {
    fn acquire(
        path: &'a Path,
        stop: Option<&tokio::sync::oneshot::Sender<()>>,
    ) -> std::io::Result<Self> {
        let mut active = READERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while active.iter().any(|p| p == path) {
            check_cancelled(stop)?;
            active = FINISHED
                .wait_timeout(active, std::time::Duration::from_millis(50))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        check_cancelled(stop)?;
        active.push(path.to_owned());
        Ok(Self(path))
    }
}

impl Drop for HistoryRead<'_> {
    fn drop(&mut self) {
        READERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|p| p != self.0);
        FINISHED.notify_all();
    }
}

fn with_index<T>(
    path: &Path,
    stop: Option<&tokio::sync::oneshot::Sender<()>>,
    read: impl FnOnce(&mut HistoryReader, &HistoryIndex) -> std::io::Result<T>,
) -> std::io::Result<T> {
    // Take ownership before doing I/O so unrelated sessions never wait on file reads.
    static CACHE: std::sync::Mutex<VecDeque<(PathBuf, HistoryIndex)>> =
        std::sync::Mutex::new(VecDeque::new());
    let _read = HistoryRead::acquire(path, stop)?;
    let mut reader = HistoryReader {
        file: std::fs::File::open(path)?,
        bytes: 0,
    };
    let mut idx = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .iter()
            .position(|(key, _)| key == path)
            .and_then(|i| cache.remove(i))
            .map(|(_, idx)| idx)
            .unwrap_or_default()
    };
    // Return the last complete index to the cache after either kind of failure.
    let result = reader
        .refresh(&mut idx, stop)
        .and_then(|()| read(&mut reader, &idx));
    // Bound retained memory even for a stream of distinct, very large rollouts.
    if idx.session
        && idx.users.positions.capacity() + idx.assistants.positions.capacity() <= 1_048_576
    {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|(key, _)| key != path);
        cache.push_front((path.to_owned(), idx));
        let mut remaining = 1_048_576usize;
        cache.truncate(32);
        cache.retain(|(_, idx)| {
            let slots = idx.users.positions.capacity() + idx.assistants.positions.capacity();
            if slots > remaining {
                return false;
            }
            remaining -= slots;
            true
        });
    }
    result
}

#[cfg(test)]
fn read_history_page(
    path: &Path,
    limit: usize,
    entry: Option<&SessionEntry>,
    source_channel: Option<&str>,
) -> std::io::Result<HistoryPage> {
    read_page(path, limit, entry, source_channel, None, None)
}

fn read_page(
    path: &Path,
    limit: usize,
    entry: Option<&SessionEntry>,
    source_channel: Option<&str>,
    search: Option<&HistorySearch>,
    stop: Option<&tokio::sync::oneshot::Sender<()>>,
) -> std::io::Result<HistoryPage> {
    let filter = source_channel
        .map(str::trim)
        .filter(|s| !s.is_empty() && (entry.is_some() || search.is_some()));
    with_index(path, stop, |reader, idx| {
        let mut messages = Vec::new();
        let before = search.and_then(|s| s.before_index).unwrap_or(usize::MAX);
        let user_end = idx
            .users
            .positions
            .partition_point(|pos| pos.index < before);
        let assistant_end = idx
            .assistants
            .positions
            .partition_point(|pos| pos.index < before);
        let mut users = idx.users.positions[..user_end]
            .iter()
            .enumerate()
            .rev()
            .peekable();
        let mut assistants = idx.assistants.positions[..assistant_end]
            .iter()
            .rev()
            .peekable();
        let mut examined = 0;
        let start_bytes = reader.bytes;
        let mut last = None;
        while messages.len() < limit {
            check_cancelled(stop)?;
            if search.is_some() && (examined >= 256 || reader.bytes - start_bytes >= 1_048_576) {
                break;
            }
            let (pos, provenance) = if filter.is_some()
                || users.peek().map(|(_, p)| p.index) > assistants.peek().map(|p| p.index)
            {
                let Some((i, pos)) = users.next() else {
                    break;
                };
                let provenance = entry.and_then(|e| e.provenance.get(i));
                (pos, provenance)
            } else {
                let Some(pos) = assistants.next() else {
                    break;
                };
                (pos, None)
            };
            examined += 1;
            last = Some(pos.index);
            if let Some(filter) = filter
                && !provenance.is_some_and(|p| p.channel.eq_ignore_ascii_case(filter))
            {
                continue;
            }
            let item = reader.item(*pos)?;
            let (role, text, source) = history_message(&item)
                .ok_or_else(|| std::io::Error::other("rollout changed during page read"))?;
            if search.is_some_and(|query| !text.to_lowercase().contains(&query.text)) {
                continue;
            }
            let mut message = json!({"index":pos.index,"role":role,"text":text,"source":source});
            if let Some(p) = provenance {
                message["provenance"] = serde_json::to_value(p)?;
            }
            messages.push(message);
        }
        messages.reverse();
        let more = users.peek().is_some() || (filter.is_none() && assistants.peek().is_some());
        Ok(HistoryPage {
            next_before_index: if more { last } else { None },
            messages,
            messages_total: idx.users.positions.len() + idx.assistants.positions.len(),
            rollout_items: idx.items,
            #[cfg(test)]
            bytes_read: reader.bytes,
            #[cfg(test)]
            index_bytes: start_bytes,
        })
    })
}

fn read_history_label(path: &Path) -> std::io::Result<Option<String>> {
    with_index(path, None, |reader, idx| {
        for &pos in &idx.users.positions {
            if let Some(("user", text, _)) = history_message(&reader.item(pos)?)
                && let Some(label) = normalize_session_label(&text)
            {
                return Ok(Some(label));
            }
        }
        Ok(None)
    })
}

fn history_message(item: &RolloutItem) -> Option<(&str, String, &'static str)> {
    match item {
        RolloutItem::ResponseItem(ResponseItem::Message { role, content, .. })
            if role == "user" || role == "assistant" =>
        {
            let text = content_text(content);
            if text.is_empty() || (role == "user" && is_internal_session_message(&text)) {
                None
            } else {
                Some((role, text, "response_item"))
            }
        }
        RolloutItem::Compacted(compacted) => {
            Some(("assistant", compacted.message.clone(), "compacted"))
        }
        RolloutItem::EventMsg(EventMsg::UserMessage(message))
            if !message.message.is_empty() && !is_internal_session_message(&message.message) =>
        {
            Some(("user", message.message.clone(), "event"))
        }
        RolloutItem::EventMsg(EventMsg::AgentMessage(message)) if !message.message.is_empty() => {
            Some(("assistant", message.message.clone(), "event"))
        }
        _ => None,
    }
}

pub(crate) fn session_file_to_store_value(savfox_home: &Path, path: &Path) -> String {
    let sessions_root = savfox_home.join("sessions");
    if let Ok(relative) = path.strip_prefix(&sessions_root) {
        // Remove .jsonl extension and return just the UUID
        let relative_str = relative.to_string_lossy().replace('\\', "/");
        relative_str
            .strip_suffix(".jsonl")
            .unwrap_or(&relative_str)
            .to_owned()
    } else {
        // If the path is absolute and doesn't match the sessions root,
        // try to extract just the UUID filename
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".jsonl"))
            .map(|s| s.to_owned())
            .unwrap_or_else(|| path.to_string_lossy().to_string())
    }
}

async fn resolve_rollout_path(
    savfox_home: &Path,
    session_ref: &str,
    entry: Option<&SessionEntry>,
) -> Result<Option<PathBuf>, String> {
    debug!("resolve_rollout_path called: session_ref={}", session_ref);

    if let Some(session_file) = entry.and_then(|v| v.session_file.as_deref()) {
        let path = PathBuf::from(session_file);
        let absolute = if path.is_absolute() {
            path
        } else {
            savfox_home
                .join("sessions")
                .join(format!("{session_file}.jsonl"))
        };
        debug!(
            "Trying session_file from entry: path={}",
            absolute.display()
        );
        if tokio::fs::try_exists(&absolute).await.unwrap_or(false) {
            debug!(
                "Found rollout file from session_file: {}",
                absolute.display()
            );
            return Ok(Some(absolute));
        }
    }

    let mut candidates = vec![session_ref.to_owned()];
    if let Some(existing) = entry {
        candidates.push(existing.session_id.clone());
        if let Some(thread_id) = &existing.core_thread_id {
            candidates.push(thread_id.clone());
        }
    }

    debug!("Searching for rollout with {:#?} candidate IDs", candidates);
    for candidate in candidates {
        // First, try direct lookup as UUID v7 filename
        if Uuid::parse_str(&candidate).is_ok() {
            let direct_path = savfox_home
                .join("sessions")
                .join(format!("{candidate}.jsonl"));
            debug!("Trying direct UUID v7 path: {}", direct_path.display());
            if tokio::fs::try_exists(&direct_path).await.unwrap_or(false) {
                debug!(
                    "Found rollout file by direct UUID lookup: {}",
                    direct_path.display()
                );
                return Ok(Some(direct_path));
            }
        }

        // Fall back to the old search methods for compatibility
        debug!("Searching for rollout with thread_id={}", candidate);
        if let Some(path) = find_session_path_by_id_str(savfox_home, &candidate)
            .await
            .map_err(|err| format!("failed to locate rollout by thread id: {err}"))?
        {
            debug!("Found rollout file: {}", path.display());
            return Ok(Some(path));
        }
        if let Some(path) = find_archived_session_path_by_id_str(savfox_home, &candidate)
            .await
            .map_err(|err| format!("failed to locate archived rollout by thread id: {err}"))?
        {
            debug!("Found archived rollout file: {}", path.display());
            return Ok(Some(path));
        }
    }

    debug!("No rollout file found for session_ref={}", session_ref);
    Ok(None)
}

pub(crate) async fn derive_session_label_from_history(
    session_ref: &str,
    session_store: &Arc<SessionStore>,
    channel: &Arc<GatewayChannel>,
) -> Option<String> {
    let entry = session_store.get(session_ref).await;
    let savfox_home = &channel.config().savfox_home;
    let rollout_path = resolve_rollout_path(savfox_home, session_ref, entry.as_ref())
        .await
        .ok()
        .flatten()?;
    tokio::task::spawn_blocking(move || read_history_label(&rollout_path))
        .await
        .ok()?
        .ok()?
}

fn content_text(content: &[ContentItem]) -> String {
    let mut buf = String::new();
    for item in content {
        let part = match item {
            ContentItem::InputText { text } | ContentItem::OutputText { text } => text.as_str(),
            ContentItem::InputImage { .. } => "",
        };
        if part.is_empty() {
            continue;
        }
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(part);
    }
    buf
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use savfox_protocol::models::{ContentItem, ResponseItem};
    use savfox_protocol::protocol::{
        AgentMessageEvent, CompactedItem, EventMsg, RolloutItem, RolloutLine, SessionMeta,
        SessionMetaLine, UserMessageEvent,
    };

    use super::{read_history_label, read_history_page};

    fn history_file(items: &[RolloutItem]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let meta = RolloutItem::SessionMeta(SessionMetaLine {
            meta: SessionMeta::default(),
            git: None,
        });
        for item in std::iter::once(&meta).chain(items) {
            writeln!(
                file,
                "{}",
                serde_json::to_string(&RolloutLine {
                    timestamp: "test".into(),
                    item: item.clone(),
                })
                .unwrap()
            )
            .unwrap();
        }
        file
    }

    #[tokio::test]
    async fn rollout_lookup_uses_core_thread_id_without_remote_thread_fallback() {
        let home = tempfile::tempdir().expect("tempdir");
        let sessions = home.path().join("sessions");
        tokio::fs::create_dir_all(&sessions)
            .await
            .expect("sessions directory");
        let mut entry = crate::session::SessionEntry::new();
        let logical_id = entry.session_id.clone();
        let core_id = uuid::Uuid::now_v7().to_string();
        let remote_id = uuid::Uuid::now_v7().to_string();
        let core_path = sessions.join(format!("{core_id}.jsonl"));
        let remote_path = sessions.join(format!("{remote_id}.jsonl"));
        tokio::fs::write(&core_path, b"")
            .await
            .expect("core rollout");
        tokio::fs::write(&remote_path, b"")
            .await
            .expect("unrelated remote-id rollout");
        entry.core_thread_id = Some(core_id);
        entry.remote_thread_id = Some(remote_id);
        assert_eq!(
            super::resolve_rollout_path(home.path(), &logical_id, Some(&entry))
                .await
                .expect("resolve core rollout"),
            Some(core_path)
        );
        entry.core_thread_id = None;
        assert_eq!(
            super::resolve_rollout_path(home.path(), &logical_id, Some(&entry))
                .await
                .expect("remote thread is not a core rollout candidate"),
            None
        );
    }

    // Run with --nocapture for timings. Use the production message projection
    // and index, and avoid timing assertions on shared CI machines.
    #[test]
    #[expect(
        clippy::print_stdout,
        reason = "report measured I/O to the test harness"
    )]
    fn history_search_measurements() {
        use std::collections::HashSet;
        use std::io::BufRead;
        use std::time::Instant;

        for (rows, with_images) in [(1_000, false), (10_000, false), (10_000, true)] {
            let items: Vec<_> = (0..rows)
                .map(|i| {
                    let text = if i == rows / 2 {
                        "needle".to_owned()
                    } else {
                        format!("row {i}")
                    };
                    let mut content = vec![ContentItem::InputText { text }];
                    if with_images && i % 100 == 99 {
                        // Synthetic data URIs with two distinct payloads.
                        let symbol = if i % 200 == 99 { "A" } else { "B" };
                        content.push(ContentItem::InputImage {
                            image_url: format!("data:image/png;base64,{}", symbol.repeat(32768)),
                        });
                    }
                    RolloutItem::ResponseItem(ResponseItem::Message {
                        id: None,
                        role: "user".to_owned(),
                        content,
                        end_turn: None,
                        phase: None,
                    })
                })
                .collect();
            let file = history_file(&items);
            let started = Instant::now();
            let (scanned, cold_bytes) = super::with_index(file.path(), None, |reader, index| {
                for (i, pos) in index.users.positions.iter().rev().enumerate() {
                    let item = reader.item(*pos)?;
                    if super::history_message(&item)
                        .is_some_and(|(_, text, _)| text.contains("needle"))
                    {
                        return Ok((i + 1, reader.bytes));
                    }
                }
                Err(std::io::Error::other("missing search result"))
            })
            .unwrap();
            let first_us = started.elapsed().as_micros();
            assert_eq!(scanned, rows / 2);
            let page = read_history_page(file.path(), 20, None, None).unwrap();
            assert_eq!(page.messages.len(), 20);
            let mut unique = HashSet::new();
            let mut image_bytes = 0;
            let mut duplicate_bytes = 0;
            for line in std::io::BufReader::new(file.reopen().unwrap()).lines() {
                let record: RolloutLine = serde_json::from_str(&line.unwrap()).unwrap();
                if let RolloutItem::ResponseItem(ResponseItem::Message { content, .. }) =
                    record.item
                {
                    for part in content {
                        if let ContentItem::InputImage { image_url } = part {
                            let size = image_url.len();
                            image_bytes += size;
                            if !unique.insert(image_url) {
                                duplicate_bytes += size;
                            }
                        }
                    }
                }
            }
            if with_images {
                assert_eq!(duplicate_bytes * 100, image_bytes * 98);
            } else {
                assert_eq!(image_bytes, 0);
            }
            println!(
                "rows={rows} first_us={first_us} cold_read={cold_bytes} page20_read={} file_bytes={} image_bytes={image_bytes} duplicate_bytes={duplicate_bytes}",
                page.bytes_read,
                file.as_file().metadata().unwrap().len()
            );
        }
    }

    #[test]
    fn history_search_paginates_empty_windows_and_honors_cancellation() {
        let row = |message: &str| {
            RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
                message: message.to_owned(),
            }))
        };
        let mut rows = vec![row("中文 Needle"), row("中文 NEEDLE")];
        rows.extend(vec![row("other"); 256]);
        let file = history_file(&rows);
        let mut query =
            super::HistorySearch::parse(&serde_json::json!({"query_id":"q", "text":"中文 needle"}))
                .unwrap();
        let page = |q: &super::HistorySearch| {
            super::read_page(file.path(), 1, None, None, Some(q), None).unwrap()
        };
        let first = page(&query);
        assert!(first.messages.is_empty());
        assert!(first.next_before_index.is_some());
        query.before_index = first.next_before_index;
        let second = page(&query);
        assert_eq!(second.messages[0]["text"], "中文 NEEDLE");
        query.before_index = second.next_before_index;
        let final_page = page(&query);
        assert_eq!(final_page.messages[0]["text"], "中文 Needle");
        assert!(final_page.next_before_index.is_none());
        let (stop, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        assert!(
            matches!(super::read_page(file.path(), 1, None, None, Some(&query), Some(&stop)), Err(e) if e.kind() == std::io::ErrorKind::Interrupted)
        );
        assert!(
            super::HistorySearch::parse(&serde_json::json!({"query_id":"q", "text":"  "})).is_err()
        );
    }

    #[test]
    fn concurrent_history_pages_share_one_scan_and_waiters_can_cancel() {
        let event = RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
            message: "answer".into(),
        }));
        let file = history_file(&vec![event; 1000]);
        let path = file.path();
        let barrier = std::sync::Barrier::new(8);
        let cold_reads = std::thread::scope(|scope| {
            let requests: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        read_history_page(path, 1, None, None).unwrap().index_bytes
                    })
                })
                .collect();
            requests
                .into_iter()
                .map(|task| task.join().unwrap())
                .filter(|bytes| *bytes > 4096)
                .count()
        });
        assert_eq!(cold_reads, 1);
        let _active = super::HistoryRead::acquire(path, None).unwrap();
        let (stop, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        assert!(
            matches!(super::HistoryRead::acquire(path, Some(&stop)), Err(e) if e.kind() == std::io::ErrorKind::Interrupted)
        );
        assert!(super::HistoryRead::acquire(&path.with_extension("other"), None).is_ok());
    }

    #[test]
    fn failed_refresh_keeps_previous_offsets_for_a_restored_append() {
        let event = RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
            message: "answer".into(),
        }));
        let file = history_file(&vec![event.clone(); 1000]);
        let path = file.path();
        let cold = read_history_page(path, 1, None, None).unwrap();
        let mut bytes = std::fs::read(path).unwrap();
        assert!(cold.index_bytes >= bytes.len() as u64);
        std::fs::write(path, b"incomplete").unwrap();
        assert!(read_history_page(path, 1, None, None).is_err());

        writeln!(
            bytes,
            "{}",
            serde_json::to_string(&RolloutLine {
                timestamp: "test".into(),
                item: event,
            })
            .unwrap()
        )
        .unwrap();
        std::fs::write(path, bytes).unwrap();
        let restored = read_history_page(path, 1, None, None).unwrap();
        assert_eq!(restored.messages_total, 1001);
        assert!(restored.index_bytes < 1024);
        assert!(restored.bytes_read > restored.index_bytes);
    }

    #[test]
    #[expect(
        clippy::print_stdout,
        reason = "report measured I/O to the test harness"
    )]
    fn history_page_io_depends_on_page_size_after_indexing() {
        let event = RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
            message: "answer".into(),
        }));
        for size in [1000, 10000] {
            let mut file = history_file(&vec![event.clone(); size]);
            let length = file.as_file().metadata().unwrap().len();
            let cold = read_history_page(file.path(), 20, None, None).unwrap();
            let hot = read_history_page(file.path(), 20, None, None).unwrap();
            assert_eq!(cold.messages, hot.messages);
            assert_eq!(hot.messages_total, size);
            assert!(hot.bytes_read < 4096);
            let response = RolloutItem::Compacted(CompactedItem {
                message: "latest".into(),
                replacement_history: None,
            });
            writeln!(
                file,
                "{}",
                serde_json::to_string(&RolloutLine {
                    timestamp: "test".into(),
                    item: response
                })
                .unwrap()
            )
            .unwrap();
            let appended = read_history_page(file.path(), 20, None, None).unwrap();
            assert_eq!(appended.messages_total, 1);
            assert_eq!(appended.messages[0]["text"], "latest");
            assert!(appended.bytes_read < 1024);
            println!(
                "rows={size} old={} cold={} hot={} append={}",
                length * 2,
                cold.bytes_read,
                hot.bytes_read,
                appended.bytes_read
            );
            file.as_file().set_len(length).unwrap();
            assert_eq!(
                read_history_page(file.path(), 20, None, None)
                    .unwrap()
                    .messages,
                cold.messages
            );
            let replacement = history_file(std::slice::from_ref(&event));
            std::fs::copy(replacement.path(), file.path()).unwrap();
            assert_eq!(
                read_history_page(file.path(), 20, None, None)
                    .unwrap()
                    .messages_total,
                1
            );
        }
    }

    #[test]
    fn streaming_tail_preserves_fallback_counts_and_source_filtering() {
        let mut items = Vec::new();
        for index in 0..100 {
            items.push(RolloutItem::EventMsg(EventMsg::UserMessage(
                UserMessageEvent {
                    message: format!("question {index}"),
                    images: None,
                    local_images: vec![],
                    text_elements: vec![],
                },
            )));
            items.push(RolloutItem::EventMsg(EventMsg::AgentMessage(
                AgentMessageEvent {
                    message: "fallback must be suppressed".into(),
                },
            )));
            items.push(RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "assistant".into(),
                content: vec![ContentItem::OutputText {
                    text: format!("answer {index}"),
                }],
                end_turn: None,
                phase: None,
            }));
        }
        let mut file = history_file(&items);
        writeln!(file, "invalid json").unwrap();
        let page = super::read_history_page(file.path(), 3, None, None).unwrap();
        assert_eq!(
            page.messages,
            vec![
                serde_json::json!({"index":297,"role":"assistant","text":"answer 98","source":"response_item"}),
                serde_json::json!({"index":298,"role":"user","text":"question 99","source":"event"}),
                serde_json::json!({"index":300,"role":"assistant","text":"answer 99","source":"response_item"}),
            ]
        );
        assert_eq!(page.messages_total, 200);
        assert_eq!(page.rollout_items, items.len() + 1);
        assert_eq!(
            read_history_label(file.path()).unwrap().as_deref(),
            Some("question 0")
        );
        let mut entry = crate::session::SessionEntry::new();
        for index in 0..100 {
            entry
                .provenance
                .push(crate::session::SessionMessageProvenance {
                    channel: if index % 2 == 0 {
                        "telegram:a".into()
                    } else {
                        "discord:b".into()
                    },
                    user_id: "user".into(),
                    name: "User".into(),
                    timestamp: index,
                    origin: Default::default(),
                    visibility: Default::default(),
                    channel_config_id: None,
                    account_id: None,
                    realm_id: None,
                    strand_id: None,
                    event_id: None,
                    sender_did: None,
                    sender_kind: None,
                });
        }
        let filtered =
            super::read_history_page(file.path(), 2, Some(&entry), Some("TeLeGrAm:a")).unwrap();
        assert_eq!(filtered.messages_total, 200);
        assert_eq!(filtered.messages.len(), 2);
        assert_eq!(filtered.messages[0]["text"], "question 96");
        assert_eq!(filtered.messages[1]["text"], "question 98");
        let query = super::HistorySearch::parse(
            &serde_json::json!({"query_id":"source", "text":"question 9"}),
        )
        .unwrap();
        let matches = super::read_page(
            file.path(),
            2,
            Some(&entry),
            Some("TeLeGrAm:a"),
            Some(&query),
            None,
        )
        .unwrap();
        assert_eq!(matches.messages, filtered.messages);
        // Missing session metadata must not silently widen a channel-scoped search.
        let unscoped = super::read_page(file.path(), 2, None, None, Some(&query), None).unwrap();
        assert_eq!(unscoped.messages.len(), 2);
        let unknown =
            super::read_page(file.path(), 2, None, Some("telegram:a"), Some(&query), None).unwrap();
        assert!(unknown.messages.is_empty());
        assert!(
            super::read_history_page(file.path(), 0, Some(&entry), None)
                .unwrap()
                .messages
                .is_empty()
        );
    }

    #[test]
    fn projection_keeps_user_event_when_response_items_only_have_assistant() {
        let items = vec![
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                message: "write rust hello world".to_owned(),
                images: Some(vec![]),
                local_images: vec![],
                text_elements: vec![],
            })),
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "assistant".to_owned(),
                content: vec![ContentItem::OutputText {
                    text: "Sure, here's the code".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
            RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
                message: "fallback assistant event".to_owned(),
            })),
        ];

        let file = history_file(&items);
        let messages = read_history_page(file.path(), 10, None, None)
            .unwrap()
            .messages;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["text"], "write rust hello world");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["text"], "Sure, here's the code");
        assert_eq!(
            read_history_label(file.path()).unwrap().as_deref(),
            Some("write rust hello world")
        );
    }

    #[test]
    fn projection_prefers_response_users_for_both_page_and_label() {
        let items = vec![
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                message: "event user must be suppressed".into(),
                images: None,
                local_images: vec![],
                text_elements: vec![],
            })),
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: "question".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "assistant".to_owned(),
                content: vec![ContentItem::OutputText {
                    text: "answer".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
        ];

        let file = history_file(&items);
        let messages = read_history_page(file.path(), 10, None, None)
            .unwrap()
            .messages;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["text"], "question");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["text"], "answer");
        assert_eq!(
            read_history_label(file.path()).unwrap().as_deref(),
            Some("question")
        );
    }

    #[test]
    fn projection_keeps_event_history_and_compacted_assistant_precedence() {
        let mut items = vec![
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                message: "event question".into(),
                images: None,
                local_images: vec![],
                text_elements: vec![],
            })),
            RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
                message: "event answer".into(),
            })),
        ];
        let file = history_file(&items);
        let page = read_history_page(file.path(), 10, None, None).unwrap();
        assert_eq!(
            page.messages,
            vec![
                serde_json::json!({"index":1,"role":"user","text":"event question","source":"event"}),
                serde_json::json!({"index":2,"role":"assistant","text":"event answer","source":"event"}),
            ]
        );
        items.push(RolloutItem::Compacted(CompactedItem {
            message: "compacted answer".into(),
            replacement_history: None,
        }));
        let file = history_file(&items);
        let page = read_history_page(file.path(), 10, None, None).unwrap();
        assert_eq!(
            page.messages,
            vec![
                serde_json::json!({"index":1,"role":"user","text":"event question","source":"event"}),
                serde_json::json!({"index":3,"role":"assistant","text":"compacted answer","source":"compacted"}),
            ]
        );
        assert_eq!(
            read_history_label(file.path()).unwrap().as_deref(),
            Some("event question")
        );
    }

    #[test]
    fn projection_filters_internal_prefix_messages() {
        let items = vec![
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: "# AGENTS.md instructions for /repo".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: "<environment_context>\nctx\n</environment_context>".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: "actual user question".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "assistant".to_owned(),
                content: vec![ContentItem::OutputText {
                    text: "answer".to_owned(),
                }],
                end_turn: None,
                phase: None,
            }),
        ];

        let file = history_file(&items);
        let messages = read_history_page(file.path(), 10, None, None)
            .unwrap()
            .messages;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["text"], "actual user question");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(
            read_history_label(file.path()).unwrap().as_deref(),
            Some("actual user question")
        );
    }

    #[test]
    fn streaming_label_prefers_first_meaningful_user_message() {
        let items = [
            ("assistant", "hello"),
            ("user", "   "),
            ("user", "First valid label message"),
            ("user", "Other"),
        ]
        .into_iter()
        .map(|(role, text)| {
            RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: role.into(),
                content: vec![if role == "user" {
                    ContentItem::InputText { text: text.into() }
                } else {
                    ContentItem::OutputText { text: text.into() }
                }],
                end_turn: None,
                phase: None,
            })
        })
        .collect::<Vec<_>>();
        let file = history_file(&items);
        let label = read_history_label(file.path()).unwrap();
        assert_eq!(label.as_deref(), Some("First valid label message"));
    }
}
