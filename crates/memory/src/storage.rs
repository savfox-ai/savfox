use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::path::Path;

use futures::TryStreamExt;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, SqlitePool};
use tracing::info;

use crate::types::{MemoryChunk, MemoryIndexMeta, MemoryMetadata, MemorySource};

pub struct VectorStorage {
    pool: SqlitePool,
    vector_dims: usize,
    expected: Option<MemoryIndexMeta>,
}

impl VectorStorage {
    pub async fn new(path: &Path, vector_dims: usize) -> Result<Self, sqlx::Error> {
        let pool = if path == Path::new(":memory:") {
            SqlitePool::connect("sqlite::memory:").await?
        } else {
            SqlitePool::connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true),
            )
            .await?
        };

        let storage = Self {
            pool,
            vector_dims,
            expected: None,
        };
        storage.initialize().await?;
        Ok(storage)
    }

    pub(crate) fn for_index(&self, meta: MemoryIndexMeta) -> Self {
        Self {
            pool: self.pool.clone(),
            vector_dims: meta.vector_dims,
            expected: Some(meta),
        }
    }

    // Check in the same snapshot as the operation. A different process can
    // publish another model while the query embedding is in flight.
    async fn check_generation(
        db: &mut sqlx::SqliteConnection,
        expected: &Option<MemoryIndexMeta>,
    ) -> Result<(), sqlx::Error> {
        if let Some(expected) = expected {
            let raw: Option<String> =
                sqlx::query_scalar("SELECT value FROM index_meta WHERE key='index_meta_v1'")
                    .fetch_optional(&mut *db)
                    .await?;
            if let Some(raw) = raw {
                let current = serde_json::from_str::<MemoryIndexMeta>(&raw)
                    .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
                if expected.matches(&current) {
                    return Ok(());
                }
            } else if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM chunks)")
                .fetch_one(db)
                .await?
            {
                return Ok(());
            }
            return Err(sqlx::Error::Protocol(
                "index changed, sync before using vectors".into(),
            ));
        }
        Ok(())
    }

    async fn initialize(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS chunks (
                id TEXT PRIMARY KEY,
                source TEXT NOT NULL,
                content TEXT NOT NULL,
                file_path TEXT,
                line_start INTEGER NOT NULL,
                line_end INTEGER NOT NULL,
                token_count INTEGER NOT NULL,
                hash TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS embeddings (
                chunk_id TEXT PRIMARY KEY,
                embedding BLOB NOT NULL,
                FOREIGN KEY (chunk_id) REFERENCES chunks(id) ON DELETE CASCADE
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS index_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query("CREATE INDEX IF NOT EXISTS idx_chunks_source ON chunks(source)")
            .execute(&self.pool)
            .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_chunks_hash ON chunks(hash)")
            .execute(&self.pool)
            .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_chunks_file_path ON chunks(file_path)")
            .execute(&self.pool)
            .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_chunks_updated_at ON chunks(updated_at)")
            .execute(&self.pool)
            .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_chunks_created_at ON chunks(created_at)")
            .execute(&self.pool)
            .await?;

        // Do not backfill from chunks: legacy indexes may contain multiple
        // revisions of the same file. The first sync replaces them completely.
        sqlx::query("CREATE TABLE IF NOT EXISTS indexed_files (source TEXT NOT NULL, file_path TEXT NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (source, file_path))")
            .execute(&self.pool)
            .await?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let installed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='chunk_terms')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !installed {
            sqlx::raw_sql(r#"
                CREATE VIRTUAL TABLE chunk_terms USING fts5(content, tokenize="unicode61 tokenchars '_%'");
                INSERT INTO chunk_terms(rowid,content) SELECT rowid,content FROM chunks;
                CREATE TRIGGER chunks_fts_insert AFTER INSERT ON chunks BEGIN
                    INSERT INTO chunk_terms(rowid,content) VALUES(new.rowid,new.content);
                END;
                CREATE TRIGGER chunks_fts_delete AFTER DELETE ON chunks BEGIN
                    DELETE FROM chunk_terms WHERE rowid=old.rowid;
                END;
            "#).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        info!("Vector storage initialized with {} dims", self.vector_dims);
        Ok(())
    }

    pub async fn insert_chunk(&self, chunk: &MemoryChunk) -> Result<(), sqlx::Error> {
        if chunk.embedding.as_ref().is_some_and(|v| {
            v.is_empty() || v.len() != self.vector_dims || !v.iter().all(|v| v.is_finite())
        }) {
            return Err(sqlx::Error::Protocol("invalid vector".into()));
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        Self::check_generation(&mut tx, &self.expected).await?;
        sqlx::query("DELETE FROM chunks WHERE id=?")
            .bind(&chunk.id)
            .execute(&mut *tx)
            .await?;
        Self::insert_chunk_on(&mut tx, chunk).await?;
        tx.commit().await
    }

    async fn insert_chunk_on(
        connection: &mut sqlx::SqliteConnection,
        chunk: &MemoryChunk,
    ) -> Result<(), sqlx::Error> {
        let source_str = source_name(&chunk.source);

        sqlx::query(
            r#"
            INSERT OR REPLACE INTO chunks 
            (id, source, content, file_path, line_start, line_end, token_count, hash, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            "#
        )
        .bind(&chunk.id)
        .bind(source_str)
        .bind(&chunk.content)
        .bind(&chunk.metadata.file_path)
        .bind(chunk.metadata.line_start as i32)
        .bind(chunk.metadata.line_end as i32)
        .bind(chunk.metadata.token_count as i32)
        .bind(&chunk.metadata.hash)
        .bind(chunk.created_at.format_rfc3339(false))
        .bind(chunk.updated_at.format_rfc3339(false))
        .execute(&mut *connection)
        .await?;

        if let Some(ref embedding) = chunk.embedding {
            let embedding_bytes = Self::embedding_to_bytes(embedding);
            sqlx::query("INSERT OR REPLACE INTO embeddings (chunk_id, embedding) VALUES (?1, ?2)")
                .bind(&chunk.id)
                .bind(&embedding_bytes)
                .execute(&mut *connection)
                .await?;
        }

        Ok(())
    }

    pub(crate) async fn source_file_hashes(
        &self,
        source: &MemorySource,
    ) -> Result<HashMap<String, String>, sqlx::Error> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT file_path, hash FROM indexed_files WHERE source = ?1")
                .bind(source_name(source))
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().collect())
    }

    pub(crate) async fn stage(&self) -> Result<IndexUpdate, sqlx::Error> {
        // A dedicated connection owns the temporary tables. Dropping it on
        // cancellation discards all work without retaining a writer lock.
        let mut db = self.pool.connect_options().connect().await?;
        let version = sqlx::query_scalar("PRAGMA data_version")
            .fetch_one(&mut db)
            .await?;
        sqlx::raw_sql("
            PRAGMA temp_store=FILE;
            CREATE TEMP TABLE chunks AS SELECT * FROM main.chunks LIMIT 0;
            CREATE TEMP TABLE embeddings AS SELECT * FROM main.embeddings LIMIT 0;
            CREATE TEMP TABLE live_files(source TEXT, file_path TEXT, hash TEXT, unchanged INTEGER, PRIMARY KEY(source,file_path));
        ").execute(&mut db).await?;
        Ok(IndexUpdate { db, version })
    }

    pub async fn delete_chunk(&self, id: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("DELETE FROM chunks WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn delete_chunks_by_file(&self, file_path: &str) -> Result<usize, sqlx::Error> {
        let result = sqlx::query("DELETE FROM chunks WHERE file_path = ?1")
            .bind(file_path)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() as usize)
    }

    pub async fn get_chunk(&self, id: &str) -> Result<Option<MemoryChunk>, sqlx::Error> {
        let row = sqlx::query_as::<_, ChunkRow>(
            "SELECT id, source, content, file_path, line_start, line_end, token_count, hash, created_at, updated_at FROM chunks WHERE id = ?1"
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| r.into_chunk()))
    }

    pub async fn get_embedding(&self, chunk_id: &str) -> Result<Option<Vec<f32>>, sqlx::Error> {
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT embedding FROM embeddings WHERE chunk_id = ?1")
                .bind(chunk_id)
                .fetch_optional(&self.pool)
                .await?;

        Ok(row.map(|(bytes,)| Self::bytes_to_embedding(&bytes)))
    }

    pub async fn search_similar(
        &self,
        query_embedding: &[f32],
        limit: usize,
    ) -> Result<Vec<(MemoryChunk, f32)>, sqlx::Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if query_embedding.len() != self.vector_dims
            || query_embedding.is_empty()
            || !query_embedding.iter().all(|n| n.is_finite())
        {
            return Err(sqlx::Error::Protocol("invalid query embedding".into()));
        }
        let expected = self.expected.clone();
        let pool = self.pool.clone();
        let query_embedding = query_embedding.to_vec();
        // Run cosine work on a blocking worker rather than Tokio's async workers.
        // SQLx's stream buffers only a bounded row window.
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async move {
                let mut tx = pool.begin().await?;
                Self::check_generation(&mut tx,&expected).await?;
                let mut rows = sqlx::query_as::<_, (String, Vec<u8>)>(
                    "SELECT c.id, e.embedding FROM chunks c JOIN embeddings e ON c.id = e.chunk_id ORDER BY c.rowid",
                ).fetch(&mut *tx);
                let mut best = BinaryHeap::new();
                let mut ordinal = 0;
                while let Some((id, bytes)) = rows.try_next().await? {
                    if bytes.len()!=query_embedding.len()*4 {
                        return Err(sqlx::Error::Protocol("incompatible embedding dimensions".into()));
                    }
                    let embedding = Self::bytes_to_embedding(&bytes);
                    let candidate = RankedChunk { id, score: cosine_similarity(&query_embedding, &embedding), ordinal };
                    retain_top_k(&mut best, candidate, limit);
                    ordinal += 1;
                }
                drop(rows);

                let mut ranked = best.into_vec();
                ranked.sort_unstable();
                let mut results = Vec::with_capacity(ranked.len());
                // Fetch content and metadata only for winners in the same read
                // snapshot, so concurrent edits cannot invalidate selected IDs.
                for candidate in ranked {
                    let row = sqlx::query_as::<_, ChunkWithEmbeddingRow>(
                        "SELECT c.id, c.source, c.content, c.file_path, c.line_start, c.line_end, c.token_count, c.hash, c.created_at, c.updated_at, e.embedding FROM chunks c JOIN embeddings e ON c.id = e.chunk_id WHERE c.id = ?1",
                    ).bind(candidate.id).fetch_one(&mut *tx).await?;
                    results.push((row.into_chunk(), candidate.score));
                }
                tx.commit().await?;
                Ok::<_, sqlx::Error>(results)
            })
        }).await.map_err(|error| sqlx::Error::Io(std::io::Error::other(error)))?
    }

    pub async fn search_fts(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(MemoryChunk, f32)>, sqlx::Error> {
        let expression = query
            .split_whitespace()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        if expression.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, ScoredRow>(
            "SELECT c.*, -rank AS score FROM chunk_terms JOIN chunks c ON c.rowid=chunk_terms.rowid
             WHERE chunk_terms MATCH ? ORDER BY rank, c.id LIMIT ?",
        )
        .bind(expression)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.chunk.into_chunk(), row.score as f32))
            .collect())
    }

    pub async fn get_index_meta(&self) -> Result<Option<MemoryIndexMeta>, sqlx::Error> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT value FROM index_meta WHERE key = 'index_meta_v1'")
                .fetch_optional(&self.pool)
                .await?;

        match row {
            Some((json,)) => {
                let meta: MemoryIndexMeta = serde_json::from_str(&json).map_err(|_| {
                    sqlx::Error::Decode(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Failed to parse index meta",
                    )))
                })?;
                Ok(Some(meta))
            }
            None => Ok(None),
        }
    }

    pub async fn get_chunk_count(&self) -> Result<usize, sqlx::Error> {
        let row: (i32,) = sqlx::query_as("SELECT COUNT(*) FROM chunks")
            .fetch_one(&self.pool)
            .await?;

        Ok(row.0 as usize)
    }

    pub async fn get_file_hashes(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT file_path, hash FROM chunks WHERE file_path IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    fn embedding_to_bytes(embedding: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(embedding.len() * 4);
        for &f in embedding {
            bytes.extend_from_slice(&f.to_le_bytes());
        }
        bytes
    }

    fn bytes_to_embedding(bytes: &[u8]) -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect()
    }
}

