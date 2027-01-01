//! Background cron/scheduler service.
//!
//! Provides timer-based job scheduling with persistent JSON storage,
//! multiple schedule types (cron expressions, intervals, one-shot timestamps),
//! job execution via agent turns or system events, exponential backoff on errors,
//! and run history logging.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use savfox_core::cron::{
    CronDelivery, CronJob, CronJobState, CronPayload, CronRunEntry, CronSchedule,
    CronServiceStatus, CronSessionTarget,
};
use tokio::sync::{Notify, RwLock, mpsc};
use tracing::{info, warn};

use crate::session_bridge::GatewayChannel;

// ─── Backoff Schedule ──────────────────────────────────────────────────────

/// Exponential backoff delays for consecutive errors.
const BACKOFF_SCHEDULE: &[Duration] = &[
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(900),
    Duration::from_secs(3600),
];

fn backoff_delay(consecutive_errors: u32) -> Duration {
    let idx = (consecutive_errors as usize).min(BACKOFF_SCHEDULE.len() - 1);
    BACKOFF_SCHEDULE[idx]
}

fn payload_timeout_secs(payload: &CronPayload) -> u64 {
    match payload {
        CronPayload::AgentTurn {
            timeout_secs: Some(timeout_secs),
            ..
        } if *timeout_secs > 0 => *timeout_secs,
        _ => 600,
    }
}

fn preview_reply(reply: String) -> String {
    if reply.len() > 200 {
        format!("{}...", &reply[..reply.floor_char_boundary(200)])
    } else {
        reply
    }
}

// Catch panics while polling a payload so the scheduler can record an error,
// release the running marker, and apply the same backoff as other failures.
async fn isolate_payload(
    payload: impl std::future::Future<Output = Result<Option<String>, String>>,
) -> Result<Option<String>, String> {
    std::panic::AssertUnwindSafe(payload)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err("cron payload panicked".to_owned()))
}

// ─── Cron Service ──────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum CronError {
    #[error("job '{0}' not found")]
    NotFound(String),
    #[error("job '{0}' is already running")]
    AlreadyRunning(String),
    #[error("cron storage failed: {0}")]
    Storage(String),
}

const MAX_SCHEDULED: usize = 4;

struct Running<'a>(&'a CronService, String);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running().remove(&self.1);
        self.0.changed.notify_one();
    }
}

#[derive(Debug, Default)]
struct JobSnapshot {
    jobs: HashMap<String, CronJob>,
    // Startup recalculates due times, so reserializing jobs cannot identify the file we read.
    persisted: Option<Vec<u8>>,
}

