//! Exercise the real helper against disposable binaries. No registry changes or UAC.
#![cfg(all(windows, feature = "desktop"))]

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

const FIXTURE: &str = r#"
use std::{env,fs,path::PathBuf};
fn main(){
    let args:Vec<_>=env::args().skip(1).collect();
    let root=PathBuf::from(env::var_os("FIXTURE_ROOT").unwrap());
    match args[0].as_str(){
        "--check-version"=>assert_eq!(args[1],"v9000.0.0"),
        "--updated"=>{
            assert_eq!(env::var_os("SAVFOX_RESUME_BACKGROUND").is_some(),env::var("FIXTURE_SCOPE").unwrap()!="/CURRENTUSER");
            assert_eq!(fs::read(root.join("savfox-gateway.exe")).unwrap(),b"new gateway");
            if root.join(&args[1]).is_dir(){
                fs::write(root.join(&args[1]).join("healthy"),"v9000.0.0").unwrap();
            }
            fs::write(root.join("restarted"),"ok").unwrap();
            for _ in 0..100 {
                let stage=root.join(&args[1]);
                if !stage.is_dir() || stage.join("finished").exists(){break;}
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        "/ALLUSERS"|"/CURRENTUSER"=>{
            assert_eq!(args[0],env::var("FIXTURE_SCOPE").unwrap());
            assert!(args.contains(&"/NORESTARTAPPLICATIONS".to_string()));
            let dir=args.iter().find_map(|a| a.strip_prefix("/DIR=")).unwrap();
            assert!(!dir.starts_with(r"\\?\"));
            assert_eq!(fs::canonicalize(dir).unwrap(),fs::canonicalize(&root).unwrap());
            fs::copy(env::current_exe().unwrap(),root.join("savfox-desktop.exe")).unwrap();
            fs::write(root.join("savfox-gateway.exe"),b"new gateway").unwrap();
        }
        _=>panic!("Unexpected argument")
    }
}
"#;

#[test]
fn helper_waits_then_restarts_portable_and_installed_desktops() -> Result<()> {
    let app = env!("CARGO_BIN_EXE_savfox-desktop");
    let tmp = tempfile::tempdir()?;
    let fixture = tmp.path().join("fixture.exe");
    let source = tmp.path().join("fixture.rs");
    fs::write(&source, FIXTURE)?;
    ensure!(
        Command::new("rustc")
            .arg(source)
            .arg("-o")
            .arg(&fixture)
            .args([
                "--edition=2024",
                "-C",
                "link-arg=/MANIFEST:EMBED",
                "-C",
                "link-arg=/MANIFESTUAC:level='asInvoker' uiAccess='false'"
            ])
            .status()?
            .success()
    );
    let cache = dirs::data_local_dir()
        .context("missing application data")?
        .join("Savfox Desktop/updates");
    fs::create_dir_all(&cache)?;
    for scope in ["portable", "/ALLUSERS", "/CURRENTUSER"] {
        let dir = tempfile::Builder::new()
            .prefix("Savfox Test ")
            .tempdir_in(tmp.path())?;
        let root = dir.path();
        let portable = scope == "portable";
        let stage = tempfile::Builder::new()
            .prefix(".savfox-update-")
            .rand_bytes(16)
            .tempdir_in(if portable { root } else { cache.as_path() })?;
        if scope != "/CURRENTUSER" {
            fs::write(stage.path().join("resume-background"), [])?;
        }
        let helper = stage.path().join("updater.exe");
        let target = root.join("savfox-desktop.exe");
        fs::copy(app, &helper)?;
        fs::copy(app, &target)?;
        fs::write(root.join("savfox-gateway.exe"), b"old gateway")?;
        let mut cmd = Command::new(helper);
        cmd.env("FIXTURE_ROOT", root)
            .env("FIXTURE_SCOPE", scope)
            .args(["--apply-update", "v9000.0.0"])
            .stdin(Stdio::piped());
        if portable {
            fs::copy(&fixture, stage.path().join("savfox-desktop.exe"))?;
            fs::write(stage.path().join("savfox-gateway.exe"), b"new gateway")?;
        } else {
            let marker = if scope == "/ALLUSERS" {
                "savfox-all-users"
            } else {
                "savfox-current-user"
            };
            fs::write(root.join(marker), b"")?;
            fs::copy(&fixture, stage.path().join("setup.exe"))?;
            cmd.arg(target.canonicalize()?)
                .arg(hex::encode(Sha256::digest(fs::read(&fixture)?)));
        }
        let mut child = cmd.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(45);
        while !stage.path().join("ready").exists() {
            ensure!(
                child.try_wait()?.is_none() && Instant::now() < deadline,
                "Helper not ready"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read(root.join("savfox-gateway.exe"))?, b"old gateway");
        child
            .stdin
            .take()
            .context("missing stdin")?
            .write_all(b"install")?;
        ensure!(child.wait()?.success(), "Update failed");
        while !root.join("restarted").exists() {
            ensure!(Instant::now() < deadline, "Desktop did not restart");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read(target)?, fs::read(&fixture)?);
        assert!(stage.path().join("finished").exists());
    }
    Ok(())
}
