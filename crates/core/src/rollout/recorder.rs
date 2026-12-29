//! Persist Savfox session rollouts (.jsonl) so sessions can be replayed or inspected later.

use std::fs::{
    File, {self},
};
use std::io::Error as IoError;
use std::path::{Path, PathBuf};

use jiff::Timestamp as RolloutTimestamp;
use savfox_protocol::SessionId;
use savfox_protocol::dynamic_tools::DynamicToolSpec;
use savfox_protocol::models::BaseInstructions;
use savfox_protocol::protocol::{
    InitialHistory, ResumedHistory, RolloutItem, RolloutLine, SessionMeta, SessionMetaLine,
    SessionModel, SessionSource,
};
use savfox_state_db::SessionMetadataBuilder;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{
    Sender, {self},
};
use tokio::sync::oneshot;
use tracing::{info, warn};

use super::list::{
    Cursor, SessionListConfig, SessionSortKey, SessionsPage, get_sessions, get_sessions_in_root,
};
use super::policy::is_persisted_response_item;
use super::{ARCHIVED_SESSIONS_SUBDIR, SESSIONS_SUBDIR, metadata};
use crate::config::Config;
use crate::default_client::originator;
use crate::git_info::collect_git_info;
use crate::state_db::StateDbHandle;
use crate::{path_utils, state_db};

/// Records all [`ResponseItem`]s for a session and flushes them to disk after
/// every update.
///
/// Rollouts are recorded as JSONL and can be inspected with tools such as:
///
/// ```ignore
/// $ jq -C . ~/.savfox/sessions/01958648-1234-7000-8000-000000000001.jsonl
/// $ fx ~/.savfox/sessions/01958648-1234-7000-8000-000000000001.jsonl
/// ```
#[derive(Clone)]
pub struct RolloutRecorder {
    tx: Sender<RolloutCmd>,
    pub(crate) rollout_path: PathBuf,
    state_db: Option<StateDbHandle>,
}

#[derive(Clone)]
pub enum RolloutRecorderParams {
    Create {
        conversation_id: SessionId,
        forked_from_id: Option<SessionId>,
        source: SessionSource,
        base_instructions: BaseInstructions,
        dynamic_tools: Vec<DynamicToolSpec>,
    },
    Resume {
        path: PathBuf,
    },
}