fn read_jobs(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Background cron service that manages and executes scheduled jobs.
#[derive(Debug)]
pub struct CronService {
    /// Directory for cron data files.
    data_dir: PathBuf,
    /// All jobs keyed by ID.
    jobs: Arc<RwLock<JobSnapshot>>,
    /// Currently running job IDs — used for status reporting and
    /// preventing concurrent execution of the same job.
    running_jobs: std::sync::Mutex<HashSet<String>>,
    changed: Arc<Notify>,
    initialized: tokio::sync::OnceCell<()>,
}

impl CronService {
    /// Create a new cron service rooted at the given directory.
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            jobs: Default::default(),
            running_jobs: Default::default(),
            changed: Arc::new(Notify::new()),
            initialized: tokio::sync::OnceCell::new(),
        }
    }

    /// Create from SAVFOX_HOME.
    #[must_use]
    pub fn from_home(home: &Path) -> Self {
        Self::new(home.join("cron"))
    }

    fn jobs_path(&self) -> PathBuf {
        self.data_dir.join("jobs.json")
    }

    fn runs_dir(&self) -> PathBuf {
        self.data_dir.join("runs")
    }

    /// Ensure data directories exist.
    async fn ensure_dirs(&self) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.data_dir).await?;
        tokio::fs::create_dir_all(self.runs_dir()).await?;
        Ok(())
    }

    /// Never let an unreadable job file become an empty, writable store.
    pub async fn init(&self) -> Result<(), CronError> {
        self.initialized
            .get_or_try_init(|| async {
                let path = self.jobs_path();
                let persisted = tokio::task::spawn_blocking(move || read_jobs(&path))
                    .await
                    .map_err(|e| CronError::Storage(e.to_string()))?
                    .map_err(|e| CronError::Storage(e.to_string()))?;
                let mut jobs: HashMap<String, CronJob> = persisted
                    .as_deref()
                    .map(serde_json::from_slice)
                    .transpose()
                    .map_err(|e| CronError::Storage(e.to_string()))?
                    .unwrap_or_default();
                let now = crate::json_store::now_ms();
                for job in jobs.values_mut().filter(|job| job.state.enabled) {
                    job.state.next_run_at_ms = job.schedule.next_run_ms(now);
                }
                *self.jobs.write().await = JobSnapshot { jobs, persisted };
                Ok(())
            })
            .await
            .copied()
    }

    async fn commit<T>(
        &self,
        change: impl FnOnce(&mut HashMap<String, CronJob>) -> Result<T, CronError>,
    ) -> Result<T, CronError> {
        self.init().await?;
        let mut published = self.jobs.clone().write_owned().await;
        let mut candidate = published.jobs.clone();
        let result = change(&mut candidate)?;
        let path = self.jobs_path();
        let changed = Arc::clone(&self.changed);
        // Move the guard with the write. Even if the caller disconnects after
        // dispatch, rename and publication finish together before another writer.
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let bytes = serde_json::to_vec_pretty(&candidate)?;
            // Lock a stable sibling since the data file is replaced on commit.
            std::fs::create_dir_all(path.parent().expect("jobs.json has a parent"))?;
            let lock = std::fs::File::options()
                .create(true)
                .append(true)
                .read(true)
                .open(path.with_extension("lock"))?;
            lock.lock()?;
            if read_jobs(&path)? != published.persisted {
                return Err(std::io::Error::other(
                    "jobs.json changed externally, restart the gateway",
                ));
            }
            savfox_utils::fs::write_atomically(&path, &bytes, Some(0o600))?;
            *published = JobSnapshot {
                jobs: candidate,
                persisted: Some(bytes),
            };
            changed.notify_one();
            Ok(())
        })
        .await
        .map_err(|e| CronError::Storage(e.to_string()))?
        .map_err(|e| CronError::Storage(e.to_string()))?;
        Ok(result)
    }

    /// Start the background timer loop. Returns a handle for shutdown.
    pub(crate) fn start(self: &Arc<Self>, channel: Arc<GatewayChannel>) -> mpsc::Sender<()> {
        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        let service = Arc::clone(self);
        tokio::spawn(async move {
            service
                .schedule(shutdown_rx, crate::json_store::now_ms, |job| {
                    let channel = Arc::clone(&channel);
                    let service = Arc::clone(&service);
                    async move { service.run_and_record(&job, &channel).await }
                })
                .await;
        });
        shutdown_tx
    }

    fn running(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.running_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn claim(&self, id: &str) -> Result<Running<'_>, CronError> {
        self.running()
            .insert(id.to_owned())
            .then(|| Running(self, id.to_owned()))
            .ok_or_else(|| CronError::AlreadyRunning(id.to_owned()))
    }

    // In-flight futures belong to this loop. Dropping it cancels all outstanding
    // work and releases each ID, including a payload blocked on external IO.
    async fn schedule<F: Future<Output = Result<(), CronError>>>(
        &self,
        mut shutdown: mpsc::Receiver<()>,
        now: impl Fn() -> u64,
        run: impl Fn(CronJob) -> F,
    ) {
        let mut active = FuturesUnordered::new();
        loop {
            let mut delay = 60_000;
            if active.len() < MAX_SCHEDULED {
                let now_ms = now();
                let mut due = {
                    let jobs = &self.jobs.read().await.jobs;
                    let running = self.running();
                    jobs.values()
                        .filter_map(|job| {
                            let next = job.state.next_run_at_ms?;
                            if !job.state.enabled || running.contains(&job.id) {
                                return None;
                            }
                            if next > now_ms {
                                delay = delay.min(next - now_ms);
                                return None;
                            }
                            Some((next, job.clone()))
                        })
                        .collect::<Vec<_>>()
                };
                due.sort_unstable_by(|a, b| (a.0, &a.1.id).cmp(&(b.0, &b.1.id)));
                for (_, job) in due.into_iter().take(MAX_SCHEDULED - active.len()) {
                    let Ok(guard) = self.claim(&job.id) else {
                        continue;
                    };
                    let run = &run;
                    let now = &now;
                    active.push(async move {
                        let _guard = guard;
                        // No queued snapshot can outlive a delete, disable or reschedule.
                        if self.jobs.read().await.jobs.get(&job.id) != Some(&job)
                            || !job.state.enabled
                            || job.state.next_run_at_ms.is_none_or(|t| t > now())
                        {
                            return;
                        }
                        if let Err(err) = run(job).await {
                            warn!("cron execution failed: {err}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    });
                }
            }
            tokio::select! {
                biased;
                _ = shutdown.recv() => break,
                Some(()) = active.next(), if !active.is_empty() => {},
                _ = self.changed.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {},
            }
        }
    }

    async fn run_and_record(
        &self,
        job: &CronJob,
        channel: &Arc<GatewayChannel>,
    ) -> Result<(), CronError> {
        let start_ms = crate::json_store::now_ms();
        info!(job_id = %job.id, job_name = %job.name, "executing cron job");
        let timeout_secs = payload_timeout_secs(&job.payload);
        let session_id = self.session_id_for_job(job).await?;

        let result = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            isolate_payload(self.execute_payload(job, channel, session_id.as_deref())),
        )
        .await;

        let finish_ms = crate::json_store::now_ms();

        let (status, error_msg, result_preview) = match result {
            Ok(Ok(preview)) => ("ok".to_owned(), None, preview),
            Ok(Err(err)) => ("error".to_owned(), Some(err), None),
            Err(_) => (
                "timeout".to_owned(),
                Some(format!("job timed out ({timeout_secs}s)")),
                None,
            ),
        };

        // Log the run.
        let run_entry = CronRunEntry {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
            started_at_ms: start_ms,
            finished_at_ms: finish_ms,
            status: status.clone(),
            error: error_msg.clone(),
            result_preview: result_preview.clone(),
        };
        self.log_run(&run_entry).await;

        let now = crate::json_store::now_ms();
        self.commit(|jobs| {
            let stored = jobs
                .get_mut(&run_entry.job_id)
                .ok_or_else(|| CronError::NotFound(run_entry.job_id.clone()))?;
            let mut expected = job.clone();
            expected
                .state
                .main_session_id
                .clone_from(&stored.state.main_session_id);
            if *stored != expected {
                return Ok(());
            }
            let job = stored;
            job.state.last_run_at_ms = Some(finish_ms);
            job.state.last_status = Some(status.clone());

            if status == "ok" {
                job.state.consecutive_errors = 0;

                // For one-shot "at" jobs, disable after execution.
                if matches!(job.schedule, CronSchedule::At { .. }) {
                    job.state.enabled = false;
                    job.state.next_run_at_ms = None;
                } else {
                    job.state.next_run_at_ms = job.schedule.next_run_ms(now);
                }
            } else {
                job.state.consecutive_errors += 1;

                // Apply backoff.
                let delay = backoff_delay(job.state.consecutive_errors);
                job.state.next_run_at_ms = Some(now + delay.as_millis() as u64);

                // Disable after 5 consecutive errors for one-shot jobs.
                if matches!(job.schedule, CronSchedule::At { .. })
                    && job.state.consecutive_errors >= 5
                {
                    job.state.enabled = false;
                    job.state.next_run_at_ms = None;
                    warn!(job_id = %job.id, "one-shot job disabled after 5 consecutive errors");
                }
            }

            Ok(())
        })
        .await?;

        // Deliver results if configured.
        if job.delivery.mode == "announce" {
            let message = if status == "ok" {
                format!(
                    "Cron job `{}` completed successfully.{}",
                    job.name,
                    result_preview.map(|p| format!("\n{p}")).unwrap_or_default()
                )
            } else {
                format!(
                    "Cron job `{}` failed: {}",
                    job.name,
                    error_msg.unwrap_or_else(|| "unknown error".to_owned())
                )
            };

            if let Some(channel_id) = &job.delivery.channel
                && let Err(err) = channel
                    .send_platform_message(channel_id, &message, None, None, None)
                    .await
            {
                warn!(job_id = %job.id, "failed to deliver cron result: {err}");
            }
        }
        Ok(())
    }

    async fn session_id_for_job(&self, job: &CronJob) -> Result<Option<String>, CronError> {
        if !matches!(job.session_target, CronSessionTarget::Main) {
            return Ok(None);
        }
        if let Some(id) = &job.state.main_session_id {
            return Ok(Some(id.clone()));
        }
        self.commit(|jobs| {
            let stored = jobs
                .get_mut(&job.id)
                .ok_or_else(|| CronError::NotFound(job.id.clone()))?;
            let id = stored
                .state
                .main_session_id
                .get_or_insert_with(|| uuid::Uuid::now_v7().to_string());
            Ok(Some(id.clone()))
        })
        .await
    }

    /// Execute the payload for a job.
    async fn execute_payload(
        &self,
        job: &CronJob,
        channel: &Arc<GatewayChannel>,
        session_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        match &job.payload {
            CronPayload::SystemEvent { text } => {
                match channel
                    .invoke_agent_text_in_session(text, "default", session_id)
                    .await
                {
                    Ok(reply) => Ok(Some(preview_reply(reply))),
                    Err(err) => Err(format!("agent invocation failed: {err}")),
                }
            }
            CronPayload::AgentTurn {
                message,
                model,
                timeout_secs: _,
            } => {
                let model = model.as_deref().unwrap_or("default");
                match channel
                    .invoke_agent_text_in_session(message, model, session_id)
                    .await
                {
                    Ok(reply) => Ok(Some(preview_reply(reply))),
                    Err(err) => Err(format!("agent turn failed: {err}")),
                }
            }
        }
    }

    /// Log a run entry to the job's run log file.
    async fn log_run(&self, entry: &CronRunEntry) {
        let _ = self.ensure_dirs().await;
        let path = self.runs_dir().join(format!("{}.jsonl", entry.job_id));
        let line = match serde_json::to_string(entry) {
            Ok(json) => format!("{json}\n"),
            Err(_) => return,
        };
        // Append directly instead of read-all-then-rewrite.
        use tokio::io::AsyncWriteExt;
        match tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(line.as_bytes()).await {
                    warn!("failed to append to run log: {err}");
                }
            }
            Err(err) => {
                warn!("failed to open run log: {err}");
            }
        }
    }

    // ─── Public API ────────────────────────────────────────────────────────

    /// List all jobs.
    pub async fn list_jobs(&self) -> Vec<CronJob> {
        let jobs = &self.jobs.read().await.jobs;
        jobs.values().cloned().collect()
    }

    /// Get a job by ID.
    pub async fn get_job(&self, id: &str) -> Option<CronJob> {
        let jobs = &self.jobs.read().await.jobs;
        jobs.get(id).cloned()
    }

    /// Get service status.
    pub async fn status(&self) -> CronServiceStatus {
        let jobs = &self.jobs.read().await.jobs;
        let total = jobs.len();
        let enabled = jobs.values().filter(|j| j.state.enabled).count();
        CronServiceStatus {
            enabled: true,
            total_jobs: total,
            enabled_jobs: enabled,
            running_jobs: self.running().len(),
        }
    }

    /// Add a new job. Returns the job ID.
    pub async fn add_job(
        &self,
        name: String,
        schedule: CronSchedule,
        payload: CronPayload,
        delivery: CronDelivery,
        session_target: CronSessionTarget,
        agent_id: Option<String>,
    ) -> Result<String, CronError> {
        let now = crate::json_store::now_ms();
        let id = uuid::Uuid::now_v7().to_string();
        let next_run = schedule.next_run_ms(now);

        let job = CronJob {
            id: id.clone(),
            name,
            agent_id,
            schedule,
            payload,
            delivery,
            session_target,
            state: CronJobState {
                enabled: true,
                next_run_at_ms: next_run,
                ..Default::default()
            },
            created_at_ms: now,
        };

        self.commit(|jobs| {
            jobs.insert(id.clone(), job);
            Ok(id)
        })
        .await
    }

    /// Update an existing job.
    pub async fn update_job(
        &self,
        id: &str,
        name: Option<String>,
        schedule: Option<CronSchedule>,
        payload: Option<CronPayload>,
        delivery: Option<CronDelivery>,
        session_target: Option<CronSessionTarget>,
        agent_id: Option<Option<String>>,
        enabled: Option<bool>,
    ) -> Result<CronJob, CronError> {
        self.commit(|jobs| {
            let now = crate::json_store::now_ms();
            let job = jobs
                .get_mut(id)
                .ok_or_else(|| CronError::NotFound(id.to_owned()))?;

            if let Some(name) = name {
                job.name = name;
            }
            if let Some(schedule) = schedule {
                job.schedule = schedule;
                job.state.next_run_at_ms = if job.state.enabled {
                    job.schedule.next_run_ms(now)
                } else {
                    None
                };
            }
            if let Some(payload) = payload {
                job.payload = payload;
            }
            if let Some(delivery) = delivery {
                job.delivery = delivery;
            }
            if let Some(session_target) = session_target {
                job.session_target = session_target;
            }
            if let Some(agent_id) = agent_id {
                job.agent_id = agent_id;
            }
            if let Some(enabled) = enabled {
                job.state.enabled = enabled;
                job.state.next_run_at_ms = if enabled {
                    job.schedule.next_run_ms(now)
                } else {
                    None
                };
            }

            Ok(job.clone())
        })
        .await
    }

    /// Remove a job by ID.
    pub async fn remove_job(&self, id: &str) -> Result<bool, CronError> {
        match self
            .commit(|jobs| {
                jobs.remove(id)
                    .map(|_| true)
                    .ok_or_else(|| CronError::NotFound(id.to_owned()))
            })
            .await
        {
            Err(CronError::NotFound(_)) => Ok(false),
            result => result,
        }
    }

    /// Manually trigger a job (run immediately).
    pub(crate) async fn run_job(
        &self,
        id: &str,
        channel: &Arc<GatewayChannel>,
    ) -> Result<(), CronError> {
        let job = self
            .get_job(id)
            .await
            .ok_or_else(|| CronError::NotFound(id.to_owned()))?;
        let _guard = self.claim(id)?;
        self.run_and_record(&job, channel).await
    }

    /// Get run history for a job.
    pub async fn get_runs(&self, job_id: &str, limit: usize) -> Vec<CronRunEntry> {
        let path = self.runs_dir().join(format!("{job_id}.jsonl"));
        let data = match tokio::fs::read_to_string(&path).await {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };

        let mut runs: Vec<CronRunEntry> = data
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();

        // Return most recent first, limited.
        runs.reverse();
        runs.truncate(limit);
        runs
    }
}

