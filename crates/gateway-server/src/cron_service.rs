//! Background cron/scheduler service.
//!
//! Provides timer-based job scheduling with persistent JSON storage,
//! multiple schedule types (cron expressions, intervals, one-shot timestamps),
//! job execution via agent turns or system events, exponential backoff on errors,
//! and run history logging.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use savfox_core::cron::{
    CronDelivery, CronJob, CronJobState, CronPayload, CronRunEntry, CronSchedule,
    CronServiceStatus, CronSessionTarget,
};
use tokio::sync::{OnceCell, RwLock, mpsc};
use tracing::{info, warn};

use crate::channel::GatewayChannel;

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

type Jobs = HashMap<String, CronJob>;

#[derive(Debug, thiserror::Error)]
pub enum CronError {
    #[error("job '{0}' not found")]
    NotFound(String),
    #[error("job '{0}' already running")]
    AlreadyRunning(String),
    #[error("cron storage error: {0}")]
    Storage(String),
}

#[derive(Debug)]
struct JobSnapshot {
    jobs: Jobs,
    // Compare the original bytes before replacing the file. Initialization
    // recomputes next_run_at_ms, so serializing jobs cannot recover this value.
    persisted: Option<Vec<u8>>,
}

fn read_jobs(path: &Path) -> Result<Option<Vec<u8>>, CronError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CronError::Storage(format!("cannot read jobs.json: {err}"))),
    }
}

/// Release the claim on early errors and when an RPC future gets cancelled.
struct RunClaim<'a> {
    running: &'a Mutex<HashSet<String>>,
    id: &'a str,
}

impl Drop for RunClaim<'_> {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.id);
    }
}

/// Background cron service that manages and executes scheduled jobs.
#[derive(Debug)]
pub struct CronService {
    /// Directory for cron data files.
    data_dir: PathBuf,
    jobs: OnceCell<Arc<RwLock<JobSnapshot>>>,
    /// Currently running job IDs — used for status reporting and
    /// preventing concurrent execution of the same job.
    running_jobs: Mutex<HashSet<String>>,
}

impl CronService {
    /// Create a new cron service rooted at the given directory.
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            jobs: OnceCell::new(),
            running_jobs: Mutex::new(HashSet::new()),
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

    /// A failed read never installs an empty snapshot. A repaired store can
    /// be loaded on the next request without restarting the gateway.
    async fn jobs(&self) -> Result<&Arc<RwLock<JobSnapshot>>, CronError> {
        self.jobs
            .get_or_try_init(|| async {
                let path = self.jobs_path();
                tokio::task::spawn_blocking(move || {
                    let persisted = read_jobs(&path)?;
                    let mut jobs: Jobs = match &persisted {
                        None => Jobs::new(),
                        Some(bytes) => serde_json::from_slice(bytes).map_err(|err| {
                            CronError::Storage(format!(
                                "invalid jobs.json at line {}, column {}",
                                err.line(),
                                err.column()
                            ))
                        })?,
                    };
                    let now = crate::json_store::now_ms();
                    for (id, job) in &mut jobs {
                        if id != &job.id {
                            return Err(CronError::Storage(
                                "mismatched job ID in jobs.json".to_owned(),
                            ));
                        }
                        if job.state.enabled {
                            job.state.next_run_at_ms = job.schedule.next_run_ms(now);
                        }
                    }
                    Ok(Arc::new(RwLock::new(JobSnapshot { jobs, persisted })))
                })
                .await
                .map_err(|err| CronError::Storage(err.to_string()))?
            })
            .await
    }

    /// Move the write guard into the blocking task. Even if an RPC is cancelled,
    /// a successful file replacement and publication stay in the same critical section.
    async fn commit<T>(
        &self,
        edit: impl FnOnce(&mut Jobs) -> Result<T, CronError>,
    ) -> Result<T, CronError> {
        let mut current = Arc::clone(self.jobs().await?).write_owned().await;
        let mut next = current.jobs.clone();
        let result = edit(&mut next)?;
        let path = self.jobs_path();
        tokio::task::spawn_blocking(move || {
            if read_jobs(&path)? != current.persisted {
                return Err(CronError::Storage(
                    "jobs.json changed outside the scheduler. Check the file and restart the gateway".to_owned(),
                ));
            }
            if next == current.jobs {
                return Ok(());
            }
            let bytes = serde_json::to_vec_pretty(&next)
                .map_err(|err| CronError::Storage(err.to_string()))?;
            savfox_utils::fs::write_atomically(&path, &bytes, Some(0o600))
                .map_err(|err| CronError::Storage(format!("cannot save jobs.json: {err}")))?;
            *current = JobSnapshot { jobs: next, persisted: Some(bytes) };
            Ok(())
        })
        .await
        .map_err(|err| CronError::Storage(err.to_string()))??;
        Ok(result)
    }

    pub async fn init(&self) {
        if let Err(err) = self.jobs().await {
            warn!("cron scheduling unavailable: {err}");
        }
    }

