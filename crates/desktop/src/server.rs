//! The background process owns the Gateway pipe. Desktop only owns a controller.
use crate::data_dir;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use uuid::Uuid;
#[cfg(windows)]
mod windows;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Preferences {
    port: u16,
    auto: bool,
    keep: bool,
    recover: bool,
    lan: bool,
    login: bool,
    remote: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            port: 18881,
            auto: true,
            keep: true,
            recover: true,
            lan: false,
            login: false,
            remote: String::new(),
        }
    }
}

impl Preferences {
    fn validate(&self) -> Result<()> {
        ensure!(self.port >= 1024, "Port must be 1024–65535");
        if !self.remote.is_empty() {
            let url = reqwest::Url::parse(&self.remote)?;
            ensure!(
                url.scheme() == "https"
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "Use an HTTPS origin without credentials or a path"
            );
        }
        Ok(())
    }
    fn load(dir: &Path) -> Result<Self> {
        let p: Self = match fs::read(dir.join("server.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        p.validate()?;
        Ok(p)
    }
}

fn write_json(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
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

fn launch(p: &Preferences, dir: &Path, system: bool) -> Result<Gateway> {
    let port = p.port;
    let binary = std::env::current_exe()?
        .with_file_name(format!("savfox-gateway{}", std::env::consts::EXE_SUFFIX));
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
                "SAVFOX_GATEWAY_TOKEN",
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
            "gateway",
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
        .context("Cannot start the bundled savfox-gateway")?;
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

fn occupied(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200))
        .is_ok()
}

pub(super) fn background() -> Result<()> {
    let dir = data_dir();
    fs::create_dir_all(&dir)?;
    let Some(_lock) = lock(&dir)? else {
        return Ok(());
    };
    let id = Uuid::new_v4();
    write_json(
        &dir,
        "owner.json",
        &Owner {
            exe: std::env::current_exe()?,
            id,
        },
    )?;
    let stop = dir.join(format!("stop-{id}"));
    let result = supervise(&dir, false, || stop.exists(), || Ok(()));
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
    let p = Preferences::load(dir)?;
    let mut failures = 0;
    let mut announced = false;
    loop {
        if stop() {
            return Ok(());
        }
        ensure!(!occupied(p.port), "Gateway port already in use");
        let mut gateway = launch(&p, dir, system)?;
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
pub(crate) fn stop_user(exe: &Path) -> Result<bool> {
    let dir = data_dir();
    let Some(o) = owner(&dir)? else {
        return Ok(false);
    };
    if dunce::simplified(&o.exe) != dunce::simplified(exe) {
        return Ok(false);
    }
    fs::write(dir.join(format!("stop-{}", o.id)), [])?;
    for _ in 0..100 {
        if lock(&dir)?.is_some() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("Timed out stopping background server")
}

pub(crate) fn spawn_user() -> Result<()> {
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

fn matches_proof(token: &str, nonce: &str, proof: &[u8]) -> bool {
    use hmac::{Hmac, KeyInit, Mac};
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(mut mac) = Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()) else {
        return false;
    };
    mac.update(b"savfox-desktop-v1:");
    mac.update(nonce.as_bytes());
    mac.verify_slice(proof).is_ok()
}

fn probe(origin: &str, system: bool) -> Result<Option<String>> {
    use std::io::Read;
    let nonce = Uuid::new_v4().simple().to_string();
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?
        .get(format!("{origin}/health"))
        .header("x-savfox-desktop", &nonce)
        .send()?
        .error_for_status()?;
    let proof = response
        .headers()
        .get("x-savfox-proof")
        .and_then(|h| hex::decode(h.as_bytes()).ok());
    let body: serde_json::Value = serde_json::from_reader(response.take(4096))?;
    ensure!(
        body["status"] == "ok" && body["version"].is_string(),
        "Port occupied by another application"
    );
    let Some(proof) = proof else { return Ok(None) };
    let token_file = if system {
        machine_dir().join("token")
    } else {
        savfox_utils::home_dir::find_savfox_home()?.join("gateway/token")
    };
    Ok([
        fs::read_to_string(token_file).ok(),
        std::env::var("SAVFOX_GATEWAY_TOKEN").ok(),
    ]
    .into_iter()
    .flatten()
    .map(|s| s.trim().to_owned())
    .find(|s| matches_proof(s, &nonce, &proof)))
}

fn machine_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").unwrap_or_default()).join("SavfoxGateway")
}

#[cfg(windows)]
pub(super) use windows::dispatch;

#[derive(Deserialize)]
pub(super) enum Action {
    Connect,
    Refresh,
    Start,
    Stop,
    Restart,
    Logs,
    Save(Preferences),
    Language(bool),
    Install,
    Remove,
    #[serde(skip)]
    Close,
    #[serde(skip)]
    Launch {
        update: bool,
        resume: bool,
    },
}

pub(super) enum Screen {
    Panel(String),
    Workspace(String, Option<String>),
}

#[derive(Default)]
struct Machine {
    installed: bool,
    running: bool,
    eligible: bool,
}

fn machine() -> Result<Machine> {
    #[cfg(windows)]
    return windows::status();
    #[cfg(not(windows))]
    Ok(Machine::default())
}

fn manage(action: &str, p: &Preferences) -> Result<()> {
    #[cfg(windows)]
    return windows::manage(action, p);
    #[cfg(not(windows))]
    bail!("Windows only: {action} on {}", p.port)
}

fn prefs(m: &Machine) -> Result<Preferences> {
    let mut p = Preferences::load(&data_dir())?;
    if m.installed {
        let system = Preferences::load(&machine_dir())?;
        p.port = system.port;
        p.lan = system.lan;
        p.recover = system.recover;
    }
    Ok(p)
}

fn owned() -> Result<bool> {
    let exe = std::env::current_exe()?;
    Ok(owner(&data_dir())?.is_some_and(|o| dunce::simplified(&o.exe) == dunce::simplified(&exe)))
}

fn panel(error: String) -> Result<Screen> {
    let m = machine()?;
    let p = prefs(&m)?;
    Ok(Screen::Panel(serde_json::json!({
        "p":p,"windows":cfg!(windows),"eligible":m.eligible,"system":m.installed,
        "managed":if m.installed {m.running} else {owned()?},
        "online":occupied(p.port) && probe(&format!("http://127.0.0.1:{}",p.port),m.installed).is_ok(),
        "zh":fs::read_to_string(data_dir().join("server-language")).ok().map(|lang|lang=="zh"),
        "error":error
    }).to_string()))
}

fn stop(m: &Machine, p: &Preferences) -> Result<()> {
    if m.installed {
        if m.running {
            manage("Stop", p)?
        }
    } else {
        stop_user(&std::env::current_exe()?)?;
    }
    Ok(())
}

fn handle(action: Action) -> Result<Screen> {
    let m = machine()?;
    let p = prefs(&m)?;
    let origin = format!("http://127.0.0.1:{}", p.port);
    match action {
        Action::Launch { .. } | Action::Connect if !p.remote.is_empty() => {
            if matches!(action, Action::Launch { resume: true, .. })
                && !occupied(p.port)
                && !owned()?
            {
                spawn_user()?;
            }
            let url = reqwest::Url::parse(&p.remote)?;
            let response = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(6))
                .redirect(reqwest::redirect::Policy::none())
                .build()?
                .get(url.join("/health")?)
                .send()?;
            ensure!(response.status().is_success(), "Remote server unavailable");
            return Ok(Screen::Workspace(url.origin().ascii_serialization(), None));
        }
        Action::Launch { .. } | Action::Connect if occupied(p.port) => {
            return Ok(Screen::Workspace(
                origin.clone(),
                probe(&origin, m.installed)?,
            ));
        }
        Action::Connect => bail!("Start the local server before opening the workspace"),
        Action::Launch { update, resume } if (!update && p.auto) || resume => {}
        Action::Restart => {
            ensure!(
                if m.installed { m.running } else { owned()? },
                "Server is not managed by this installation"
            );
            stop(&m, &p)?;
        }
        Action::Start => {}
        Action::Stop => {
            stop(&m, &p)?;
            return panel(String::new());
        }
        Action::Language(zh) => {
            fs::write(
                data_dir().join("server-language"),
                if zh { "zh" } else { "en" },
            )?;
            return panel(String::new());
        }
        Action::Save(next) => {
            next.validate()?;
            if p.port != next.port || p.lan != next.lan || p.recover != next.recover {
                ensure!(
                    !m.installed && !owned()?,
                    "Stop the background server before changing listener settings"
                );
            }
            #[cfg(windows)]
            if p.login != next.login {
                ensure!(!m.installed || !next.login);
                windows::login(next.login)?;
            }
            write_json(&data_dir(), "server.json", &next)?;
            return panel(String::new());
        }
        Action::Install => {
            ensure!(
                m.eligible && !m.installed && !p.login && !occupied(p.port) && !owned()?,
                "Stop the local server and disable login startup first"
            );
            manage("Install", &p)?;
            return panel(String::new());
        }
        Action::Remove => {
            ensure!(m.installed);
            manage("Remove", &p)?;
            return panel(String::new());
        }
        Action::Logs => {
            let dir = if m.installed {
                machine_dir()
            } else {
                data_dir()
            };
            opener::open(dir.join("server.log"))?;
            return panel(String::new());
        }
        _ => return panel(String::new()),
    }
    ensure!(!occupied(p.port), "Port is in use");
    if m.installed {
        if !m.running || matches!(action, Action::Restart) {
            manage("Start", &p)?
        }
    } else if !owned()? {
        spawn_user()?;
    }
    let deadline = Instant::now() + Duration::from_secs(65);
    for i in 0..300 {
        if Instant::now() >= deadline {
            break;
        }
        if occupied(p.port)
            && let Ok(token) = probe(&origin, m.installed)
        {
            if matches!(action, Action::Launch { .. }) {
                return Ok(Screen::Workspace(origin, token));
            }
            return panel(String::new());
        }
        if i > 10 && !m.installed && !owned()? {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("Gateway failed to start. Check server.log")
}

pub(super) fn controller() -> (mpsc::Sender<Action>, mpsc::Receiver<Screen>) {
    let (send, receive) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(action) = receive.recv() {
            if matches!(action, Action::Close) {
                if Preferences::load(&data_dir()).is_ok_and(|p| !p.keep)
                    && let Ok(exe) = std::env::current_exe()
                {
                    let _ = stop_user(&exe);
                }
                break;
            }
            let screen = handle(action).unwrap_or_else(|e| {
                panel(e.to_string()).unwrap_or_else(|e| {
                    Screen::Panel(serde_json::json!({"error":e.to_string()}).to_string())
                })
            });
            if tx.send(screen).is_err() {
                break;
            }
        }
    });
    (send, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_accepts_only_https_origins_without_credentials() {
        for remote in [
            "http://example.com",
            "https://user:pass@example.com",
            "https://example.com/path",
            "https://example.com?token=secret",
            "file:///etc",
        ] {
            assert!(
                Preferences {
                    remote: remote.into(),
                    ..Preferences::default()
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            Preferences {
                remote: "https://example.org:8080/".into(),
                ..Preferences::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn proof_is_bound_to_the_current_challenge_and_token() {
        use hmac::{Hmac, KeyInit, Mac};
        let token = "a".repeat(64);
        let nonce = "b".repeat(32);
        let mut mac =
            Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).expect("valid test key");
        mac.update(format!("savfox-desktop-v1:{nonce}").as_bytes());
        let proof = mac.finalize().into_bytes();
        assert!(matches_proof(&token, &nonce, &proof));
        assert!(!matches_proof(&token, &"c".repeat(32), &proof));
        assert!(!matches_proof(&"f".repeat(64), &nonce, &proof));
    }
}