/// Create a `CronService` from the SAVFOX_HOME env or default.
pub fn create_cron_service() -> Arc<CronService> {
    let home = std::env::var("SAVFOX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".savfox")
        });
    Arc::new(CronService::from_home(&home))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn add(service: &CronService, name: &str) -> Result<String, CronError> {
        service
            .add_job(
                name.into(),
                CronSchedule::Every {
                    interval_secs: 60,
                    anchor_ms: 0,
                },
                CronPayload::SystemEvent {
                    text: "test".into(),
                },
                CronDelivery::default(),
                CronSessionTarget::Main,
                None,
            )
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn schedule_wakes_bypasses_slow_jobs_rechecks_and_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(CronService::from_home(dir.path()));
        service.init().await.unwrap();
        let (stop, shutdown) = mpsc::channel(1);
        let (started, mut events) = mpsc::unbounded_channel();
        let scheduler = service.clone();
        let release = Arc::new(Notify::new());
        let resume = release.clone();
        let handle = tokio::spawn(async move {
            scheduler
                .schedule(
                    shutdown,
                    || u64::MAX,
                    |job| {
                        started.send(job.id).unwrap();
                        let resume = resume.clone();
                        async move {
                            resume.notified().await;
                            Ok(())
                        }
                    },
                )
                .await;
        });
        tokio::task::yield_now().await;
        let mut ids = Vec::new();
        for i in 0..MAX_SCHEDULED {
            let id = add(&service, &i.to_string()).await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_millis(100), events.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                id
            );
            ids.push(id);
        }
        let queued = add(&service, "removed").await.unwrap();
        assert_eq!(service.status().await.running_jobs, MAX_SCHEDULED);
        service.remove_job(&queued).await.unwrap();
        assert!(events.try_recv().is_err());
        // Give the dispatcher a free slot and prove the deleted job is never started.
        for id in ids {
            service.remove_job(&id).await.unwrap();
        }
        let fresh = add(&service, "replacement").await.unwrap();
        let mark = tokio::time::Instant::now();
        release.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), events.recv())
                .await
                .unwrap(),
            Some(fresh)
        );
        assert_eq!(mark.elapsed(), Duration::ZERO);
        stop.send(()).await.unwrap();
        handle.await.unwrap();
        assert_eq!(service.status().await.running_jobs, 0);
    }

    #[tokio::test]
    async fn stale_writers_cannot_overwrite_another_schedulers_commit() {
        let dir = tempfile::tempdir().unwrap();
        let first = CronService::from_home(dir.path());
        let second = CronService::from_home(dir.path());
        first.init().await.unwrap();
        second.init().await.unwrap();
        let (a, b) = tokio::join!(add(&first, "a"), add(&second, "b"));
        assert_ne!(a.is_ok(), b.is_ok());
        let (winner, stale) = if a.is_ok() {
            (&first, &second)
        } else {
            (&second, &first)
        };
        assert!(stale.list_jobs().await.is_empty());
        let before = std::fs::read(winner.jobs_path()).unwrap();
        assert!(add(stale, "c").await.is_err());
        assert_eq!(std::fs::read(winner.jobs_path()).unwrap(), before);
        std::fs::remove_file(winner.jobs_path()).unwrap();
        assert!(add(winner, "d").await.is_err());
        assert_eq!(winner.list_jobs().await.len(), 1);
    }

    #[test]
    fn duplicate_claim_is_rejected_until_release() {
        let service = CronService::new(Default::default());
        let claim = service.claim("id").unwrap();
        assert!(matches!(
            service.claim("id"),
            Err(CronError::AlreadyRunning(_))
        ));
        drop(claim);
        assert!(service.claim("id").is_ok());
    }

    #[tokio::test]
    async fn corrupt_store_is_not_replaced_by_an_empty_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let service = CronService::from_home(dir.path());
        std::fs::create_dir_all(&service.data_dir).unwrap();
        std::fs::write(service.jobs_path(), b"{").unwrap();
        assert!(service.init().await.is_err());
        assert!(add(&service, "blocked").await.is_err());
        assert_eq!(std::fs::read(service.jobs_path()).unwrap(), b"{");
    }

    #[tokio::test]
    async fn failed_replacement_does_not_publish_any_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let service = CronService::from_home(dir.path());
        let id = add(&service, "original").await.unwrap();
        let original = service.get_job(&id).await.unwrap();
        let path = service.jobs_path();
        let saved = dir.path().join("saved.json");
        std::fs::rename(&path, &saved).unwrap();
        // A directory at the destination forces the final rename to fail even as root.
        std::fs::create_dir(&path).unwrap();
        assert!(add(&service, "new").await.is_err());
        assert!(
            service
                .update_job(
                    &id,
                    Some("edited".into()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None
                )
                .await
                .is_err()
        );
        assert!(service.session_id_for_job(&original).await.is_err());
        assert!(service.remove_job(&id).await.is_err());
        assert_eq!(service.list_jobs().await, vec![original]);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&saved, &path).unwrap();
        let reopened = CronService::from_home(dir.path());
        reopened.init().await.unwrap();
        assert_eq!(reopened.get_job(&id).await.unwrap().name, "original");
    }

    #[tokio::test]
    async fn concurrent_commits_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let service = CronService::from_home(dir.path());
        let (a, b) = tokio::join!(add(&service, "a"), add(&service, "b"));
        let (a, b) = (a.unwrap(), b.unwrap());
        let (update, remove) = tokio::join!(
            service.update_job(
                &a,
                Some("edited".into()),
                None,
                None,
                None,
                None,
                None,
                None
            ),
            service.remove_job(&b)
        );
        update.unwrap();
        assert!(remove.unwrap());
        let reopened = CronService::from_home(dir.path());
        reopened.init().await.unwrap();
        assert_eq!(reopened.list_jobs().await.len(), 1);
        assert_eq!(reopened.get_job(&a).await.unwrap().name, "edited");
        assert!(reopened.get_job(&b).await.is_none());
    }

    #[test]
    fn reply_preview_preserves_unicode_boundaries() {
        assert_eq!(
            preview_reply("中".repeat(67)),
            format!("{}...", "中".repeat(66))
        );
        let mixed = format!("{}😀", "a".repeat(199));
        assert_eq!(preview_reply(mixed), format!("{}...", "a".repeat(199)));
        assert_eq!(preview_reply("中".repeat(66)), "中".repeat(66));
    }

    #[tokio::test]
    async fn payload_panic_is_an_error_and_next_payload_can_run() {
        let failure = isolate_payload(async { panic!("provider panic") }).await;
        assert_eq!(failure, Err("cron payload panicked".to_owned()));
        assert_eq!(
            isolate_payload(async { Ok(Some("next job".to_owned())) }).await,
            Ok(Some("next job".to_owned()))
        );
    }
}