enum RolloutCmd {
    AddItems(Vec<RolloutItem>),
    /// Ensure all prior writes are processed; respond when flushed.
    Flush {
        ack: oneshot::Sender<()>,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

impl RolloutRecorderParams {
    #[must_use]
    pub fn new(
        conversation_id: SessionId,
        forked_from_id: Option<SessionId>,
        source: SessionSource,
        base_instructions: BaseInstructions,
        dynamic_tools: Vec<DynamicToolSpec>,
    ) -> Self {
        Self::Create {
            conversation_id,
            forked_from_id,
            source,
            base_instructions,
            dynamic_tools,
        }
    }

    #[must_use]
    pub fn resume(path: PathBuf) -> Self {
        Self::Resume { path }
    }
}

impl RolloutRecorder {
    /// List sessions (rollout files) under the provided Savfox home directory.
    pub async fn list_sessions(
        savfox_home: &Path,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: SessionSortKey,
        allowed_sources: &[SessionSource],
        model_providers: Option<&[String]>,
        default_provider: &str,
    ) -> std::io::Result<SessionsPage> {
        let stage = "list_sessions";
        let page = get_sessions(
            savfox_home,
            page_size,
            cursor,
            sort_key,
            allowed_sources,
            model_providers,
            default_provider,
        )
        .await?;

        // TODO(jif): drop after sqlite migration phase 1
        let state_db_ctx = state_db::open_if_present(savfox_home, default_provider).await;
        if let Some(db_ids) = state_db::list_session_ids_db(
            state_db_ctx.as_deref(),
            savfox_home,
            page_size,
            cursor,
            sort_key,
            allowed_sources,
            model_providers,
            false,
            stage,
        )
        .await
        {
            if page.items.len() != db_ids.len() {
                state_db::record_discrepancy(stage, "bad_len");
                return Ok(page);
            }
            for (id, item) in db_ids.iter().zip(page.items.iter()) {
                if !item.path.display().to_string().contains(&id.to_string()) {
                    state_db::record_discrepancy(stage, "bad_id");
                }
            }
        }
        Ok(page)
    }

    /// List archived sessions (rollout files) under the archived sessions directory.
    pub async fn list_archived_sessions(
        savfox_home: &Path,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: SessionSortKey,
        allowed_sources: &[SessionSource],
        model_providers: Option<&[String]>,
        default_provider: &str,
    ) -> std::io::Result<SessionsPage> {
        let stage = "list_archived_sessions";
        let root = savfox_home.join(ARCHIVED_SESSIONS_SUBDIR);
        let page = get_sessions_in_root(
            root,
            page_size,
            cursor,
            sort_key,
            SessionListConfig {
                allowed_sources,
                model_providers,
                default_provider,
            },
        )
        .await?;

        // TODO(jif): drop after sqlite migration phase 1
        let state_db_ctx = state_db::open_if_present(savfox_home, default_provider).await;
        if let Some(db_ids) = state_db::list_session_ids_db(
            state_db_ctx.as_deref(),
            savfox_home,
            page_size,
            cursor,
            sort_key,
            allowed_sources,
            model_providers,
            true,
            stage,
        )
        .await
        {
            if page.items.len() != db_ids.len() {
                state_db::record_discrepancy(stage, "bad_len");
                return Ok(page);
            }
            for (id, item) in db_ids.iter().zip(page.items.iter()) {
                if !item.path.display().to_string().contains(&id.to_string()) {
                    state_db::record_discrepancy(stage, "bad_id");
                }
            }
        }
        Ok(page)
    }

    /// Find the newest recorded session path, optionally filtering to a matching cwd.
    #[allow(clippy::too_many_arguments)]
    pub async fn find_latest_session_path(
        savfox_home: &Path,
        page_size: usize,
        cursor: Option<&Cursor>,
        sort_key: SessionSortKey,
        allowed_sources: &[SessionSource],
        model_providers: Option<&[String]>,
        default_provider: &str,
        filter_cwd: Option<&Path>,
    ) -> std::io::Result<Option<PathBuf>> {
        let mut cursor = cursor.cloned();
        loop {
            let page = Self::list_sessions(
                savfox_home,
                page_size,
                cursor.as_ref(),
                sort_key,
                allowed_sources,
                model_providers,
                default_provider,
            )
            .await?;
            if let Some(path) = select_resume_path(&page, filter_cwd) {
                return Ok(Some(path));
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(None);
            }
        }
    }

    /// Attempt to create a new [`RolloutRecorder`]. If the sessions directory
    /// cannot be created or the rollout file cannot be opened we return the
    /// error so the caller can decide whether to disable persistence.
    pub async fn new(
        config: &Config,
        params: RolloutRecorderParams,
        state_db_ctx: Option<StateDbHandle>,
        state_builder: Option<SessionMetadataBuilder>,
    ) -> std::io::Result<Self> {
        let (file, rollout_path, meta) = match params {
            RolloutRecorderParams::Create {
                conversation_id,
                forked_from_id,
                source,
                base_instructions,
                dynamic_tools,
            } => {
                let LogFileInfo {
                    file,
                    path,
                    conversation_id: session_id,
                    timestamp,
                } = create_log_file(&config.savfox_home, conversation_id)?;

                let timestamp = timestamp.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

                (
                    tokio::fs::File::from_std(file),
                    path,
                    Some(SessionMeta {
                        id: session_id,
                        forked_from_id,
                        timestamp,
                        cwd: config.cwd.clone(),
                        originator: originator().value,
                        cli_version: env!("CARGO_PKG_VERSION").to_owned(),
                        source,
                        model: Some(SessionModel {
                            provider: config.model_provider_id.clone(),
                            model_slug: config.model.clone().unwrap_or_default(),
                        }),
                        model_provider: None,
                        base_instructions: Some(base_instructions),
                        dynamic_tools: if dynamic_tools.is_empty() {
                            None
                        } else {
                            Some(dynamic_tools)
                        },
                    }),
                )
            }
            RolloutRecorderParams::Resume { path } => (
                tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .await?,
                path,
                None,
            ),
        };

        // Clone the cwd for the spawned task to collect git info asynchronously
        let cwd = config.cwd.clone();

        // A reasonably-sized bounded channel. If the buffer fills up the send
        // future will yield, which is fine – we only need to ensure we do not
        // perform *blocking* I/O on the caller's session.
        let (tx, rx) = mpsc::channel::<RolloutCmd>(256);

        // Spawn a Tokio task that owns the file handle and performs async
        // writes. Using `tokio::fs::File` keeps everything on the async I/O
        // driver instead of blocking the runtime.
        tokio::task::spawn(rollout_writer(
            file,
            rx,
            meta,
            cwd,
            rollout_path.clone(),
            state_db_ctx.clone(),
            state_builder,
            config.model_provider_id.clone(),
        ));

        Ok(Self {
            tx,
            rollout_path,
            state_db: state_db_ctx,
        })
    }

    #[must_use]
    pub fn rollout_path(&self) -> &Path {
        self.rollout_path.as_path()
    }

    #[must_use]
    pub fn state_db(&self) -> Option<StateDbHandle> {
        self.state_db.clone()
    }

    pub(crate) async fn record_items(&self, items: &[RolloutItem]) -> std::io::Result<()> {
        let mut filtered = Vec::new();
        for item in items {
            // Note that function calls may look a bit strange if they are
            // "fully qualified MCP tool calls," so we could consider
            // reformatting them in that case.
            if is_persisted_response_item(item) {
                filtered.push(item.clone());
            }
        }
        if filtered.is_empty() {
            return Ok(());
        }
        self.tx
            .send(RolloutCmd::AddItems(filtered))
            .await
            .map_err(|e| IoError::other(format!("failed to queue rollout items: {e}")))
    }

    /// Flush all queued writes and wait until they are committed by the writer task.
    pub async fn flush(&self) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Flush { ack: tx })
            .await
            .map_err(|e| IoError::other(format!("failed to queue rollout flush: {e}")))?;
        rx.await
            .map_err(|e| IoError::other(format!("failed waiting for rollout flush: {e}")))
    }

