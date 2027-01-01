#![allow(clippy::print_stderr)]

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use savfox_utils::home_dir::GATEWAY_LOG_FILE;
use serde_json::Value;
use tracing::info;

use crate::daemon;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolve the PID file path, falling back to `{savfox_home}/gateway.pid`.
fn resolve_pid_file(explicit: Option<PathBuf>) -> std::io::Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    let savfox_home = savfox_utils::home_dir::find_savfox_home()?;
    Ok(daemon::default_pid_file(&savfox_home))
}

#[must_use]
pub fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_default()
}

pub async fn get_json(url: &str) -> Result<Value, String> {
    let client = build_client();
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }

    response
        .json::<Value>()
        .await
        .map_err(|e| format!("invalid JSON: {e}"))
}

pub fn print_json(value: &Value) {
    if let Ok(pretty) = serde_json::to_string_pretty(value) {
        eprintln!("{pretty}");
    }
}

pub async fn run_status(url: &str) -> std::io::Result<()> {
    let status_url = format!("{url}/api/status");
    let health_url = format!("{url}/health");

    eprintln!("Querying gateway at {url}...\n");

    match get_json(&health_url).await {
        Ok(health) => {
            eprintln!("Health:");
            print_json(&health);
        }
        Err(err) => {
            eprintln!("Gateway not reachable: {err}");
            return Ok(());
        }
    }

    eprintln!();

    match get_json(&status_url).await {
        Ok(status) => {
            eprintln!("Status:");
            print_json(&status);
        }
        Err(err) => {
            eprintln!("Failed to get status: {err}");
        }
    }

    Ok(())
}

fn log_entry_key(entry: &Value) -> String {
    let ts = entry_timestamp_str(entry);
    let level = entry
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source = entry
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = entry
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("{ts}|{level}|{source}|{message}")
}

