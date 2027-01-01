// Adapted from Inkson under Apache-2.0.
// Copyright 2025-2026 The Arkret Project Authors
// This product includes software developed by the Arkret Project (https://arkret.dev).
mod download;
pub(crate) mod install;
use download as platform;
mod release;
use std::time::Duration;

pub(crate) use release::Package;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Deserialize, Serialize, Debug)]
#[serde(default)]
pub(crate) struct Preferences {
    pub hours: u16,
    pub automatic_download: bool,
    pub parallel: u8,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            hours: 24,
            automatic_download: false,
            parallel: 5,
        }
    }
}

impl Preferences {
    fn normalized(mut self) -> Self {
        if !matches!(self.hours, 0 | 6 | 24 | 168) {
            self.hours = 24;
        }
        self.parallel = self.parallel.clamp(1, 20);
        self
    }
}

#[derive(Clone, Default, Debug, Serialize)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Checking,
    Current,
    Unpublished,
    Available,
    Downloading,
    Ready,
    Installing,
    CheckFailed,
    DownloadFailed,
    InstallFailed,
}

#[derive(Clone, Default)]
pub(crate) struct Status {
    pub phase: Phase,
    pub checked: String,
    pub package: Option<Package>,
}

#[derive(Clone, Copy, Deserialize)]
pub(crate) enum Command {
    Check,
    Download,
    Cancel,
    Restart,
}

pub(crate) struct Updates {
    pub prefs: watch::Sender<Preferences>,
    pub status: watch::Receiver<Status>,
    pub bytes: watch::Receiver<u64>,
    pub restart: std::sync::mpsc::Receiver<install::Pending>,
    pub commands: mpsc::Sender<Command>,
}
impl Updates {
    pub(crate) fn start() -> Self {
        let saved = std::fs::read(crate::data_dir().join("updates.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Preferences>(&b).ok())
            .unwrap_or_default()
            .normalized();
        let (prefs, preferences) = watch::channel(saved);
        let (commands, rx) = mpsc::channel(4);
        let (tx, status) = watch::channel(Status::default());
        let (progress, bytes) = watch::channel(0);
        let (handoff, restart) = std::sync::mpsc::channel();
        tokio::spawn(worker(rx, preferences, tx, progress, handoff));
        Self {
            restart,
            prefs,
            status,
            bytes,
            commands,
        }
    }

    pub(crate) fn save(&self, next: Preferences) -> anyhow::Result<()> {
        let next = next.normalized();
        let dir = crate::data_dir();
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(&mut tmp, &next)?;
        tmp.persist(dir.join("updates.json"))?;
        self.prefs.send_replace(next);
        Ok(())
    }
}

async fn worker(
    mut rx: mpsc::Receiver<Command>,
    prefs: watch::Receiver<Preferences>,
    tx: watch::Sender<Status>,
    progress: watch::Sender<u64>,
    handoff: std::sync::mpsc::Sender<install::Pending>,
) {
    use Phase::{
        Available, CheckFailed, Checking, Current, DownloadFailed, Downloading, Installing, Ready,
        Unpublished,
    };
    let mut state = Status::default();
    let mut last = None;
    let mut delay = Duration::ZERO;
    loop {
        let command = tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(cmd) => cmd,
                None => return,
            },
            _ = tokio::time::sleep(delay) => {
                delay = Duration::from_secs(60);
                let hours = prefs.borrow().hours;
                let interval = Duration::from_secs(u64::from(hours) * 3600);
                if hours == 0 || last.is_some_and(|t: std::time::Instant| t.elapsed() < interval) {
                    continue;
                }
                Command::Check
            }
        };
        match command {
            Command::Check => {
                last = Some(std::time::Instant::now());
                state.phase = Checking;
                tx.send_replace(state.clone());
                let previous = state.package.take();
                let result = tokio::select! {
                    result = release::check() => result,
                    _ = tx.closed() => return,
                };
                state.checked = jiff::Timestamp::now()
                    .strftime("%Y-%m-%d %H:%M UTC")
                    .to_string();
                state.phase = match result {
                    Ok(release::Check::Available(package)) => {
                        let same = previous.as_ref().is_some_and(|old| old.tag == package.tag);
                        let cached = platform::cached(&package).await;
                        state.package = Some(package);
                        if cached {
                            Ready
                        } else if !same && prefs.borrow().automatic_download {
                            Downloading
                        } else {
                            Available
                        }
                    }
                    Ok(release::Check::Current) => Current,
                    Ok(release::Check::Unpublished) => Unpublished,
                    Err(_) => CheckFailed,
                };
            }
            Command::Download if matches!(state.phase, Available | DownloadFailed) => {
                state.phase = Downloading
            }
            Command::Restart if matches!(state.phase, Ready | Phase::InstallFailed) => {
                let Some(package) = state.package.as_ref() else {
                    continue;
                };
                state.phase = Installing;
                tx.send_replace(state.clone());
                if !platform::cached(package).await {
                    state.phase = DownloadFailed;
                } else {
                    let package = package.clone();
                    match tokio::task::spawn_blocking(move || install::prepare(&package)).await {
                        Ok(Ok(pending)) => {
                            let _ = handoff.send(pending);
                            return;
                        }
                        _ => state.phase = Phase::InstallFailed,
                    }
                }
            }
            _ => continue,
        }
        if matches!(state.phase, Downloading) {
            let Some(package) = state.package.as_ref() else {
                continue;
            };
            progress.send_replace(0);
            tx.send_replace(state.clone());
            let parallel = prefs.borrow().parallel;
            let count = std::sync::atomic::AtomicU64::new(0);
            let fetch = platform::fetch(package, parallel, |n| {
                let total = count.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
                if total == package.size || total - *progress.borrow() >= 256 * 1024 {
                    progress.send_replace(total);
                }
            });
            tokio::pin!(fetch);
            state.phase = loop {
                tokio::select! {
                    result = &mut fetch => break if result.is_ok() { Ready } else { DownloadFailed },
                    cmd = rx.recv() => match cmd {
                        Some(Command::Cancel) => break Available,
                        None => return,
                        _ => {}
                    },
                    _ = tx.closed() => return,
                }
            };
        }
        tx.send_replace(state.clone());
    }
}

#[test]
fn normalizes_stored_settings() {
    let defaults: Preferences = serde_json::from_str("{}").expect("valid test data");
    assert_eq!(defaults.parallel, 5);
    assert!(!defaults.automatic_download);
    for (input, output) in [(0, 1), (1, 1), (12, 12), (21, 20)] {
        let saved = Preferences {
            parallel: input,
            hours: 7,
            ..defaults
        }
        .normalized();
        assert_eq!(saved.parallel, output);
        assert_eq!(saved.hours, 24);
    }
}
