use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use rand::RngExt;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::exec_env::create_env;
use crate::exec_policy::ExecApprovalRequest;
use crate::protocol::ExecCommandSource;
use crate::sandboxing::ExecEnv;
use crate::tools::events::{ToolEmitter, ToolEventCtx, ToolEventStage};
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::runtimes::unified_exec::{
    UnifiedExecRequest as UnifiedExecToolRequest, UnifiedExecRuntime,
};
use crate::tools::sandboxing::ToolCtx;
use crate::truncate::{TruncationPolicy, approx_token_count, formatted_truncate_text};
use crate::unified_exec::async_watcher::{
    emit_exec_end_for_unified_exec, spawn_exit_watcher, start_streaming_output,
};
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;
use crate::unified_exec::process::{OutputBuffer, OutputHandles, UnifiedExecProcess};
use crate::unified_exec::{
    ExecCommandRequest, MAX_UNIFIED_EXEC_PROCESSES, MAX_YIELD_TIME_MS, MIN_EMPTY_YIELD_TIME_MS,
    ProcessEntry, ProcessReservation, ProcessStore, UnifiedExecContext, UnifiedExecError,
    UnifiedExecProcessManager, UnifiedExecResponse, WARNING_UNIFIED_EXEC_PROCESSES,
    WriteStdinRequest, clamp_yield_time, generate_chunk_id, resolve_max_tokens,
};

const UNIFIED_EXEC_ENV: [(&str, &str); 10] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("SAVFOX_CI", "1"),
];

fn apply_unified_exec_env(mut env: HashMap<String, String>) -> HashMap<String, String> {
    for (key, value) in UNIFIED_EXEC_ENV {
        env.insert(key.to_owned(), value.to_owned());
    }
    env
}

struct PreparedProcessHandles {
    shutdown: CancellationToken,
    writer_tx: mpsc::Sender<Vec<u8>>,
    output_buffer: OutputBuffer,
    output_notify: Arc<Notify>,
    cancellation_token: CancellationToken,
    output_closed: CancellationToken,
    command: Vec<String>,
    process_id: String,
    tty: bool,
}