    pub(crate) async fn load_rollout_items(
        path: &Path,
    ) -> std::io::Result<(Vec<RolloutItem>, Option<SessionId>, usize)> {
        info!("Resuming rollout from {path:?}");
        let text = tokio::fs::read_to_string(path).await?;
        if text.trim().is_empty() {
            return Err(IoError::other("empty session file"));
        }

        let mut items: Vec<RolloutItem> = Vec::new();
        let mut session_id: Option<SessionId> = None;
        let mut parse_errors = 0usize;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let raw_line: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    warn!("failed to parse line as JSON: {line:?}, error: {e}");
                    parse_errors = parse_errors.saturating_add(1);
                    continue;
                }
            };
            let v = raw_line;

            // Parse the rollout line structure
            match serde_json::from_value::<RolloutLine>(v.clone()) {
                Ok(rollout_line) => match rollout_line.item {
                    RolloutItem::SessionMeta(session_meta_line) => {
                        // Use the FIRST SessionMeta encountered in the file as the canonical
                        // session id and main session information. Keep all items intact.
                        if session_id.is_none() {
                            session_id = Some(session_meta_line.meta.id);
                        }
                        items.push(RolloutItem::SessionMeta(session_meta_line));
                    }
                    RolloutItem::ResponseItem(item) => {
                        items.push(RolloutItem::ResponseItem(item));
                    }
                    RolloutItem::Compacted(item) => {
                        items.push(RolloutItem::Compacted(item));
                    }
                    RolloutItem::TurnContext(item) => {
                        items.push(RolloutItem::TurnContext(item));
                    }
                    RolloutItem::EventMsg(_ev) => {
                        items.push(RolloutItem::EventMsg(_ev));
                    }
                },
                Err(e) => {
                    warn!("failed to parse rollout line: {e}");
                    parse_errors = parse_errors.saturating_add(1);
                }
            }
        }

        tracing::debug!(
            "Resumed rollout with {} items, session ID: {:?}, parse errors: {}",
            items.len(),
            session_id,
            parse_errors,
        );
        Ok((items, session_id, parse_errors))
    }

    pub async fn get_rollout_history(path: &Path) -> std::io::Result<InitialHistory> {
        Ok(Self::get_rollout_history_with_parse_errors(path).await?.0)
    }

    /// Also report skipped records to callers that restore security-sensitive settings.
    pub async fn get_rollout_history_with_parse_errors(
        path: &Path,
    ) -> std::io::Result<(InitialHistory, usize)> {
        let (items, session_id, parse_errors) = Self::load_rollout_items(path).await?;
        let conversation_id = session_id
            .ok_or_else(|| IoError::other("failed to parse session ID from rollout file"))?;

        if items.is_empty() {
            return Ok((InitialHistory::New, parse_errors));
        }

        info!("Resumed rollout successfully from {path:?}");
        Ok((
            InitialHistory::Resumed(ResumedHistory {
                conversation_id,
                history: items,
                rollout_path: path.to_path_buf(),
            }),
            parse_errors,
        ))
    }

    pub async fn shutdown(&self) -> std::io::Result<()> {
        let (tx_done, rx_done) = oneshot::channel();
        match self.tx.send(RolloutCmd::Shutdown { ack: tx_done }).await {
            Ok(_) => rx_done
                .await
                .map_err(|e| IoError::other(format!("failed waiting for rollout shutdown: {e}"))),
            Err(e) => {
                warn!("failed to send rollout shutdown command: {e}");
                Err(IoError::other(format!(
                    "failed to send rollout shutdown command: {e}"
                )))
            }
        }
    }
}

