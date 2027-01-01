//! The background process owns the Gateway pipe. Desktop only owns a controller.
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
pub(crate) use manager::spawn_user;
#[cfg(windows)]
use manager::windows;
use savfox_server_manager::{
    self as manager, Machine, Settings, machine, machine_dir, occupied, write_json,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::data_dir;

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
            port: manager::DEFAULT_PORT,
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

pub(super) fn background() -> Result<()> {
    manager::background(&data_dir())
}
pub(crate) fn stop_user(exe: &Path) -> Result<bool> {
    manager::stop_user(&data_dir(), exe)
}
fn owned() -> Result<bool> {
    manager::owned(&data_dir())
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
        std::env::var("SAVFOX_SERVER_TOKEN").ok(),
    ]
    .into_iter()
    .flatten()
    .map(|s| s.trim().to_owned())
    .find(|s| matches_proof(s, &nonce, &proof)))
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

fn manage(action: &str, p: &Preferences) -> Result<()> {
    #[cfg(windows)]
    return windows::manage(
        action,
        &Settings {
            port: p.port,
            lan: p.lan,
            recover: p.recover,
        },
    );
    #[cfg(not(windows))]
    bail!("Windows only: {action} on {}", p.port)
}

fn prefs(m: &Machine) -> Result<Preferences> {
    let mut p = Preferences::load(&data_dir())?;
    if m.installed {
        let system = Settings::load(&machine_dir())?;
        p.port = system.port;
        p.lan = system.lan;
        p.recover = system.recover;
    }
    Ok(p)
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
