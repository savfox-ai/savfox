use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arkret_canonical::Timestamp;
use log::LevelFilter;
use savfox_otel::OtelManager;
use savfox_protocol::SessionId;
use savfox_protocol::dynamic_tools::DynamicToolSpec;
use savfox_protocol::protocol::RolloutItem;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{ConnectOptions, QueryBuilder, Row, Sqlite, SqlitePool};
use tracing::warn;

use crate::migrations::MIGRATOR;
use crate::model::{SessionRow, anchor_from_item, datetime_to_epoch_seconds};
use crate::paths::file_modified_time_utc;
use crate::{
    DB_ERROR_METRIC, LogEntry, LogQuery, LogRow, SessionMetadata, SessionMetadataBuilder,
    SessionsPage, SortKey, apply_rollout_item,
};

pub const STATE_DB_FILENAME: &str = "state.sqlite";

const METRIC_DB_INIT: &str = "savfox.db.init";

#[derive(Clone)]
pub struct StateRuntime {
    savfox_home: PathBuf,
    default_provider: String,
    pool: Arc<sqlx::SqlitePool>,
}

impl StateRuntime {
    /// Initialize the state runtime using the provided Savfox home and default provider.
    ///
    /// This opens (and migrates) the SQLite database at `savfox_home/state.sqlite`.
    pub async fn init(
        savfox_home: PathBuf,
        default_provider: String,
        otel: Option<OtelManager>,
    ) -> anyhow::Result<Arc<Self>> {
        tokio::fs::create_dir_all(&savfox_home).await?;
        let state_path = savfox_home.join(STATE_DB_FILENAME);
        let existed = tokio::fs::try_exists(&state_path).await.unwrap_or(false);
        let pool = match open_sqlite(&state_path).await {
            Ok(db) => Arc::new(db),
            Err(err) => {
                warn!("failed to open state db at {}: {err}", state_path.display());
                if let Some(otel) = otel.as_ref() {
                    otel.counter(METRIC_DB_INIT, 1, &[("status", "open_error")]);
                }
                return Err(err);
            }
        };
        if let Some(otel) = otel.as_ref() {
            otel.counter(METRIC_DB_INIT, 1, &[("status", "opened")]);
        }
        let runtime = Arc::new(Self {
            pool,
            savfox_home,
            default_provider,
        });
        if !existed && let Some(otel) = otel.as_ref() {
            otel.counter(METRIC_DB_INIT, 1, &[("status", "created")]);
        }
        Ok(runtime)
    }

    /// Return the configured Savfox home directory for this runtime.
    #[must_use]
    pub fn savfox_home(&self) -> &Path {
        self.savfox_home.as_path()
    }

    /// Load session metadata by id using the underlying database.
    pub async fn get_session(
        &self,
        id: SessionId,
    ) -> anyhow::Result<Option<crate::SessionMetadata>> {
        Self::get_session_on(&mut *self.pool.acquire().await?, id).await
    }

    async fn get_session_on(
        conn: &mut sqlx::SqliteConnection,
        id: SessionId,
    ) -> anyhow::Result<Option<SessionMetadata>> {
        let row = sqlx::query(
            r#"
SELECT
    id,
    rollout_path,
    created_at,
    updated_at,
    source,
    model_provider,
    cwd,
    title,
    sandbox_policy,
    approval_mode,
    tokens_used,
    has_user_event,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url
FROM sessions
WHERE id = ?
            "#,
        )
        .bind(id.to_string())
        .fetch_optional(conn)
        .await?;
        row.map(|row| SessionRow::try_from_row(&row).and_then(SessionMetadata::try_from))
            .transpose()
    }

    /// Get dynamic tools for a session, if present.
    pub async fn get_dynamic_tools(
        &self,
        session_id: SessionId,
    ) -> anyhow::Result<Option<Vec<DynamicToolSpec>>> {
        let rows = sqlx::query(
            r#"
SELECT name, description, input_schema
FROM session_dynamic_tools
WHERE session_id = ?
ORDER BY position ASC
            "#,
        )
        .bind(session_id.to_string())
        .fetch_all(self.pool.as_ref())
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut tools = Vec::with_capacity(rows.len());
        for row in rows {
            let input_schema: String = row.try_get("input_schema")?;
            let input_schema = serde_json::from_str::<Value>(input_schema.as_str())?;
            tools.push(DynamicToolSpec {
                name: row.try_get("name")?,
                description: row.try_get("description")?,
                input_schema,
            });
        }
        Ok(Some(tools))
    }