struct LogFileInfo {
    /// Opened file handle to the rollout file.
    file: File,

    /// Full path to the rollout file.
    path: PathBuf,

    /// Session ID (also embedded in filename).
    conversation_id: SessionId,

    /// Timestamp for the start of the session.
    timestamp: RolloutTimestamp,
}

fn create_log_file(home: &Path, conversation_id: SessionId) -> std::io::Result<LogFileInfo> {
    // Resolve ~/.savfox/sessions and create it if missing.
    let timestamp = RolloutTimestamp::now();
    let dir = home.join(SESSIONS_SUBDIR);
    let mut directory = fs::DirBuilder::new();
    directory.recursive(true);
    let mut options = fs::OpenOptions::new();
    // Set modes at creation so existing user-managed permissions are preserved.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        directory.mode(0o700);
        options.mode(0o600);
    }
    directory.create(&dir)?;

    // Use UUID v7 as the filename (UUID v7 already embeds timestamp)
    let filename = format!("{conversation_id}.jsonl");

    let path = dir.join(filename);
    let file = options.append(true).create(true).open(&path)?;

    Ok(LogFileInfo {
        file,
        path,
        conversation_id,
        timestamp,
    })
}

#[allow(clippy::too_many_arguments)]
async fn rollout_writer(
    file: tokio::fs::File,
    mut rx: mpsc::Receiver<RolloutCmd>,
    mut meta: Option<SessionMeta>,
    cwd: std::path::PathBuf,
    rollout_path: PathBuf,
    state_db_ctx: Option<StateDbHandle>,
    mut state_builder: Option<SessionMetadataBuilder>,
    default_provider: String,
) -> std::io::Result<()> {
    let mut writer = JsonlWriter { file };
    if let Some(builder) = state_builder.as_mut() {
        builder.rollout_path = rollout_path.clone();
    }

    // If we have a meta, collect git info asynchronously and write meta first
    if let Some(session_meta) = meta.take() {
        let git_info = collect_git_info(&cwd).await;
        let session_meta_line = SessionMetaLine {
            meta: session_meta,
            git: git_info,
        };
        if state_db_ctx.is_some() {
            state_builder =
                metadata::builder_from_session_meta(&session_meta_line, rollout_path.as_path());
        }

        // Write the SessionMeta as the first item in the file, wrapped in a rollout line
        let rollout_item = RolloutItem::SessionMeta(session_meta_line);
        writer
            .write_rollout_items(std::slice::from_ref(&rollout_item))
            .await?;
        state_db::reconcile_rollout(
            state_db_ctx.as_deref(),
            rollout_path.as_path(),
            default_provider.as_str(),
            state_builder.as_ref(),
            std::slice::from_ref(&rollout_item),
        )
        .await;
    }

    // Process rollout commands
    while let Some(cmd) = rx.recv().await {
        match cmd {
            RolloutCmd::AddItems(persisted_items) => {
                // record_items filters before enqueueing. Flush this command before
                // advancing SQLite so the index never points past visible JSONL.
                writer.write_rollout_items(&persisted_items).await?;
                if let Some(builder) = state_builder.as_mut() {
                    builder.rollout_path = rollout_path.clone();
                }
                state_db::apply_rollout_items(
                    state_db_ctx.as_deref(),
                    rollout_path.as_path(),
                    default_provider.as_str(),
                    state_builder.as_ref(),
                    persisted_items.as_slice(),
                    "rollout_writer",
                )
                .await;
            }
            RolloutCmd::Flush { ack } => {
                // Dropping the receipt on failure makes flush() fail for the caller too.
                writer.file.flush().await?;
                let _ = ack.send(());
            }
            RolloutCmd::Shutdown { ack } => {
                let _ = ack.send(());
            }
        }
    }

    Ok(())
}

struct JsonlWriter {
    file: tokio::fs::File,
}