#[derive(sqlx::FromRow)]
struct ScoredRow {
    #[sqlx(flatten)]
    chunk: ChunkRow,
    score: f64,
}

pub(crate) struct IndexUpdate {
    db: sqlx::SqliteConnection,
    version: i64,
}

impl IndexUpdate {
    pub(crate) async fn originals(&mut self) -> Result<Vec<MemoryChunk>, sqlx::Error> {
        Ok(sqlx::query_as::<_, ChunkRow>(
            "SELECT * FROM main.chunks WHERE source NOT IN ('file','session')",
        )
        .fetch_all(&mut self.db)
        .await?
        .into_iter()
        .map(ChunkRow::into_chunk)
        .collect())
    }

    pub(crate) async fn file(
        &mut self,
        source: &MemorySource,
        path: &Path,
        hash: &str,
        unchanged: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO live_files VALUES(?,?,?,?)")
            .bind(source_name(source))
            .bind(path.to_string_lossy())
            .bind(hash)
            .bind(unchanged)
            .execute(&mut self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn append(&mut self, chunks: &[MemoryChunk]) -> Result<(), sqlx::Error> {
        for chunk in chunks {
            VectorStorage::insert_chunk_on(&mut self.db, chunk).await?;
        }
        Ok(())
    }

    pub(crate) async fn publish(
        mut self,
        meta: &MemoryIndexMeta,
        rebuild: bool,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let current: i64 = sqlx::query_scalar("PRAGMA data_version")
            .fetch_one(&mut *tx)
            .await?;
        if self.version != current {
            return Err(sqlx::Error::Protocol(
                "memory changed during sync, retry".into(),
            ));
        }
        if rebuild {
            sqlx::query("DELETE FROM main.chunks")
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("DELETE FROM main.chunks AS c WHERE source IN ('file','session') AND NOT EXISTS
              (SELECT 1 FROM live_files f WHERE f.source=c.source AND f.file_path=c.file_path AND f.unchanged)")
                .execute(&mut *tx).await?;
        }
        sqlx::raw_sql(
            "
            INSERT INTO main.chunks SELECT * FROM temp.chunks;
            INSERT INTO main.embeddings SELECT * FROM temp.embeddings;
            DELETE FROM main.indexed_files;
            INSERT INTO main.indexed_files SELECT source,file_path,hash FROM live_files;
        ",
        )
        .execute(&mut *tx)
        .await?;
        let json = serde_json::to_string(meta).map_err(|err| sqlx::Error::Encode(Box::new(err)))?;
        sqlx::query("INSERT OR REPLACE INTO index_meta VALUES('index_meta_v1',?)")
            .bind(json)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }
}

fn source_name(source: &MemorySource) -> &'static str {
    match source {
        MemorySource::File => "file",
        MemorySource::Session => "session",
        MemorySource::Qmd => "qmd",
        MemorySource::Manual => "manual",
    }
}

// Worst candidate sorts greatest, exposing the entry to evict. Insertion order
// breaks ties, matching a stable descending score sort.
struct RankedChunk {
    id: String,
    score: f32,
    ordinal: usize,
}

impl PartialEq for RankedChunk {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for RankedChunk {}
impl PartialOrd for RankedChunk {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RankedChunk {
    fn cmp(&self, other: &Self) -> Ordering {
        // Undefined cosine scores rank last without breaking the heap's total
        // ordering. Finite scores retain the existing descending semantics.
        let rank = |score: f32| {
            if score.is_nan() {
                f32::NEG_INFINITY
            } else {
                score
            }
        };
        rank(other.score)
            .partial_cmp(&rank(self.score))
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.ordinal.cmp(&other.ordinal))
    }
}

fn retain_top_k(best: &mut BinaryHeap<RankedChunk>, candidate: RankedChunk, limit: usize) {
    if limit == 0 {
        return;
    }
    if best.len() < limit {
        best.push(candidate);
    } else if best.peek().is_some_and(|worst| candidate < *worst) {
        best.pop();
        best.push(candidate);
    }
}

#[derive(sqlx::FromRow)]
struct ChunkRow {
    id: String,
    source: String,
    content: String,
    file_path: Option<String>,
    line_start: i32,
    line_end: i32,
    token_count: i32,
    hash: String,
    created_at: String,
    updated_at: String,
}

impl ChunkRow {
    fn into_chunk(self) -> MemoryChunk {
        let source = match self.source.as_str() {
            "file" => MemorySource::File,
            "session" => MemorySource::Session,
            "qmd" => MemorySource::Qmd,
            _ => MemorySource::Manual,
        };

        MemoryChunk {
            id: self.id,
            source,
            content: self.content,
            embedding: None,
            metadata: MemoryMetadata {
                file_path: self.file_path,
                line_start: self.line_start as usize,
                line_end: self.line_end as usize,
                token_count: self.token_count as usize,
                hash: self.hash,
            },
            created_at: self
                .created_at
                .parse::<arkret_canonical::Timestamp>()
                .map(|dt| dt)
                .unwrap_or_else(|_| arkret_canonical::Timestamp::now()),
            updated_at: self
                .updated_at
                .parse::<arkret_canonical::Timestamp>()
                .map(|dt| dt)
                .unwrap_or_else(|_| arkret_canonical::Timestamp::now()),
        }
    }
}

#[derive(sqlx::FromRow)]
struct ChunkWithEmbeddingRow {
    id: String,
    source: String,
    content: String,
    file_path: Option<String>,
    line_start: i32,
    line_end: i32,
    token_count: i32,
    hash: String,
    created_at: String,
    updated_at: String,
    embedding: Vec<u8>,
}

impl ChunkWithEmbeddingRow {
    fn into_chunk(self) -> MemoryChunk {
        let source = match self.source.as_str() {
            "file" => MemorySource::File,
            "session" => MemorySource::Session,
            "qmd" => MemorySource::Qmd,
            _ => MemorySource::Manual,
        };

        let embedding = VectorStorage::bytes_to_embedding(&self.embedding);

        MemoryChunk {
            id: self.id,
            source,
            content: self.content,
            embedding: Some(embedding),
            metadata: MemoryMetadata {
                file_path: self.file_path,
                line_start: self.line_start as usize,
                line_end: self.line_end as usize,
                token_count: self.token_count as usize,
                hash: self.hash,
            },
            created_at: self
                .created_at
                .parse::<arkret_canonical::Timestamp>()
                .map(|dt| dt)
                .unwrap_or_else(|_| arkret_canonical::Timestamp::now()),
            updated_at: self
                .updated_at
                .parse::<arkret_canonical::Timestamp>()
                .map(|dt| dt)
                .unwrap_or_else(|_| arkret_canonical::Timestamp::now()),
        }
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }

    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let mag_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let mag_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();

    if mag_a == 0.0 || mag_b == 0.0 {
        return 0.0;
    }

    dot / (mag_a * mag_b)
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    fn chunk(id: &str, content: &str) -> MemoryChunk {
        MemoryChunk {
            id: id.to_owned(),
            source: MemorySource::File,
            content: content.to_owned(),
            embedding: Some(vec![1.0, 0.0]),
            metadata: MemoryMetadata {
                file_path: Some("notes.md".to_owned()),
                line_start: 1,
                line_end: 1,
                token_count: 1,
                hash: content.to_owned(),
            },
            created_at: arkret_canonical::Timestamp::now(),
            updated_at: arkret_canonical::Timestamp::now(),
        }
    }

    #[tokio::test]
    async fn replacement_repairs_legacy_duplicates_and_rolls_back_failed_writes() {
        let dir = tempfile::tempdir().unwrap();
        let storage = VectorStorage::new(&dir.path().join("test.db"), 2)
            .await
            .unwrap();
        let meta = MemoryIndexMeta {
            algorithm: 1,
            sessions: false,
            model: "a".into(),
            provider: "test".into(),
            chunk_tokens: 10,
            chunk_overlap: 1,
            vector_dims: 2,
            indexed_at: arkret_canonical::Timestamp::now(),
        };
        for id in ["old1", "old2"] {
            storage.insert_chunk(&chunk(id, "old")).await.unwrap();
        }
        let mut update = storage.stage().await.unwrap();
        update
            .file(&MemorySource::File, Path::new("notes.md"), "new", false)
            .await
            .unwrap();
        update.append(&[chunk("new", "new")]).await.unwrap();
        update.publish(&meta, true).await.unwrap();
        assert_eq!(storage.get_chunk_count().await.unwrap(), 1);
        assert!(storage.get_embedding("old1").await.unwrap().is_none());
        sqlx::query("CREATE TRIGGER fail_insert BEFORE INSERT ON chunks WHEN NEW.content='fail' BEGIN SELECT RAISE(ABORT,'injected'); END").execute(&storage.pool).await.unwrap();
        let mut update = storage.stage().await.unwrap();
        update
            .append(&[chunk("a", "pass"), chunk("b", "fail")])
            .await
            .unwrap();
        assert!(update.publish(&meta, true).await.is_err());
        assert_eq!(storage.search_fts("new", 1).await.unwrap().len(), 1);
        assert_eq!(
            storage
                .source_file_hashes(&MemorySource::File)
                .await
                .unwrap()["notes.md"],
            "new"
        );
        let update = storage.stage().await.unwrap();
        storage
            .insert_chunk(&chunk("legacy", "legacy"))
            .await
            .unwrap();
        assert!(update.publish(&meta, true).await.is_err());
        storage
            .stage()
            .await
            .unwrap()
            .publish(&meta, false)
            .await
            .unwrap();
        assert_eq!(storage.get_chunk_count().await.unwrap(), 0);
    }

    // Run one size per process so a peak working set can be recorded externally.
    #[tokio::test]
    #[ignore = "local 10k / 100k search benchmark"]
    async fn retrieval_baseline() {
        let n: i64 = std::env::var("SAVFOX_BENCH_CHUNKS")
            .unwrap()
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = VectorStorage::new(&dir.path().join("bench.db"), 16)
            .await
            .unwrap();
        sqlx::query("WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<?)
            INSERT INTO chunks SELECT i,'file',CASE WHEN i%100=0 THEN 'red quick fox' ELSE 'blue' END,
            NULL,1,1,1,'','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z' FROM ids")
            .bind(n).execute(&storage.pool).await.unwrap();
        sqlx::query("INSERT INTO embeddings SELECT id,? FROM chunks")
            .bind(VectorStorage::embedding_to_bytes(&[1.0; 16]))
            .execute(&storage.pool)
            .await
            .unwrap();
        for vector in [false, true] {
            let mut elapsed = Vec::new();
            for _ in 0..21 {
                let start = std::time::Instant::now();
                let results = if vector {
                    storage.search_similar(&[1.0; 16], 10).await
                } else {
                    storage.search_fts("fox red", 10).await
                }
                .unwrap();
                assert_eq!(results.len(), 10);
                elapsed.push(start.elapsed());
            }
            elapsed.remove(0);
            elapsed.sort();
            eprintln!("n={n} vector={vector} p95={:?}", elapsed[18]);
        }
    }

    #[tokio::test]
    async fn keyword_rank_precedes_limit_and_symbols_are_literal() {
        let storage = VectorStorage::new(Path::new(":memory:"), 2).await.unwrap();
        for (id, content) in [
            ("old", "red fox red fox"),
            ("new", "red quick fox newer"),
            ("code", "snake_case 中文 搜索"),
            ("symbol", "% _"),
            ("noise", "red blue"),
        ] {
            storage.insert_chunk(&chunk(id, content)).await.unwrap();
        }
        for (query, id) in [
            ("fox red", "old"),
            ("中文 搜索", "code"),
            ("snake_case", "code"),
            ("%", "symbol"),
            ("_", "symbol"),
        ] {
            assert_eq!(storage.search_fts(query, 1).await.unwrap()[0].0.id, id);
        }
        assert_eq!(storage.search_fts("red fox", 10).await.unwrap().len(), 2);
        assert!(storage.search_fts("   ", 1).await.unwrap().is_empty());
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn top_k_is_bounded_and_matches_stable_full_sort() {
        let mut heap = BinaryHeap::new();
        let mut reference = Vec::new();
        for ordinal in 0..10_000 {
            let score = ((ordinal * 37) % 101) as f32 / 100.0;
            reference.push((ordinal.to_string(), score));
            retain_top_k(
                &mut heap,
                RankedChunk {
                    id: ordinal.to_string(),
                    score,
                    ordinal,
                },
                7,
            );
            assert!(heap.len() <= 7);
        }
        reference.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        reference.truncate(7);
        let mut retained = heap.into_vec();
        retained.sort_unstable();
        assert_eq!(
            retained
                .into_iter()
                .map(|candidate| (candidate.id, candidate.score))
                .collect::<Vec<_>>(),
            reference
        );
    }

    #[test]
    fn top_k_handles_zero_limit_and_undefined_scores() {
        let mut heap = BinaryHeap::new();
        retain_top_k(
            &mut heap,
            RankedChunk {
                id: "none".to_owned(),
                score: 1.0,
                ordinal: 0,
            },
            0,
        );
        assert!(heap.is_empty());
        retain_top_k(
            &mut heap,
            RankedChunk {
                id: "nan".to_owned(),
                score: f32::NAN,
                ordinal: 0,
            },
            1,
        );
        retain_top_k(
            &mut heap,
            RankedChunk {
                id: "valid".to_owned(),
                score: -1.0,
                ordinal: 1,
            },
            1,
        );
        assert_eq!(heap.pop().unwrap().id, "valid");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn streamed_search_matches_full_sort_and_returns_winner_metadata() {
        let storage = VectorStorage::new(Path::new(":memory:"), 2).await.unwrap();
        let mut reference = Vec::new();
        for ordinal in 0..64 {
            // Repeated scores deliberately exercise stable insertion-order ties.
            let embedding = vec![(ordinal % 5) as f32 - 2.0, 1.0];
            let chunk = MemoryChunk {
                id: ordinal.to_string(),
                source: MemorySource::Manual,
                content: format!("content {ordinal}"),
                embedding: Some(embedding.clone()),
                metadata: MemoryMetadata {
                    file_path: None,
                    line_start: 1,
                    line_end: 1,
                    token_count: 2,
                    hash: String::new(),
                },
                created_at: arkret_canonical::Timestamp::now(),
                updated_at: arkret_canonical::Timestamp::now(),
            };
            storage.insert_chunk(&chunk).await.unwrap();
            reference.push((chunk.id, cosine_similarity(&[1.0, 0.0], &embedding)));
        }
        reference.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        for limit in [0, 1, 7, 100] {
            let results = storage.search_similar(&[1.0, 0.0], limit).await.unwrap();
            let actual = results
                .iter()
                .map(|(chunk, score)| (chunk.id.clone(), *score))
                .collect::<Vec<_>>();
            assert_eq!(
                actual,
                reference.iter().take(limit).cloned().collect::<Vec<_>>()
            );
            for (chunk, _) in results {
                assert_eq!(chunk.content, format!("content {}", chunk.id));
                assert!(chunk.embedding.is_some());
            }
        }
        storage.pool.close().await;
        assert!(
            storage
                .search_similar(&[1.0, 0.0], 0)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