    /// Find a rollout path by session id using the underlying database.
    pub async fn find_rollout_path_by_id(
        &self,
        id: SessionId,
        archived_only: Option<bool>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let mut builder =
            QueryBuilder::<Sqlite>::new("SELECT rollout_path FROM sessions WHERE id = ");
        builder.push_bind(id.to_string());
        match archived_only {
            Some(true) => {
                builder.push(" AND archived = 1");
            }
            Some(false) => {
                builder.push(" AND archived = 0");
            }
            None => {}
        }
        let row = builder.build().fetch_optional(self.pool.as_ref()).await?;
        Ok(row
            .and_then(|r| r.try_get::<String, _>("rollout_path").ok())
            .map(PathBuf::from))
    }

    /// List sessions using the underlying database.
    pub async fn list_sessions(
        &self,
        page_size: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
    ) -> anyhow::Result<crate::SessionsPage> {
        let limit = page_size.saturating_add(1);

        let mut builder = QueryBuilder::<Sqlite>::new(
            r#"
SELECT
    id,
    rollout_path,
    created_at,
    updated_at,
    source,
    model_provider,
    cwd,
    title,
    sandbox_policy,
    approval_mode,
    tokens_used,
    has_user_event,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url
FROM sessions
            "#,
        );
        push_session_filters(
            &mut builder,
            archived_only,
            allowed_sources,
            model_providers,
            anchor,
            sort_key,
        );
        push_session_order_and_limit(&mut builder, sort_key, limit);

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
        let mut items = rows
            .into_iter()
            .map(|row| SessionRow::try_from_row(&row).and_then(SessionMetadata::try_from))
            .collect::<Result<Vec<_>, _>>()?;
        let num_scanned_rows = items.len();
        let next_anchor = if items.len() > page_size {
            items.pop();
            items
                .last()
                .and_then(|item| anchor_from_item(item, sort_key))
        } else {
            None
        };
        Ok(SessionsPage {
            items,
            next_anchor,
            num_scanned_rows,
        })
    }

    /// Insert one log entry into the logs table.
    pub async fn insert_log(&self, entry: &LogEntry) -> anyhow::Result<()> {
        self.insert_logs(std::slice::from_ref(entry)).await
    }

