//! Runtime-independent user supervisor and native service controls.
//! Async CLI commands are optional. Update transactions belong to Desktop.
#[cfg(feature = "commands")]
pub mod commands;
#[cfg(feature = "commands")]
mod daemon;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(windows)]
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
#[cfg(windows)]
pub mod windows;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub lan: bool,
    pub recover: bool,
}

pub const DEFAULT_PORT: u16 = 18881;

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            lan: false,
            recover: true,
        }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Result<Self> {
        let p: Self = match fs::read(dir.join("server.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        ensure!(p.port >= 1024, "Invalid server port");
        Ok(p)
    }
}

pub fn write_json(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.persist(dir.join(name))?;
    Ok(())
}

struct Gateway(Child, std::sync::mpsc::Receiver<()>);

impl Drop for Gateway {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        for _ in 0..40 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch(p: Settings, dir: &Path, system: bool) -> Result<Gateway> {
    let port = p.port;
    let binary = std::env::current_exe()?
        .with_file_name(format!("savfox-server{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    if system {
        cmd.current_dir(dir.join("home"))
            .env("SAVFOX_HOME", dir.join("home"))
            .env(
                "SAVFOX_SERVER_TOKEN",
                fs::read_to_string(dir.join("token"))?.trim(),
            );
    }
    let log = dir.join("server.log");
    if log.metadata().is_ok_and(|m| m.len() > 4_000_000) {
        if system {
            File::create(&log)?;
        } else {
            let _ = fs::rename(&log, dir.join("previous.log"));
        }
    }
    let mut child = cmd
        .args([
            "--host",
            if p.lan { "0.0.0.0" } else { "127.0.0.1" },
            "--port",
            &port.to_string(),
        ])
        .stderr(File::options().append(true).create(true).open(log)?)
        .env("SAVFOX_DESKTOP_PORT", port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("Cannot start the bundled Savfox Server")?;
    let stdout = child.stdout.take().context("Gateway readiness pipe")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let ready = format!("savfox-ready {port}");
        for line in BufReader::new(stdout)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if line == ready {
                let _ = tx.send(());
            }
        }
    });
    Ok(Gateway(child, rx))
}

fn lock(dir: &Path) -> Result<Option<File>> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("server.lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[derive(Serialize, Deserialize)]
struct Owner {
    exe: PathBuf,
    id: Uuid,
}

fn owner(dir: &Path) -> Result<Option<Owner>> {
    if lock(dir)?.is_some() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&fs::read(
        dir.join("owner.json"),
    )?)?))
}

#[must_use]
pub fn occupied(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200))
        .is_ok()
}

pub fn background(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let Some(_lock) = lock(dir)? else {
        return Ok(());
    };
    let id = Uuid::new_v4();
    write_json(
        dir,
        "owner.json",
        &Owner {
            exe: std::env::current_exe()?,
            id,
        },
    )?;
    let stop = dir.join(format!("stop-{id}"));
    let result = supervise(dir, false, || stop.exists(), || Ok(()));
    let _ = fs::remove_file(stop);
    let _ = fs::remove_file(dir.join("owner.json"));
    result
}

fn supervise(
    dir: &Path,
    system: bool,
    stop: impl Fn() -> bool,
    ready: impl Fn() -> Result<()>,
) -> Result<()> {
    let p = Settings::load(dir)?;
    let mut failures = 0;
    let mut announced = false;
    loop {
        if stop() {
            return Ok(());
        }
        ensure!(!occupied(p.port), "Gateway port already in use");
        let mut gateway = launch(p, dir, system)?;
        let started = Instant::now();
        let mut running = false;
        loop {
            if stop() {
                return Ok(());
            }
            if gateway.0.try_wait()?.is_some() {
                break;
            }
            if !running && gateway.1.try_recv().is_ok() {
                running = true;
                if !announced {
                    ready()?;
                    announced = true;
                }
            }
            if !running && started.elapsed() > Duration::from_secs(60) {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        drop(gateway);
        if started.elapsed() > Duration::from_secs(120) {
            failures = 0;
        }
        ensure!(announced && p.recover && failures < 4, "Gateway exited");
        for _ in 0..(10 << failures) {
            if stop() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        failures += 1;
    }
}

/// Only the supervisor for this executable may be stopped. No PID-based kill.
pub fn stop_user(dir: &Path, exe: &Path) -> Result<bool> {
    let Some(o) = owner(dir)? else {
        return Ok(false);
    };
    if dunce::simplified(&o.exe) != dunce::simplified(exe) {
        return Ok(false);
    }
    fs::write(dir.join(format!("stop-{}", o.id)), [])?;
    for _ in 0..100 {
        if lock(dir)?.is_some() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("Timed out stopping background server")
}

pub fn spawn_user() -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[must_use]
pub fn machine_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").unwrap_or_default()).join("SavfoxServer")
}

#[derive(Debug, Default)]
pub struct Machine {
    pub installed: bool,
    pub running: bool,
    pub eligible: bool,
}

pub fn machine() -> Result<Machine> {
    #[cfg(windows)]
    return windows::status();
    #[cfg(not(windows))]
    Ok(Machine::default())
}

pub fn owned(dir: &Path) -> Result<bool> {
    let exe = std::env::current_exe()?;
    Ok(owner(dir)?.is_some_and(|o| dunce::simplified(&o.exe) == dunce::simplified(&exe)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_desktop_and_service_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let defaults = Settings::load(dir.path())?;
        assert_eq!(defaults.port, DEFAULT_PORT);
        assert!(!defaults.lan && defaults.recover);
        let config = dir.path().join("server.json");
        fs::write(
            &config,
            r#"{"port":19001,"auto":false,"keep":true,"remote":"","login":true}"#,
        )?;
        assert_eq!(Settings::load(dir.path())?.port, 19001);
        fs::write(&config, r#"{"port":19002,"lan":true,"recover":false}"#)?;
        let settings = Settings::load(dir.path())?;
        assert!(settings.lan && !settings.recover);
        fs::write(&config, r#"{"port":0}"#)?;
        assert!(Settings::load(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn stale_metadata_and_other_installations_cannot_be_stopped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = std::env::current_exe()?;
        let id = Uuid::new_v4();
        write_json(
            dir.path(),
            "owner.json",
            &Owner {
                exe: exe.clone(),
                id,
            },
        )?;
        assert!(!stop_user(dir.path(), &exe)?);
        let _guard = lock(dir.path())?.context("supervisor lock")?;
        assert!(owned(dir.path())?);
        assert!(!stop_user(dir.path(), &dir.path().join("other"))?);
        assert!(!dir.path().join(format!("stop-{id}")).exists());
        Ok(())
    }
}