impl UnifiedExecProcessManager {
    async fn reserve_process(&self) -> ProcessReservation {
        let shutdown = self.process_store.lock().await.shutdown.clone();
        let mut ids = self.reserved_ids.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let process_id = if !cfg!(test) && !cfg!(feature = "deterministic_process_ids") {
                // production mode → random
                rand::rng().random_range(1_000..100_000).to_string()
            } else {
                // test or deterministic mode
                let next = ids
                    .iter()
                    .filter_map(|s| s.parse::<i32>().ok())
                    .max()
                    .map(|m| std::cmp::max(m, 999) + 1)
                    .unwrap_or(1000);

                next.to_string()
            };

            if ids.insert(process_id.clone()) {
                return ProcessReservation {
                    id: process_id,
                    ids: Arc::clone(&self.reserved_ids),
                    shutdown,
                };
            }
        }
    }

    pub(crate) async fn exec_command(
        &self,
        request: ExecCommandRequest,
        context: &UnifiedExecContext,
    ) -> Result<UnifiedExecResponse, UnifiedExecError> {
        let reservation = self.reserve_process().await;
        let shutdown = reservation.shutdown.clone();
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(UnifiedExecError::create_process("turn ended during startup".to_owned())),
            result = self.start_reserved(request, context, reservation) => result,
        }
    }

    async fn start_reserved(
        &self,
        request: ExecCommandRequest,
        context: &UnifiedExecContext,
        reservation: ProcessReservation,
    ) -> Result<UnifiedExecResponse, UnifiedExecError> {
        let process_id = reservation.id.clone();
        let cwd = request
            .workdir
            .clone()
            .unwrap_or_else(|| context.turn.cwd.clone());

        let process = Arc::new(
            self.open_session_with_sandbox(&request, cwd.clone(), context)
                .await?,
        );

        let transcript = Arc::clone(&process.transcript);
        let event_ctx = ToolEventCtx::new(
            context.session.as_ref(),
            context.turn.as_ref(),
            &context.call_id,
            None,
        );
        let emitter = ToolEmitter::unified_exec(
            &request.command,
            cwd.clone(),
            ExecCommandSource::UnifiedExecStartup,
            Some(process_id.clone()),
        );
        emitter.emit(event_ctx, ToolEventStage::Begin).await;

        start_streaming_output(&process, context);

        let max_tokens = resolve_max_tokens(request.max_output_tokens);
        let yield_time_ms = clamp_yield_time(request.yield_time_ms);

        let start = Instant::now();
        // For the initial exec_command call, we both stream output to events
        // (via start_streaming_output above) and collect a snapshot here for
        // the tool response body.
        let OutputHandles {
            output_buffer,
            output_notify,
            cancellation_token,
            output_closed,
        } = process.output_handles();
        let deadline = start + Duration::from_millis(yield_time_ms);
        let (collected, drained) = Self::collect_output_until_deadline(
            &output_buffer,
            &output_notify,
            &cancellation_token,
            &output_closed,
            deadline,
        )
        .await;
        let wall_time = Instant::now().saturating_duration_since(start);

        let text = String::from_utf8_lossy(&collected).to_string();
        let output = formatted_truncate_text(&text, TruncationPolicy::Tokens(max_tokens));
        let exit_code = process.exit_code().filter(|_| drained);
        let chunk_id = generate_chunk_id();
        if let Some(exit) = exit_code {
            // Short‑lived command: emit ExecCommandEnd immediately using the
            // same helper as the background watcher, so all end events share
            // one implementation.
            process.output_drained_notify().notified().await;
            emit_exec_end_for_unified_exec(
                Arc::clone(&context.session),
                Arc::clone(&context.turn),
                context.call_id.clone(),
                request.command.clone(),
                cwd,
                Some(process_id.clone()),
                Arc::clone(&transcript),
                output.clone(),
                exit,
                wall_time,
            )
            .await;

            process.check_for_sandbox_denial_with_text(&text).await?;
        } else {
            // Long‑lived command: persist the process so write_stdin can reuse
            // it, and register a background watcher that will emit
            // ExecCommandEnd when the PTY eventually exits (even if no further
            // tool calls are made).
            self.store_process(
                Arc::clone(&process),
                context,
                &request.command,
                cwd.clone(),
                start,
                reservation,
                request.tty,
                Arc::clone(&transcript),
            )
            .await?;
        };

        let original_token_count = approx_token_count(&text);
        let response = UnifiedExecResponse {
            event_call_id: context.call_id.clone(),
            chunk_id,
            wall_time,
            output,
            raw_output: collected,
            process_id: if exit_code.is_some() {
                None
            } else {
                Some(process_id.clone())
            },
            exit_code,
            original_token_count: Some(original_token_count),
            session_command: Some(request.command.clone()),
        };

        Ok(response)
    }

    pub(crate) async fn write_stdin(
        &self,
        request: WriteStdinRequest<'_>,
    ) -> Result<UnifiedExecResponse, UnifiedExecError> {
        let process_id = request.process_id.to_owned();

        let PreparedProcessHandles {
            shutdown,
            writer_tx,
            output_buffer,
            output_notify,
            cancellation_token,
            output_closed,
            command: session_command,
            process_id,
            tty,
        } = self.prepare_process_handles(process_id.as_str()).await?;

        if !request.input.is_empty() {
            if !tty {
                return Err(UnifiedExecError::StdinClosed);
            }
            Self::send_input(
                &writer_tx,
                request.input.as_bytes(),
                &shutdown,
                &cancellation_token,
            )
            .await?;
            // Give the remote process a brief window to react so that we are
            // more likely to capture its output in the poll below.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let max_tokens = resolve_max_tokens(request.max_output_tokens);
        let yield_time_ms = {
            let time_ms = clamp_yield_time(request.yield_time_ms);
            if request.input.is_empty() {
                time_ms.clamp(MIN_EMPTY_YIELD_TIME_MS, MAX_YIELD_TIME_MS)
            } else {
                time_ms
            }
        };
        let start = Instant::now();
        let deadline = start + Duration::from_millis(yield_time_ms);
        let (collected, drained) = Self::collect_output_until_deadline(
            &output_buffer,
            &output_notify,
            &cancellation_token,
            &output_closed,
            deadline,
        )
        .await;
        let wall_time = Instant::now().saturating_duration_since(start);

        let text = String::from_utf8_lossy(&collected).to_string();
        let output = formatted_truncate_text(&text, TruncationPolicy::Tokens(max_tokens));
        let original_token_count = approx_token_count(&text);
        let chunk_id = generate_chunk_id();

        // After polling, refresh_process_state tells us whether the PTY is
        // still alive or has exited and been removed from the store; we session
        // that through so the handler can tag TerminalInteraction with an
        // appropriate process_id and exit_code.
        let status = self
            .refresh_process_state(process_id.as_str(), drained)
            .await;
        let (process_id, exit_code, event_call_id) = match status {
            ProcessStatus::Alive {
                call_id,
                process_id,
            } => (Some(process_id), None, call_id),
            ProcessStatus::Exited { exit_code, entry } => {
                let call_id = entry.call_id.clone();
                (None, Some(exit_code), call_id)
            }
            ProcessStatus::Unknown => {
                return Err(UnifiedExecError::UnknownProcessId {
                    process_id: request.process_id.to_owned(),
                });
            }
        };

        let response = UnifiedExecResponse {
            event_call_id,
            chunk_id,
            wall_time,
            output,
            raw_output: collected,
            process_id,
            exit_code,
            original_token_count: Some(original_token_count),
            session_command: Some(session_command.clone()),
        };

        Ok(response)
    }

    async fn refresh_process_state(&self, process_id: &str, drained: bool) -> ProcessStatus {
        let mut store = self.process_store.lock().await;
        let Some(entry) = store.processes.get(process_id) else {
            return ProcessStatus::Unknown;
        };

        let exit_code = entry.process.exit_code();
        let process_id = entry.process_id.clone();

        if let Some(exit_code) = exit_code.filter(|_| drained) {
            let Some(entry) = store.remove(&process_id) else {
                return ProcessStatus::Unknown;
            };
            ProcessStatus::Exited {
                exit_code,
                entry: Box::new(entry),
            }
        } else {
            ProcessStatus::Alive {
                call_id: entry.call_id.clone(),
                process_id,
            }
        }
    }

    async fn prepare_process_handles(
        &self,
        process_id: &str,
    ) -> Result<PreparedProcessHandles, UnifiedExecError> {
        let mut store = self.process_store.lock().await;
        let entry =
            store
                .processes
                .get_mut(process_id)
                .ok_or(UnifiedExecError::UnknownProcessId {
                    process_id: process_id.to_owned(),
                })?;
        entry.last_used = Instant::now();
        let OutputHandles {
            output_buffer,
            output_notify,
            cancellation_token,
            output_closed,
        } = entry.process.output_handles();

        Ok(PreparedProcessHandles {
            shutdown: entry.reservation.shutdown.clone(),
            writer_tx: entry.process.writer_sender(),
            output_buffer,
            output_notify,
            cancellation_token,
            output_closed,
            command: entry.command.clone(),
            process_id: entry.process_id.clone(),
            tty: entry.tty && !entry.process.has_exited(),
        })
    }

    async fn send_input(
        writer_tx: &mpsc::Sender<Vec<u8>>,
        data: &[u8],
        shutdown: &CancellationToken,
        exited: &CancellationToken,
    ) -> Result<(), UnifiedExecError> {
        let permit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Err(UnifiedExecError::StdinClosed),
            _ = exited.cancelled() => return Err(UnifiedExecError::StdinClosed),
            result = writer_tx.reserve() => result.map_err(|_| UnifiedExecError::WriteToStdin)?,
        };
        if shutdown.is_cancelled() || exited.is_cancelled() {
            return Err(UnifiedExecError::StdinClosed);
        }
        permit.send(data.to_vec());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn store_process(
        &self,
        process: Arc<UnifiedExecProcess>,
        context: &UnifiedExecContext,
        command: &[String],
        cwd: PathBuf,
        started_at: Instant,
        reservation: ProcessReservation,
        tty: bool,
        transcript: Arc<tokio::sync::Mutex<HeadTailBuffer>>,
    ) -> Result<(), UnifiedExecError> {
        let process_id = reservation.id.clone();
        let shutdown = reservation.shutdown.clone();
        let entry = ProcessEntry {
            reservation,
            process: Arc::clone(&process),
            call_id: context.call_id.clone(),
            process_id: process_id.clone(),
            command: command.to_vec(),
            tty,
            last_used: started_at,
        };
        let number_processes = {
            let mut store = self.process_store.lock().await;
            if shutdown.is_cancelled() {
                return Err(UnifiedExecError::create_process(
                    "turn ended before registration".to_owned(),
                ));
            }
            Self::prune_processes_if_needed(&mut store);
            store.processes.insert(process_id.clone(), entry);
            store.processes.len()
        };

        if number_processes >= WARNING_UNIFIED_EXEC_PROCESSES {
            context
                .session
                .record_model_warning(
                    format!("The maximum number of unified exec processes you can keep open is {WARNING_UNIFIED_EXEC_PROCESSES} and you currently have {number_processes} processes open. Reuse older processes or close them to prevent automatic pruning of old processes"),
                    &context.turn
                )
                .await;
        };

        spawn_exit_watcher(
            Arc::clone(&process),
            Arc::clone(&context.session),
            Arc::clone(&context.turn),
            context.call_id.clone(),
            command.to_vec(),
            cwd,
            process_id,
            transcript,
            started_at,
        );
        Ok(())
    }

    pub(crate) async fn open_session_with_exec_env(
        &self,
        env: &ExecEnv,
        tty: bool,
    ) -> Result<UnifiedExecProcess, UnifiedExecError> {
        let (program, args) = env
            .command
            .split_first()
            .ok_or(UnifiedExecError::MissingCommandLine)?;

        let spawn_result = if tty {
            savfox_utils::pty::pty::spawn_process(
                program,
                args,
                env.cwd.as_path(),
                &env.env,
                &env.arg0,
            )
            .await
        } else {
            savfox_utils::pty::pipe::spawn_process_no_stdin(
                program,
                args,
                env.cwd.as_path(),
                &env.env,
                &env.arg0,
            )
            .await
        };
        let spawned =
            spawn_result.map_err(|err| UnifiedExecError::create_process(err.to_string()))?;
        UnifiedExecProcess::from_spawned(spawned, env.sandbox).await
    }

    pub(super) async fn open_session_with_sandbox(
        &self,
        request: &ExecCommandRequest,
        cwd: PathBuf,
        context: &UnifiedExecContext,
    ) -> Result<UnifiedExecProcess, UnifiedExecError> {
        let env = apply_unified_exec_env(create_env(&context.turn.shell_environment_policy));
        let features = context.session.features();
        let mut orchestrator = ToolOrchestrator::new();
        let mut runtime = UnifiedExecRuntime::new(self);
        let exec_approval_requirement = context
            .session
            .services
            .exec_policy
            .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                features: &features,
                command: &request.command,
                approval_policy: context.turn.approval_policy,
                sandbox_policy: &context.turn.sandbox_policy,
                sandbox_permissions: request.sandbox_permissions,
                prefix_rule: request.prefix_rule.clone(),
            })
            .await;
        let req = UnifiedExecToolRequest::new(
            request.command.clone(),
            cwd,
            env,
            request.tty,
            request.sandbox_permissions,
            request.justification.clone(),
            exec_approval_requirement,
        );
        let tool_ctx = ToolCtx {
            session: context.session.as_ref(),
            turn: context.turn.as_ref(),
            call_id: context.call_id.clone(),
            tool_name: "exec_command".to_owned(),
        };
        orchestrator
            .run(
                &mut runtime,
                &req,
                &tool_ctx,
                context.turn.as_ref(),
                context.turn.approval_policy,
            )
            .await
            .map_err(|e| UnifiedExecError::create_process(format!("{e:?}")))
    }

    pub(super) async fn collect_output_until_deadline(
        output_buffer: &OutputBuffer,
        output_notify: &Arc<Notify>,
        cancellation_token: &CancellationToken,
        output_closed: &CancellationToken,
        deadline: Instant,
    ) -> (Vec<u8>, bool) {
        let mut collected = Vec::new();
        loop {
            let notified = output_notify.notified();
            // Sample EOF before draining: if it changes later, poll the buffer once more.
            let closed = output_closed.is_cancelled();
            for chunk in output_buffer.lock().await.drain_chunks() {
                collected.extend(chunk);
            }
            if closed && cancellation_token.is_cancelled() {
                return (collected, true);
            }
            if Instant::now() >= deadline {
                return (collected, closed);
            }
            tokio::select! {
                _ = notified, if !closed => {}
                _ = output_closed.cancelled(), if !closed => {}
                _ = cancellation_token.cancelled(), if closed => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    fn prune_processes_if_needed(store: &mut ProcessStore) -> bool {
        if store.processes.len() < MAX_UNIFIED_EXEC_PROCESSES {
            return false;
        }

        let meta: Vec<(String, Instant, bool)> = store
            .processes
            .iter()
            .map(|(id, entry)| (id.clone(), entry.last_used, entry.process.has_exited()))
            .collect();

        if let Some(process_id) = Self::process_id_to_prune_from_meta(&meta) {
            if let Some(entry) = store.remove(&process_id) {
                entry.process.terminate();
            }
            return true;
        }

        false
    }

    // Centralized pruning policy so we can easily swap strategies later.
    fn process_id_to_prune_from_meta(meta: &[(String, Instant, bool)]) -> Option<String> {
        if meta.is_empty() {
            return None;
        }

        let mut by_recency = meta.to_vec();
        by_recency.sort_by_key(|(_, last_used, _)| Reverse(*last_used));
        let protected: HashSet<String> = by_recency
            .iter()
            .take(8)
            .map(|(process_id, ..)| process_id.clone())
            .collect();

        let mut lru = meta.to_vec();
        lru.sort_by_key(|(_, last_used, _)| *last_used);

        if let Some((process_id, ..)) = lru
            .iter()
            .find(|(process_id, _, exited)| !protected.contains(process_id) && *exited)
        {
            return Some(process_id.clone());
        }

        lru.into_iter()
            .find(|(process_id, ..)| !protected.contains(process_id))
            .map(|(process_id, ..)| process_id)
    }

    pub(crate) async fn terminate_all_processes(&self) {
        let entries: Vec<ProcessEntry> = {
            let mut processes = self.process_store.lock().await;
            let entries: Vec<ProcessEntry> = processes
                .processes
                .drain()
                .map(|(_, entry)| entry)
                .collect();
            std::mem::take(&mut processes.shutdown).cancel();
            entries
        };

        for entry in entries {
            entry.process.terminate();
        }
    }
}

enum ProcessStatus {
    Alive {
        call_id: String,
        process_id: String,
    },
    Exited {
        exit_code: i32,
        entry: Box<ProcessEntry>,
    },
    Unknown,
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tokio::time::{Duration, Instant};

    use super::*;

    #[tokio::test]
    async fn cancelled_startup_releases_its_own_id() {
        let manager = UnifiedExecProcessManager::default();
        let pending = manager.reserve_process().await;
        manager.terminate_all_processes().await;
        assert!(pending.shutdown.is_cancelled());
        let next = manager.reserve_process().await;
        assert!(!next.shutdown.is_cancelled());
        assert_ne!(pending.id, next.id);
        drop(pending);
        drop(next);
        assert!(manager.reserved_ids.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelled_writer_drops_queued_input() {
        let (writer, mut reader) = mpsc::channel(1);
        writer.send(vec![1]).await.unwrap();
        let shutdown = CancellationToken::new();
        let exited = CancellationToken::new();
        let send = UnifiedExecProcessManager::send_input(&writer, &[2], &shutdown, &exited);
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending());
        shutdown.cancel();
        assert_eq!(reader.recv().await, Some(vec![1]));
        assert!(matches!(send.await, Err(UnifiedExecError::StdinClosed)));
        assert!(reader.try_recv().is_err());
    }

    #[tokio::test]
    async fn collector_keeps_tail_until_output_eof_and_exit() {
        let buffer = Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default()));
        let notified = Arc::new(Notify::new());
        let exited = CancellationToken::new();
        let closed = CancellationToken::new();
        exited.cancel();
        let (first, drained) = UnifiedExecProcessManager::collect_output_until_deadline(
            &buffer,
            &notified,
            &exited,
            &closed,
            Instant::now(),
        )
        .await;
        assert!(first.is_empty());
        assert!(!drained);
        buffer.lock().await.push_chunk(b"tail".to_vec());
        closed.cancel();
        let (last, drained) = UnifiedExecProcessManager::collect_output_until_deadline(
            &buffer,
            &notified,
            &exited,
            &closed,
            Instant::now(),
        )
        .await;
        assert_eq!(last, b"tail");
        assert!(drained);
    }

    struct CompletesOnSignal {
        finish: Arc<tokio::sync::Notify>,
        returning: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl crate::tasks::SessionTask for CompletesOnSignal {
        fn kind(&self) -> crate::state::TaskKind {
            crate::state::TaskKind::Regular
        }

        async fn run(
            self: Arc<Self>,
            _session: Arc<crate::tasks::SessionTaskContext>,
            _ctx: Arc<crate::savfox::TurnContext>,
            _input: Vec<savfox_protocol::user_input::UserInput>,
            _cancellation_token: tokio_util::sync::CancellationToken,
        ) -> Option<String> {
            self.finish.notified().await;
            self.returning.notify_one();
            Some("done".to_owned())
        }
    }

    // The current-thread scheduler resumes this test only after the finishing
    // task yields on the deliberately blocked process-store lock.
    #[tokio::test]
    async fn task_completion_retains_ownership_until_blocked_cleanup_finishes() {
        let (session, context, events) = crate::savfox::make_session_and_context_with_rx().await;
        let finish = Arc::new(tokio::sync::Notify::new());
        let returning = Arc::new(tokio::sync::Notify::new());
        session
            .spawn_task(
                context,
                Vec::new(),
                CompletesOnSignal {
                    finish: Arc::clone(&finish),
                    returning: Arc::clone(&returning),
                },
            )
            .await;
        let processes = session
            .services
            .unified_exec_manager
            .process_store
            .lock()
            .await;
        finish.notify_one();
        tokio::time::timeout(Duration::from_secs(2), returning.notified())
            .await
            .expect("task did not reach completion");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), session.active_turn.lock())
                .await
                .is_err(),
            "a new turn could acquire ownership before the old turn cleaned up its processes"
        );
        assert!(events.try_recv().is_err());
        drop(processes);
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("completing task aborted itself while cleanup was blocked")
            .expect("terminal event");
        assert!(matches!(
            event.msg,
            crate::protocol::EventMsg::TurnComplete(_)
        ));
        assert!(session.active_turn.lock().await.is_none());
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn unified_exec_env_injects_defaults() {
        let env = apply_unified_exec_env(HashMap::new());
        let expected = HashMap::from([
            ("NO_COLOR".to_owned(), "1".to_owned()),
            ("TERM".to_owned(), "dumb".to_owned()),
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
            ("LC_CTYPE".to_owned(), "C.UTF-8".to_owned()),
            ("LC_ALL".to_owned(), "C.UTF-8".to_owned()),
            ("COLORTERM".to_owned(), String::new()),
            ("PAGER".to_owned(), "cat".to_owned()),
            ("GIT_PAGER".to_owned(), "cat".to_owned()),
            ("GH_PAGER".to_owned(), "cat".to_owned()),
            ("SAVFOX_CI".to_owned(), "1".to_owned()),
        ]);

        assert_eq!(env, expected);
    }

    #[test]
    fn unified_exec_env_overrides_existing_values() {
        let mut base = HashMap::new();
        base.insert("NO_COLOR".to_owned(), "0".to_owned());
        base.insert("PATH".to_owned(), "/usr/bin".to_owned());

        let env = apply_unified_exec_env(base);

        assert_eq!(env.get("NO_COLOR"), Some(&"1".to_owned()));
        assert_eq!(env.get("PATH"), Some(&"/usr/bin".to_owned()));
    }

    #[test]
    fn pruning_prefers_exited_processes_outside_recently_used() {
        let now = Instant::now();
        let id = |n: i32| n.to_string();
        let meta = vec![
            (id(1), now - Duration::from_secs(40), false),
            (id(2), now - Duration::from_secs(30), true),
            (id(3), now - Duration::from_secs(20), false),
            (id(4), now - Duration::from_secs(19), false),
            (id(5), now - Duration::from_secs(18), false),
            (id(6), now - Duration::from_secs(17), false),
            (id(7), now - Duration::from_secs(16), false),
            (id(8), now - Duration::from_secs(15), false),
            (id(9), now - Duration::from_secs(14), false),
            (id(10), now - Duration::from_secs(13), false),
        ];

        let candidate = UnifiedExecProcessManager::process_id_to_prune_from_meta(&meta);

        assert_eq!(candidate, Some(id(2)));
    }

    #[test]
    fn pruning_falls_back_to_lru_when_no_exited() {
        let now = Instant::now();
        let id = |n: i32| n.to_string();
        let meta = vec![
            (id(1), now - Duration::from_secs(40), false),
            (id(2), now - Duration::from_secs(30), false),
            (id(3), now - Duration::from_secs(20), false),
            (id(4), now - Duration::from_secs(19), false),
            (id(5), now - Duration::from_secs(18), false),
            (id(6), now - Duration::from_secs(17), false),
            (id(7), now - Duration::from_secs(16), false),
            (id(8), now - Duration::from_secs(15), false),
            (id(9), now - Duration::from_secs(14), false),
            (id(10), now - Duration::from_secs(13), false),
        ];

        let candidate = UnifiedExecProcessManager::process_id_to_prune_from_meta(&meta);

        assert_eq!(candidate, Some(id(1)));
    }

    #[test]
    fn pruning_protects_recent_processes_even_if_exited() {
        let now = Instant::now();
        let id = |n: i32| n.to_string();
        let meta = vec![
            (id(1), now - Duration::from_secs(40), false),
            (id(2), now - Duration::from_secs(30), false),
            (id(3), now - Duration::from_secs(20), true),
            (id(4), now - Duration::from_secs(19), false),
            (id(5), now - Duration::from_secs(18), false),
            (id(6), now - Duration::from_secs(17), false),
            (id(7), now - Duration::from_secs(16), false),
            (id(8), now - Duration::from_secs(15), false),
            (id(9), now - Duration::from_secs(14), false),
            (id(10), now - Duration::from_secs(13), true),
        ];

        let candidate = UnifiedExecProcessManager::process_id_to_prune_from_meta(&meta);

        // (10) is exited but among the last 8; we should drop the LRU outside that set.
        assert_eq!(candidate, Some(id(1)));
    }
}