    /// Insert a batch of log entries into the logs table.
    pub async fn insert_logs(&self, entries: &[LogEntry]) -> anyhow::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }

        let mut builder = QueryBuilder::<Sqlite>::new(
            "INSERT INTO logs (ts, ts_nanos, level, target, message, session_id, module_path, file, line) ",
        );
        builder.push_values(entries, |mut row, entry| {
            row.push_bind(entry.ts)
                .push_bind(entry.ts_nanos)
                .push_bind(&entry.level)
                .push_bind(&entry.target)
                .push_bind(&entry.message)
                .push_bind(&entry.session_id)
                .push_bind(&entry.module_path)
                .push_bind(&entry.file)
                .push_bind(entry.line);
        });
        builder.build().execute(self.pool.as_ref()).await?;
        Ok(())
    }

    pub(crate) async fn delete_logs_before(&self, cutoff_ts: i64) -> anyhow::Result<u64> {
        let result = sqlx::query("DELETE FROM logs WHERE ts < ?")
            .bind(cutoff_ts)
            .execute(self.pool.as_ref())
            .await?;
        Ok(result.rows_affected())
    }

    /// Query logs with optional filters.
    pub async fn query_logs(&self, query: &LogQuery) -> anyhow::Result<Vec<LogRow>> {
        let mut builder = QueryBuilder::<Sqlite>::new(
            "SELECT id, ts, ts_nanos, level, target, message, session_id, file, line FROM logs WHERE 1 = 1",
        );
        push_log_filters(&mut builder, query);
        if query.descending {
            builder.push(" ORDER BY id DESC");
        } else {
            builder.push(" ORDER BY id ASC");
        }
        if let Some(limit) = query.limit {
            builder.push(" LIMIT ").push_bind(limit as i64);
        }

        let rows = builder
            .build_query_as::<LogRow>()
            .fetch_all(self.pool.as_ref())
            .await?;
        Ok(rows)
    }

    /// Return the max log id matching optional filters.
    pub async fn max_log_id(&self, query: &LogQuery) -> anyhow::Result<i64> {
        let mut builder =
            QueryBuilder::<Sqlite>::new("SELECT MAX(id) AS max_id FROM logs WHERE 1 = 1");
        push_log_filters(&mut builder, query);
        let row = builder.build().fetch_one(self.pool.as_ref()).await?;
        let max_id: Option<i64> = row.try_get("max_id")?;
        Ok(max_id.unwrap_or(0))
    }

    /// List session ids using the underlying database (no rollout scanning).
    pub async fn list_session_ids(
        &self,
        limit: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
    ) -> anyhow::Result<Vec<SessionId>> {
        let mut builder = QueryBuilder::<Sqlite>::new("SELECT id FROM sessions");
        push_session_filters(
            &mut builder,
            archived_only,
            allowed_sources,
            model_providers,
            anchor,
            sort_key,
        );
        push_session_order_and_limit(&mut builder, sort_key, limit);

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id")?;
                Ok(SessionId::try_from(id)?)
            })
            .collect()
    }

    /// Insert or replace session metadata directly.
    async fn upsert_session(
        conn: &mut sqlx::SqliteConnection,
        metadata: &SessionMetadata,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO sessions (
    id,
    rollout_path,
    created_at,
    updated_at,
    source,
    model_provider,
    cwd,
    title,
    sandbox_policy,
    approval_mode,
    tokens_used,
    has_user_event,
    archived,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT(id) DO UPDATE SET
    rollout_path = excluded.rollout_path,
    created_at = excluded.created_at,
    updated_at = excluded.updated_at,
    source = excluded.source,
    model_provider = excluded.model_provider,
    cwd = excluded.cwd,
    title = excluded.title,
    sandbox_policy = excluded.sandbox_policy,
    approval_mode = excluded.approval_mode,
    tokens_used = excluded.tokens_used,
    has_user_event = excluded.has_user_event,
    archived = excluded.archived,
    archived_at = excluded.archived_at,
    git_sha = excluded.git_sha,
    git_branch = excluded.git_branch,
    git_origin_url = excluded.git_origin_url
            "#,
        )
        .bind(metadata.id.to_string())
        .bind(metadata.rollout_path.display().to_string())
        .bind(datetime_to_epoch_seconds(metadata.created_at))
        .bind(datetime_to_epoch_seconds(metadata.updated_at))
        .bind(metadata.source.as_str())
        .bind(metadata.model_provider.as_str())
        .bind(metadata.cwd.display().to_string())
        .bind(metadata.title.as_str())
        .bind(metadata.sandbox_policy.as_str())
        .bind(metadata.approval_mode.as_str())
        .bind(metadata.tokens_used)
        .bind(metadata.has_user_event)
        .bind(metadata.archived_at.is_some())
        .bind(metadata.archived_at.map(datetime_to_epoch_seconds))
        .bind(metadata.git_sha.as_deref())
        .bind(metadata.git_branch.as_deref())
        .bind(metadata.git_origin_url.as_deref())
        .execute(conn)
        .await?;
        Ok(())
    }

    // The first non-empty tool list is immutable for the lifetime of a session.
    async fn project(
        conn: &mut sqlx::SqliteConnection,
        metadata: &SessionMetadata,
        tools: Option<&[DynamicToolSpec]>,
    ) -> anyhow::Result<()> {
        Self::upsert_session(conn, metadata).await?;
        let Some(tools) = tools else {
            return Ok(());
        };
        if tools.is_empty() {
            return Ok(());
        }
        let session_id = metadata.id.to_string();
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM session_dynamic_tools WHERE session_id = ? LIMIT 1")
                .bind(session_id.as_str())
                .fetch_optional(&mut *conn)
                .await?;
        if existing.is_some() {
            return Ok(());
        }
        for (idx, tool) in tools.iter().enumerate() {
            let position = i64::try_from(idx).unwrap_or(i64::MAX);
            let input_schema = serde_json::to_string(&tool.input_schema)?;
            sqlx::query(
                r#"
INSERT INTO session_dynamic_tools (
    session_id,
    position,
    name,
    description,
    input_schema
) VALUES (?, ?, ?, ?, ?)
                "#,
            )
            .bind(session_id.as_str())
            .bind(position)
            .bind(tool.name.as_str())
            .bind(tool.description.as_str())
            .bind(input_schema)
            .execute(&mut *conn)
            .await?;
        }

        Ok(())
    }

    /// Reserve a full replay before reading the file. A newer reader invalidates this ticket.
    pub async fn begin_replay(&self, path: &Path) -> anyhow::Result<i64> {
        Ok(
            sqlx::query("INSERT OR REPLACE INTO projection_replays (rollout_path) VALUES (?)")
                .bind(path.display().to_string())
                .execute(self.pool.as_ref())
                .await?
                .last_insert_rowid(),
        )
    }

    pub async fn pending_replays(&self) -> anyhow::Result<Vec<PathBuf>> {
        let paths: Vec<String> =
            sqlx::query_scalar("SELECT rollout_path FROM projection_replays ORDER BY generation")
                .fetch_all(self.pool.as_ref())
                .await?;
        Ok(paths.into_iter().map(PathBuf::from).collect())
    }

    /// A rollback restores the ticket as well as the previous session and tools.
    pub async fn finish_replay(
        &self,
        ticket: i64,
        outcome: &crate::ExtractionOutcome,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(outcome.parse_errors == 0, "incomplete rollout");
        let mut tx = self.pool.begin().await?;
        let deleted =
            sqlx::query("DELETE FROM projection_replays WHERE generation = ? AND rollout_path = ?")
                .bind(ticket)
                .bind(outcome.metadata.rollout_path.display().to_string())
                .execute(&mut *tx)
                .await?;
        anyhow::ensure!(deleted.rows_affected() == 1, "superseded replay");
        Self::project(&mut tx, &outcome.metadata, outcome.dynamic_tools.as_deref()).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Apply rollout items incrementally using the underlying database.
    pub async fn apply_rollout_items(
        &self,
        builder: &SessionMetadataBuilder,
        items: &[RolloutItem],
        otel: Option<&OtelManager>,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let updated_at = file_modified_time_utc(&builder.rollout_path).await;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM projection_replays WHERE rollout_path = ?)",
        )
        .bind(builder.rollout_path.display().to_string())
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(!pending, "rollout needs full replay");
        let mut metadata = Self::get_session_on(&mut tx, builder.id)
            .await?
            .unwrap_or_else(|| builder.build(&self.default_provider));
        metadata.rollout_path = builder.rollout_path.clone();
        for item in items {
            apply_rollout_item(&mut metadata, item, &self.default_provider);
        }
        if let Some(updated_at) = updated_at {
            metadata.updated_at = updated_at;
        }
        Self::project(&mut tx, &metadata, extract_dynamic_tools(items))
            .await
            .inspect_err(|_| {
                if let Some(otel) = otel {
                    otel.counter(DB_ERROR_METRIC, 1, &[("stage", "apply_rollout_items")]);
                }
            })?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn mark_archived(
        &self,
        session_id: SessionId,
        rollout_path: &Path,
        archived_at: Timestamp,
    ) -> anyhow::Result<()> {
        self.move_rollout(session_id, rollout_path, Some(archived_at))
            .await
    }

    pub async fn mark_unarchived(
        &self,
        session_id: SessionId,
        rollout_path: &Path,
    ) -> anyhow::Result<()> {
        self.move_rollout(session_id, rollout_path, None).await
    }

    async fn move_rollout(
        &self,
        id: SessionId,
        path: &Path,
        archived_at: Option<Timestamp>,
    ) -> anyhow::Result<()> {
        let updated = file_modified_time_utc(path)
            .await
            .map(datetime_to_epoch_seconds);
        let mut tx = self.pool.begin().await?;
        let new_path = path.display().to_string();
        sqlx::query("UPDATE OR REPLACE projection_replays SET rollout_path = ? WHERE rollout_path = (SELECT rollout_path FROM sessions WHERE id = ?)")
            .bind(&new_path).bind(id.to_string()).execute(&mut *tx).await?;
        sqlx::query("UPDATE sessions SET rollout_path = ?, archived = ?, archived_at = ?, updated_at = COALESCE(?, updated_at) WHERE id = ?")
            .bind(new_path).bind(archived_at.is_some()).bind(archived_at.map(datetime_to_epoch_seconds)).bind(updated).bind(id.to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

fn push_log_filters(builder: &mut QueryBuilder<Sqlite>, query: &LogQuery) {
    if let Some(level_upper) = query.level_upper.as_ref() {
        builder
            .push(" AND UPPER(level) = ")
            .push_bind(level_upper.as_str());
    }
    if let Some(from_ts) = query.from_ts {
        builder.push(" AND ts >= ").push_bind(from_ts);
    }
    if let Some(to_ts) = query.to_ts {
        builder.push(" AND ts <= ").push_bind(to_ts);
    }
    push_like_filters(builder, "module_path", &query.module_like);
    push_like_filters(builder, "file", &query.file_like);
    let has_session_filter = !query.session_ids.is_empty() || query.include_sessionless;
    if has_session_filter {
        builder.push(" AND (");
        let mut needs_or = false;
        for session_id in &query.session_ids {
            if needs_or {
                builder.push(" OR ");
            }
            builder.push("session_id = ").push_bind(session_id.as_str());
            needs_or = true;
        }
        if query.include_sessionless {
            if needs_or {
                builder.push(" OR ");
            }
            builder.push("session_id IS NULL");
        }
        builder.push(")");
    }
    if let Some(after_id) = query.after_id {
        builder.push(" AND id > ").push_bind(after_id);
    }
}

fn push_like_filters(builder: &mut QueryBuilder<Sqlite>, column: &str, filters: &[String]) {
    if filters.is_empty() {
        return;
    }
    builder.push(" AND (");
    for (idx, filter) in filters.iter().enumerate() {
        if idx > 0 {
            builder.push(" OR ");
        }
        builder
            .push(column)
            .push(" LIKE '%' || ")
            .push_bind(filter.as_str())
            .push(" || '%'");
    }
    builder.push(")");
}

#[must_use]
pub fn extract_dynamic_tools(items: &[RolloutItem]) -> Option<&[DynamicToolSpec]> {
    items
        .iter()
        .find_map(|item| match item {
            RolloutItem::SessionMeta(meta_line) => Some(meta_line.meta.dynamic_tools.as_deref()),
            RolloutItem::ResponseItem(_)
            | RolloutItem::Compacted(_)
            | RolloutItem::TurnContext(_)
            | RolloutItem::EventMsg(_) => None,
        })
        .flatten()
}

async fn open_sqlite(path: &Path) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .log_statements(LevelFilter::Off);
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;
    MIGRATOR.run(&pool).await?;
    Ok(pool)
}

fn push_session_filters(
    builder: &mut QueryBuilder<Sqlite>,
    archived_only: bool,
    allowed_sources: &[String],
    model_providers: Option<&[String]>,
    anchor: Option<&crate::Anchor>,
    sort_key: SortKey,
) {
    builder.push(" WHERE 1 = 1");
    if archived_only {
        builder.push(" AND archived = 1");
    } else {
        builder.push(" AND archived = 0");
    }
    builder.push(" AND has_user_event = 1");
    if !allowed_sources.is_empty() {
        builder.push(" AND source IN (");
        let mut separated = builder.separated(", ");
        for source in allowed_sources {
            separated.push_bind(source);
        }
        separated.push_unseparated(")");
    }
    if let Some(model_providers) = model_providers
        && !model_providers.is_empty()
    {
        builder.push(" AND model_provider IN (");
        let mut separated = builder.separated(", ");
        for provider in model_providers {
            separated.push_bind(provider);
        }
        separated.push_unseparated(")");
    }
    if let Some(anchor) = anchor {
        let anchor_ts = datetime_to_epoch_seconds(anchor.ts);
        let column = match sort_key {
            SortKey::CreatedAt => "created_at",
            SortKey::UpdatedAt => "updated_at",
        };
        builder.push(" AND (");
        builder.push(column);
        builder.push(" < ");
        builder.push_bind(anchor_ts);
        builder.push(" OR (");
        builder.push(column);
        builder.push(" = ");
        builder.push_bind(anchor_ts);
        builder.push(" AND id < ");
        builder.push_bind(anchor.id.to_string());
        builder.push("))");
    }
}

fn push_session_order_and_limit(
    builder: &mut QueryBuilder<Sqlite>,
    sort_key: SortKey,
    limit: usize,
) {
    let order_column = match sort_key {
        SortKey::CreatedAt => "created_at",
        SortKey::UpdatedAt => "updated_at",
    };
    builder.push(" ORDER BY ");
    builder.push(order_column);
    builder.push(" DESC, id DESC");
    builder.push(" LIMIT ");
    builder.push_bind(limit as i64);
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[tokio::test]
    async fn second_tool_failure_rolls_back_and_replay_survives_reopen() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("session.jsonl");
        let state = StateRuntime::init(home.path().to_owned(), "test".into(), None).await?;
        let id = SessionId::from_string(&uuid::Uuid::now_v7().to_string())?;
        let tools: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| DynamicToolSpec {
                name: name.to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({}),
            })
            .collect();
        let mut outcome = crate::ExtractionOutcome {
            metadata: SessionMetadataBuilder::new(
                id,
                path.clone(),
                arkret_canonical::Timestamp::now(),
                Default::default(),
            )
            .build("test"),
            dynamic_tools: Some(tools.clone()),
            parse_errors: 0,
        };
        sqlx::query("CREATE TRIGGER fail_second BEFORE INSERT ON session_dynamic_tools WHEN NEW.position = 1 BEGIN SELECT RAISE(ABORT, 'second tool'); END")
            .execute(state.pool.as_ref()).await?;
        let ticket = state.begin_replay(&path).await?;
        assert!(
            state
                .finish_replay(ticket, &outcome)
                .await
                .expect_err("second tool must fail")
                .to_string()
                .contains("second tool")
        );
        let reader = StateRuntime::init(home.path().to_owned(), "test".into(), None).await?;
        assert_eq!(reader.get_session(id).await?, None);
        assert_eq!(reader.get_dynamic_tools(id).await?, None);
        assert_eq!(reader.pending_replays().await?, vec![path.clone()]);
        sqlx::query("DROP TRIGGER fail_second")
            .execute(reader.pool.as_ref())
            .await?;
        let current = reader.begin_replay(&path).await?;
        assert!(state.finish_replay(ticket, &outcome).await.is_err());
        reader.finish_replay(current, &outcome).await?;
        outcome.dynamic_tools = Some(vec![tools[1].clone()]);
        reader
            .finish_replay(reader.begin_replay(&path).await?, &outcome)
            .await?;
        assert_eq!(reader.get_dynamic_tools(id).await?, Some(tools));
        assert!(reader.pending_replays().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_migrations_and_bound_log_filters_survive_reopening() {
        let home = tempfile::tempdir().expect("temporary state home");
        let state = StateRuntime::init(home.path().to_path_buf(), "openai".to_owned(), None)
            .await
            .expect("initialize and migrate database");
        let literal_filter = "module' OR 1=1 --";
        let literal_session = "session' OR 1=1 --";
        let matching = LogEntry {
            ts: 10,
            ts_nanos: 20,
            level: "warn".to_owned(),
            target: "upgrade-test".to_owned(),
            message: Some("完整日志 'quoted'".to_owned()),
            session_id: Some(literal_session.to_owned()),
            module_path: Some(literal_filter.to_owned()),
            file: Some("bound.rs".to_owned()),
            line: Some(7),
        };
        let mut other = matching.clone();
        other.module_path = Some("other".to_owned());
        other.session_id = Some("other".to_owned());
        let mut sessionless = matching.clone();
        sessionless.session_id = None;
        state
            .insert_logs(&[matching, other, sessionless])
            .await
            .expect("insert batch");
        let filter = LogQuery {
            level_upper: Some("WARN".to_owned()),
            from_ts: Some(10),
            to_ts: Some(30),
            module_like: vec![literal_filter.to_owned()],
            file_like: vec!["bound".to_owned()],
            session_ids: vec![literal_session.to_owned()],
            limit: Some(5),
            ..Default::default()
        };
        let rows = state.query_logs(&filter).await.expect("query bound values");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message.as_deref(), Some("完整日志 'quoted'"));
        assert_eq!(
            state.max_log_id(&filter).await.expect("max matching id"),
            rows[0].id
        );
        state.pool.close().await;
        drop(state);

        let reopened = StateRuntime::init(home.path().to_path_buf(), "openai".to_owned(), None)
            .await
            .expect("reopen migrated database");
        let rows = reopened
            .query_logs(&filter)
            .await
            .expect("query persisted values");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id.as_deref(), Some(literal_session));
        assert_eq!(
            reopened
                .query_logs(&LogQuery::default())
                .await
                .expect("all rows")
                .len(),
            3
        );
        reopened.pool.close().await;
    }
}