    /// Start the background timer loop. Returns a handle for shutdown.
    pub(crate) fn start(self: &Arc<Self>, channel: Arc<GatewayChannel>) -> mpsc::Sender<()> {
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        let service = Arc::clone(self);

        tokio::spawn(async move {
            info!("cron service started");
            loop {
                let sleep_ms = service.compute_sleep_ms().await;
                let sleep_dur = Duration::from_millis(sleep_ms.min(60_000)); // Cap at 60s

                tokio::select! {
                    _ = tokio::time::sleep(sleep_dur) => {
                        service.on_timer(&channel).await;
                    }
                    _ = shutdown_rx.recv() => {
                        info!("cron service shutting down");
                        break;
                    }
                }
            }
        });

        shutdown_tx
    }

    /// Compute how long to sleep before the next due job (in ms).
    async fn compute_sleep_ms(&self) -> u64 {
        let Ok(store) = self.jobs().await else {
            return 60_000;
        };
        let snapshot = store.read().await;
        let now = crate::json_store::now_ms();

        let mut min_ms = 60_000u64; // Default: check every 60s

        for job in snapshot.jobs.values() {
            if !job.state.enabled {
                continue;
            }
            if let Some(next) = job.state.next_run_at_ms {
                let delta = next.saturating_sub(now);
                if delta < min_ms {
                    min_ms = delta;
                }
            }
        }

        // At least 1 second.
        min_ms.max(1000)
    }

    /// Timer callback  - find and execute due jobs.
    async fn on_timer(&self, channel: &Arc<GatewayChannel>) {
        let now = crate::json_store::now_ms();
        let Ok(store) = self.jobs().await else {
            return;
        };
        let due: Vec<String> = store
            .read()
            .await
            .jobs
            .values()
            .filter(|job| job.state.enabled && job.state.next_run_at_ms.is_some_and(|t| t <= now))
            .map(|job| job.id.clone())
            .collect();
        for id in due {
            if let Err(err) = self.execute_job(&id, channel, true).await {
                warn!(job_id = %id, "cron job failed: {err}");
            }
        }
    }

    fn claim<'a>(&'a self, id: &'a str) -> Result<RunClaim<'a>, CronError> {
        if !self
            .running_jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_owned())
        {
            return Err(CronError::AlreadyRunning(id.to_owned()));
        }
        Ok(RunClaim {
            running: &self.running_jobs,
            id,
        })
    }

    async fn execute_job(
        &self,
        id: &str,
        channel: &Arc<GatewayChannel>,
        scheduled: bool,
    ) -> Result<(), CronError> {
        let _claim = self.claim(id)?;
        let job = &self.get_job(id).await?;
        if scheduled
            && (!job.state.enabled
                || job
                    .state
                    .next_run_at_ms
                    .is_none_or(|t| t > crate::json_store::now_ms()))
        {
            return Ok(());
        }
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
            if let Some(job) = jobs.get_mut(&run_entry.job_id) {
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
            }
            Ok(())
        })
        .await
        .map_err(|err| {
            CronError::Storage(format!("job ran but its result could not be saved: {err}"))
        })?;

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
        if let Some(session_id) = job.state.main_session_id.clone() {
            return Ok(Some(session_id));
        }
        self.commit(|jobs| {
            let stored = jobs
                .get_mut(&job.id)
                .ok_or_else(|| CronError::NotFound(job.id.clone()))?;
            let session = stored
                .state
                .main_session_id
                .get_or_insert_with(|| uuid::Uuid::now_v7().to_string());
            Ok(Some(session.clone()))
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
    pub async fn list_jobs(&self) -> Result<Vec<CronJob>, CronError> {
        Ok(self
            .jobs()
            .await?
            .read()
            .await
            .jobs
            .values()
            .cloned()
            .collect())
    }

    /// Get a job by ID.
    pub async fn get_job(&self, id: &str) -> Result<CronJob, CronError> {
        self.jobs()
            .await?
            .read()
            .await
            .jobs
            .get(id)
            .cloned()
            .ok_or_else(|| CronError::NotFound(id.to_owned()))
    }

    /// Get service status.
    pub async fn status(&self) -> Result<CronServiceStatus, CronError> {
        let snapshot = self.jobs().await?.read().await;
        Ok(CronServiceStatus {
            enabled: true,
            total_jobs: snapshot.jobs.len(),
            enabled_jobs: snapshot.jobs.values().filter(|j| j.state.enabled).count(),
            running_jobs: self
                .running_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
        })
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
            Ok(())
        })
        .await?;
        info!(job_id = %id, "cron job added");
        Ok(id)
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
    pub async fn remove_job(&self, id: &str) -> Result<(), CronError> {
        self.commit(|jobs| {
            jobs.remove(id)
                .ok_or_else(|| CronError::NotFound(id.to_owned()))?;
            Ok(())
        })
        .await?;
        info!(job_id = %id, "cron job removed");
        Ok(())
    }

    /// Manually trigger a job (run immediately).
    pub(crate) async fn run_job(
        &self,
        id: &str,
        channel: &Arc<GatewayChannel>,
    ) -> Result<(), CronError> {
        self.execute_job(id, channel, false).await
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

    #[test]
    fn duplicate_claims_fail_until_the_first_runner_exits() {
        let service = CronService::new(PathBuf::new());
        let first = service.claim("first").unwrap();
        assert!(matches!(
            service.claim("first"),
            Err(CronError::AlreadyRunning(_))
        ));
        assert!(service.claim("other").is_ok());
        drop(first);
        assert!(service.claim("first").is_ok());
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
