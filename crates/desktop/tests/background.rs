//! Test the actual supervisor against a disposable gateway. No real user settings or SCM.
#![cfg(all(windows, debug_assertions, feature = "desktop"))]

use std::fs;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};

const FIXTURE: &str = r#"
use std::{env,fs,io::Read,path::PathBuf};
fn main() {
    let dir=PathBuf::from(env::var_os("SAVFOX_DESKTOP_TEST_DIR").unwrap());
    let port=env::var("SAVFOX_DESKTOP_PORT").unwrap();
    assert_eq!(env::args().nth(3).unwrap(),"127.0.0.1");
    let _listener=std::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    println!("savfox-ready {port}");
    if fs::File::create_new(dir.join("first")).is_ok(){
        std::thread::sleep(std::time::Duration::from_millis(800));
        std::process::exit(42);
    }
    fs::write(dir.join("recovered"),[]).unwrap();
    assert_eq!(std::io::stdin().read(&mut [0]).unwrap(),0);
    fs::write(dir.join("closed"),[]).unwrap();
}
"#;

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn background_lock_recovery_and_graceful_stop() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let app = dir.join("savfox-desktop.exe");
    fs::copy(env!("CARGO_BIN_EXE_savfox-desktop"), &app)?;
    fs::write(dir.join("gateway.rs"), FIXTURE)?;
    ensure!(
        Command::new("rustc")
            .current_dir(dir)
            .args(["gateway.rs", "-o", "savfox-gateway.exe"])
            .status()?
            .success()
    );
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    fs::write(dir.join("server.json"), format!(r#"{{"port":{port}}}"#))?;
    let mut cmd = Command::new(app);
    cmd.arg("--background").env("SAVFOX_DESKTOP_TEST_DIR", dir);
    let mut proc = Guard(cmd.spawn()?);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("recovered").exists() {
        ensure!(
            Instant::now() < deadline && proc.0.try_wait()?.is_none(),
            "Supervisor failed to recover"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let read_owner = || fs::read(dir.join("owner.json"));
    let owner = read_owner()?;
    let mut second = Guard(cmd.spawn()?);
    while second.0.try_wait()?.is_none() {
        ensure!(
            Instant::now() < deadline,
            "Duplicate supervisor did not exit"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(read_owner()?, owner);
    let value = serde_json::from_slice::<serde_json::Value>(&owner)?;
    let id = value["id"].as_str().expect("supervisor id");
    fs::write(dir.join(format!("stop-{id}")), [])?;
    while proc.0.try_wait()?.is_none() {
        ensure!(Instant::now() < deadline, "Graceful shutdown timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(dir.join("closed").exists());
    assert!(!dir.join("owner.json").exists());
    Ok(())
}