fn entry_timestamp_str(entry: &Value) -> String {
    // New format: "timestamp" as ISO-8601 string
    if let Some(ts) = entry.get("timestamp").and_then(Value::as_str) {
        return ts.to_owned();
    }
    // Legacy format: "tsMs" or "ts_ms" as u64 milliseconds
    let ts_ms = entry
        .get("tsMs")
        .or_else(|| entry.get("ts_ms"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let secs = ts_ms / 1_000;
    let millis = ts_ms % 1_000;
    if let Some(dt) =
        arkret_canonical::Timestamp::from_parts(secs as i64, (millis as u32) * 1_000_000)
    {
        dt.format_rfc3339(false)
    } else {
        format!("{ts_ms}")
    }
}

fn print_log_entry(entry: &Value) {
    let ts = entry_timestamp_str(entry);
    let level = entry.get("level").and_then(Value::as_str).unwrap_or("info");
    let source = entry
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("gateway");
    let message = entry
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    eprintln!("[{ts}] {level} {source}: {message}");
}

pub async fn run_logs(url: &str, lines: usize, follow: bool) -> std::io::Result<()> {
    let logs_url = format!("{url}/api/logs?lines={lines}");

    eprintln!("Fetching gateway logs from {url} (last {lines} entries)...\n");

    if !follow {
        match get_json(&logs_url).await {
            Ok(data) => {
                print_json(&data);
            }
            Err(err) => {
                eprintln!("Failed to fetch logs: {err}");
            }
        }
        return Ok(());
    }

    eprintln!("Follow mode enabled. Press Ctrl+C to stop.\n");

    let mut seen: HashSet<String> = HashSet::new();
    loop {
        match get_json(&logs_url).await {
            Ok(data) => {
                if let Some(entries) = data.get("logs").and_then(Value::as_array) {
                    for entry in entries {
                        let key = log_entry_key(entry);
                        if seen.insert(key) {
                            print_log_entry(entry);
                        }
                    }
                    if seen.len() > 10_000 {
                        seen.clear();
                    }
                } else {
                    eprintln!("warning: unexpected log payload shape");
                }
            }
            Err(err) => {
                eprintln!("Failed to fetch logs: {err}");
            }
        }
        tokio::time::sleep(Duration::from_millis(900)).await;
    }
}

// ---------------------------------------------------------------------------
// Daemon management subcommands
// ---------------------------------------------------------------------------

pub async fn run_start(host: IpAddr, port: u16, pid_file: Option<PathBuf>) -> std::io::Result<()> {
    let pid_path = resolve_pid_file(pid_file)?;

    // Check if a daemon is already running.
    if let Some(existing_pid) = daemon::read_pid_file(&pid_path) {
        if daemon::is_process_running(existing_pid) {
            eprintln!("Gateway daemon is already running (PID {existing_pid}).");
            return Ok(());
        }
        // Stale PID file -- clean it up.
        info!(existing_pid, "stale PID file found, removing");
        daemon::remove_pid_file(&pid_path);
    }

    let savfox_home = savfox_utils::home_dir::find_savfox_home()?;

    match daemon::spawn_daemon(&host, port, &savfox_home) {
        Ok(child_pid) => {
            // Write the child PID (not our own) so that `stop` can find it.
            if let Some(parent) = pid_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&pid_path, child_pid.to_string())?;
            info!(pid = child_pid, "wrote daemon PID file");

            eprintln!("Gateway daemon started (PID {child_pid}).");
            eprintln!("  Listening on {host}:{port}");
            eprintln!("  PID file: {}", pid_path.display());
            eprintln!(
                "  Log file: {}",
                savfox_home.join(GATEWAY_LOG_FILE).display()
            );
        }
        Err(err) => {
            eprintln!("Failed to start gateway daemon: {err}");
            return Err(std::io::Error::other(err.to_string()));
        }
    }

    Ok(())
}

pub async fn run_stop(pid_file: Option<PathBuf>) -> std::io::Result<()> {
    let pid_path = resolve_pid_file(pid_file)?;

    let Some(pid) = daemon::read_pid_file(&pid_path) else {
        eprintln!(
            "No PID file found at {}. Is the gateway running?",
            pid_path.display()
        );
        return Ok(());
    };

    if !daemon::is_process_running(pid) {
        eprintln!("Process {pid} is not running (stale PID file). Cleaning up.");
        daemon::remove_pid_file(&pid_path);
        return Ok(());
    }

    eprintln!("Stopping gateway daemon (PID {pid})...");

    // `stop_process` sends a graceful signal, waits up to 10 seconds, then
    // escalates to a forceful kill if necessary. Run it on a blocking thread
    // to avoid tying up the tokio runtime during the polling loop.
    let stop_result = tokio::task::spawn_blocking(move || daemon::stop_process(pid))
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    match stop_result {
        Ok(()) => {
            daemon::remove_pid_file(&pid_path);
            eprintln!("Gateway daemon stopped.");
        }
        Err(err) => {
            eprintln!("Failed to stop gateway daemon: {err}");
            return Err(std::io::Error::other(err.to_string()));
        }
    }

    Ok(())
}

pub async fn run_restart(
    host: IpAddr,
    port: u16,
    pid_file: Option<PathBuf>,
) -> std::io::Result<()> {
    let pid_path = resolve_pid_file(pid_file)?;

    // Stop if running.
    if let Some(pid) = daemon::read_pid_file(&pid_path) {
        if daemon::is_process_running(pid) {
            eprintln!("Stopping existing gateway daemon (PID {pid})...");
            let stop_result = tokio::task::spawn_blocking(move || daemon::stop_process(pid))
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            if let Err(err) = stop_result {
                eprintln!("Warning: failed to stop PID {pid}: {err}");
            }
        }
        daemon::remove_pid_file(&pid_path);
    }

    // Start fresh.
    run_start(host, port, Some(pid_path)).await
}

pub fn run_install(name: &str, runtime: Option<&str>) -> std::io::Result<()> {
    let mgr = daemon::detect_service_manager_with_override(runtime);
    let result = match mgr {
        daemon::ServiceManager::Systemd => daemon::install_systemd_service(name),
        daemon::ServiceManager::Launchd => daemon::install_launchd_service(name),
        daemon::ServiceManager::WindowsTask => daemon::install_windows_scheduled_task(name),
        daemon::ServiceManager::None => {
            eprintln!("No supported service manager detected on this platform.");
            return Ok(());
        }
    };

    result.map_err(|e| std::io::Error::other(e.to_string()))
}

pub fn run_uninstall(name: &str, runtime: Option<&str>) -> std::io::Result<()> {
    let mgr = daemon::detect_service_manager_with_override(runtime);
    let result = match mgr {
        daemon::ServiceManager::Systemd
        | daemon::ServiceManager::Launchd
        | daemon::ServiceManager::WindowsTask => daemon::uninstall_service_with_manager(name, mgr),
        daemon::ServiceManager::None => {
            eprintln!("No supported service manager detected on this platform.");
            return Ok(());
        }
    };
    result.map_err(|e| std::io::Error::other(e.to_string()))
}