#[derive(serde::Serialize)]
struct RolloutLineRef<'a> {
    timestamp: String,
    #[serde(flatten)]
    item: &'a RolloutItem,
}

impl JsonlWriter {
    async fn write_rollout_items(&mut self, items: &[RolloutItem]) -> std::io::Result<()> {
        const BATCH_BYTES: usize = 64 * 1024;
        let mut buffer = Vec::new();
        for item in items {
            let line = RolloutLineRef {
                timestamp: RolloutTimestamp::now()
                    .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string(),
                item,
            };
            serde_json::to_writer(&mut buffer, &line)?;
            buffer.push(b'\n');
            if buffer.len() >= BATCH_BYTES {
                self.file.write_all(&buffer).await?;
                buffer.clear();
            }
        }
        if !buffer.is_empty() {
            self.file.write_all(&buffer).await?;
        }
        self.file.flush().await
    }
}

#[tokio::test]
async fn rollout_batches_preserve_jsonl_and_visibility_before_indexing() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path().join("rollout.jsonl");
    let file = tokio::fs::File::create(&path).await?;
    let mut writer = JsonlWriter { file };
    let messages = [
        "first\nline".to_owned(),
        "x".repeat(65536),
        "last".to_owned(),
    ];
    let items: Vec<_> = messages
        .iter()
        .map(|message| {
            RolloutItem::Compacted(savfox_protocol::protocol::CompactedItem {
                message: message.clone(),
                replacement_history: None,
            })
        })
        .collect();
    writer.write_rollout_items(&items).await?;
    let text = tokio::fs::read_to_string(path).await?;
    assert!(text.ends_with('\n'));
    assert_eq!(text.lines().count(), messages.len());
    for (line, message) in text.lines().zip(messages) {
        let line: RolloutLine = serde_json::from_str(line)?;
        assert!(!line.timestamp.is_empty());
        let RolloutItem::Compacted(item) = line.item else {
            panic!("wrong rollout item")
        };
        assert_eq!(item.message, message);
    }
    Ok(())
}

fn select_resume_path(page: &SessionsPage, filter_cwd: Option<&Path>) -> Option<PathBuf> {
    match filter_cwd {
        Some(cwd) => page.items.iter().find_map(|item| {
            if session_cwd_matches(&item.head, cwd) {
                Some(item.path.clone())
            } else {
                None
            }
        }),
        None => page.items.first().map(|item| item.path.clone()),
    }
}

fn session_cwd_matches(head: &[serde_json::Value], cwd: &Path) -> bool {
    let Some(session_cwd) = extract_session_cwd(head) else {
        return false;
    };
    if let (Ok(ca), Ok(cb)) = (
        path_utils::normalize_for_path_comparison(&session_cwd),
        path_utils::normalize_for_path_comparison(cwd),
    ) {
        return ca == cb;
    }
    session_cwd == cwd
}

fn extract_session_cwd(head: &[serde_json::Value]) -> Option<PathBuf> {
    head.iter().find_map(|value| {
        let meta_line = serde_json::from_value::<SessionMetaLine>(value.clone()).ok()?;
        Some(meta_line.meta.cwd)
    })
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn private_rollout_creation() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use pretty_assertions::assert_eq;

    use super::session_index::append_session_name;

    // Never change the process-wide umask of the parallel test runner.
    const CHILD: &str = "SAVFOX_TEST_ROLLOUT_UMASK";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                r#"umask 022 && exec "$1" private_rollout_creation"#,
                "sh",
            ])
            .arg(std::env::current_exe()?)
            .env(CHILD, "1")
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    let home = tempfile::tempdir()?;
    let id = SessionId::new();
    let path = create_log_file(home.path(), id)?.path;
    let dir = home.path().join(SESSIONS_SUBDIR);
    let index = home.path().join("session_index.jsonl");
    append_session_name(home.path(), id, "first").await?;
    for (file, mode) in [(&dir, 0o700), (&path, 0o600), (&index, 0o600)] {
        assert_eq!(fs::metadata(file)?.permissions().mode() & 0o777, mode);
        fs::set_permissions(file, fs::Permissions::from_mode(mode | 0o040))?;
    }
    create_log_file(home.path(), id)?;
    append_session_name(home.path(), id, "second").await?;
    for (file, mode) in [(&dir, 0o740), (&path, 0o640), (&index, 0o640)] {
        assert_eq!(fs::metadata(file)?.permissions().mode() & 0o777, mode);
    }
    assert_eq!(fs::read_to_string(index)?.lines().count(), 2);
    Ok(())
}
