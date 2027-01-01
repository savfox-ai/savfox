use std::path::{Path, PathBuf};

use savfox_utils::home_dir::LOGS_SUBDIR;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use tracing::error;

use super::audit_log::AuditEvent;

const CHANNEL_SIZE: usize = 1024;
const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
const MAX_BATCH: usize = 64;

type Ack = oneshot::Sender<std::io::Result<()>>;

enum Command {
    Record(Box<AuditEvent>, Ack),
    Shutdown(Ack),
}

fn unavailable() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "gateway audit writer unavailable",
    )
}

#[derive(Clone)]
pub struct AuditStore {
    tx: mpsc::Sender<Command>,
}

impl AuditStore {
    #[must_use]
    pub fn new(home: &Path) -> Self {
        let (tx, rx) = mpsc::channel(CHANNEL_SIZE);
        tokio::spawn(Self::write_events(
            rx,
            home.join(LOGS_SUBDIR).join("audit.log"),
            MAX_FILE_BYTES,
        ));
        Self { tx }
    }

    async fn submit(&self, command: impl FnOnce(Ack) -> Command) -> std::io::Result<()> {
        let (ack, done) = oneshot::channel();
        self.tx
            .send(command(ack))
            .await
            .map_err(|_| unavailable())?;
        done.await.map_err(|_| unavailable())?
    }

    pub async fn log(&self, event: AuditEvent) -> std::io::Result<()> {
        self.submit(|ack| Command::Record(Box::new(event), ack))
            .await
    }

    pub async fn shutdown(&self) -> std::io::Result<()> {
        self.submit(Command::Shutdown).await
    }

    async fn write_events(mut rx: mpsc::Receiver<Command>, path: PathBuf, limit: u64) {
        let mut batch = Vec::with_capacity(MAX_BATCH);
        let mut events = Vec::with_capacity(MAX_BATCH);
        let mut receipts = Vec::with_capacity(MAX_BATCH);
        let mut shutdown = Vec::new();
        let mut failed = false;
        while rx.recv_many(&mut batch, MAX_BATCH).await > 0 {
            for command in batch.drain(..) {
                match command {
                    Command::Record(event, ack) => {
                        events.push(*event);
                        receipts.push(ack);
                    }
                    Command::Shutdown(ack) => {
                        // Drain even messages admitted concurrently with shutdown.
                        rx.close();
                        shutdown.push(ack);
                    }
                }
            }
            if events.is_empty() {
                continue;
            }
            let result = Self::append_batch(&path, &events, limit).await;
            if let Err(error) = &result {
                failed = true;
                error!(%error, events = events.len(), "failed to persist gateway audit batch");
            }
            for ack in receipts.drain(..) {
                let _ = ack.send(
                    result
                        .as_ref()
                        .map(|_| ())
                        .map_err(|e| std::io::Error::new(e.kind(), e.to_string())),
                );
            }
            events.clear();
        }
        for ack in shutdown {
            let _ = ack.send(if failed {
                Err(std::io::Error::other("gateway audit persistence failed"))
            } else {
                Ok(())
            });
        }
    }

    async fn append_batch(path: &Path, batch: &[AuditEvent], limit: u64) -> std::io::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("missing audit directory"))?;
        tokio::fs::create_dir_all(parent).await?;
        let mut bytes = Vec::new();
        for event in batch {
            serde_json::to_writer(&mut bytes, event)?;
            bytes.push(b'\n');
        }
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.len() > 0 && meta.len().saturating_add(bytes.len() as u64) > limit => {
                let rotated = parent.join(format!("audit_{}.log", uuid::Uuid::now_v7()));
                tokio::fs::rename(path, rotated).await?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(path).await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
        file.sync_data().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_drains_admitted_records_across_batches_and_closes_all_senders() {
        let home = tempfile::tempdir().unwrap();
        let store = AuditStore::new(home.path());
        let mut receipts = Vec::new();
        for _ in 0..=MAX_BATCH {
            let (ack, done) = oneshot::channel();
            store
                .tx
                .try_send(Command::Record(
                    Box::new(AuditEvent::auth_success("operator", "bearer")),
                    ack,
                ))
                .unwrap();
            receipts.push(done);
        }
        store.clone().shutdown().await.unwrap();
        let log = tokio::fs::read_to_string(home.path().join(LOGS_SUBDIR).join("audit.log"))
            .await
            .unwrap();
        assert_eq!(log.lines().count(), receipts.len());
        for receipt in receipts {
            receipt.await.unwrap().unwrap();
        }
        assert!(
            store
                .log(AuditEvent::auth_success("operator", "bearer"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn persistence_failure_reaches_request_and_shutdown() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = AuditStore::new(file.path());
        assert!(
            store
                .log(AuditEvent::auth_success("operator", "bearer"))
                .await
                .is_err()
        );
        assert!(store.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn rotation_preserves_every_record_and_unrelated_logs() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("audit.log");
        let other = home.path().join("server.log");
        tokio::fs::write(&other, "other").await.unwrap();
        for count in [2, 1, 1] {
            let events = (0..count)
                .map(|_| AuditEvent::auth_success("operator", "bearer"))
                .collect::<Vec<_>>();
            AuditStore::append_batch(&path, &events, 1).await.unwrap();
        }
        let mut ids = std::collections::HashSet::new();
        let mut files = tokio::fs::read_dir(home.path()).await.unwrap();
        while let Some(entry) = files.next_entry().await.unwrap() {
            if entry.path() == other {
                continue;
            }
            for line in tokio::fs::read_to_string(entry.path())
                .await
                .unwrap()
                .lines()
            {
                assert!(ids.insert(serde_json::from_str::<AuditEvent>(line).unwrap().id));
            }
        }
        assert_eq!(ids.len(), 4);
        assert_eq!(tokio::fs::read_to_string(other).await.unwrap(), "other");
    }
}
