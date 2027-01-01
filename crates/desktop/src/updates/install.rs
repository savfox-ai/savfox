//! A copy of the running Desktop takes over only after it acknowledges readiness
//! and the managed user server has stopped. All renames stay on the install volume.
mod archive;
mod setup;
use setup::Scope;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use super::{Package, download};

const PREFIX: &str = ".savfox-update-";
const RETRY: Duration = Duration::from_millis(100);

fn names() -> [String; 2] {
    ["savfox-desktop", "savfox-gateway"]
        .map(|base| format!("{base}{}", std::env::consts::EXE_SUFFIX))
}

fn helper_name() -> String {
    format!("updater{}", std::env::consts::EXE_SUFFIX)
}

fn stage_id(dir: &Path) -> Result<&str> {
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid update directory")?;
    ensure!(
        name.strip_prefix(PREFIX)
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
    );
    Ok(name)
}

fn hash(path: &Path) -> Result<String> {
    ensure!(path.symlink_metadata()?.is_file());
    archive::digest(&mut File::open(path)?)
}

fn wait_for(child: &mut Child, marker: &Path, seconds: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        ensure!(child.try_wait()?.is_none(), "Update process exited early");
        if marker.is_file() {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "Update process timed out");
        std::thread::sleep(RETRY);
    }
}

pub(crate) struct Pending {
    stage: Option<TempDir>,
    helper: Child,
    resume: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.stage.is_some() {
            let _ = self.helper.kill();
            let _ = self.helper.wait();
            if self.resume {
                let _ = crate::server::spawn_user();
            }
        }
    }
}

impl Pending {
    pub(crate) fn commit(mut self) -> Result<()> {
        let mut pipe = self.helper.stdin.take().context("Missing updater pipe")?;
        pipe.write_all(b"install")?;
        if let Some(stage) = self.stage.take() {
            let _ = stage.keep();
        }
        // EOF is the final signal. The OS closes this handle on process exit.
        static PARENT: std::sync::OnceLock<std::process::ChildStdin> = std::sync::OnceLock::new();
        ensure!(PARENT.set(pipe).is_ok(), "Update already in progress");
        Ok(())
    }
}

pub(super) fn needs_setup() -> Result<bool> {
    let current = std::env::current_exe()?.canonicalize()?;
    Ok(
        setup::scope(current.parent().context("Missing application directory")?)?
            != Scope::Portable,
    )
}

fn check_version(exe: &Path, tag: &str) -> Result<()> {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .arg("--check-version")
        .arg(tag)
        .stdin(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Candidate version mismatch");
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Candidate version check timed out");
        }
        std::thread::sleep(RETRY);
    }
}

pub(super) fn prepare(package: &Package) -> Result<Pending> {
    let current = std::env::current_exe()?.canonicalize()?;
    let root = current.parent().context("Missing install directory")?;
    ensure!(
        current == root.join(&names()[0]),
        "Unexpected desktop filename"
    );
    let setup = needs_setup()?;
    ensure!(
        setup == package.name.ends_with("-setup.exe"),
        "Installation scope changed"
    );
    let cache = crate::data_dir().join("updates");
    let stage = tempfile::Builder::new()
        .prefix(PREFIX)
        .rand_bytes(16)
        .tempdir_in(if setup { cache.as_path() } else { root })?;
    // Work on a private snapshot so changes to the shared download cache
    // cannot change the bytes between SHA-256 verification and extraction.
    let mut snapshot = tempfile::NamedTempFile::new_in(stage.path())?;
    let mut source = File::open(download::installer(package))?.take(package.size + 1);
    ensure!(std::io::copy(&mut source, &mut snapshot)? == package.size);
    let digest = package.digest.as_deref().context("Missing digest")?;
    if setup {
        ensure!(archive::digest(snapshot.as_file_mut())? == digest);
        snapshot.persist_noclobber(stage.path().join("setup.exe"))?;
    } else {
        archive::unpack(snapshot.into_file(), stage.path(), digest, cfg!(windows))?;
        check_version(&stage.path().join(&names()[0]), &package.tag)?;
    }
    let helper = stage.path().join(helper_name());
    fs::copy(&current, &helper)?;
    let mut command = Command::new(helper);
    command
        .arg("--apply-update")
        .arg(&package.tag)
        .stdin(Stdio::piped());
    if setup {
        command.arg(&current).arg(digest);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut pending = Pending {
        helper: command.spawn()?,
        resume: false,
        stage: Some(stage),
    };
    let ready = pending
        .stage
        .as_ref()
        .context("Missing stage")?
        .path()
        .join("ready");
    wait_for(&mut pending.helper, &ready, 60)?;
    // The elevated installer owns SCM stop/resume. Only stop our own per-user supervisor.
    let marker = ready.with_file_name("resume-background");
    File::create_new(&marker)?;
    pending.resume = crate::server::stop_user(&current)?;
    if !pending.resume {
        fs::remove_file(marker)?;
    }
    Ok(pending)
}

// Windows may hold an executable open briefly after its last window closes.
fn rename(from: &Path, to: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(RETRY)
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn replace(root: &Path, stage: &Path, start: impl FnOnce() -> Result<()>) -> Result<()> {
    let mut moved = Vec::new();
    let result = (|| {
        for name in names() {
            let target = root.join(&name);
            let backup = stage.join(format!("{name}.previous"));
            ensure!(!backup.try_exists()?);
            rename(&target, &backup)?;
            moved.push((target.clone(), backup));
            rename(&stage.join(name), &target)?;
        }
        start()
    })();
    if result.is_err() {
        for (target, backup) in moved.iter().rev() {
            if target.try_exists()? {
                rename(
                    target,
                    &stage.join(target.file_name().context("Missing filename")?),
                )?;
            }
            rename(backup, target)?;
        }
    }
    result
}

fn start(root: &Path, stage: &Path, rollback: bool) -> Result<Child> {
    let mut cmd = Command::new(root.join(&names()[0]));
    if stage.join("resume-background").exists() {
        cmd.env("SAVFOX_RESUME_BACKGROUND", "1");
    } else {
        cmd.env_remove("SAVFOX_RESUME_BACKGROUND");
    }
    Ok(cmd
        .arg(if rollback {
            "--rolled-back"
        } else {
            "--updated"
        })
        .arg(stage_id(stage)?)
        .stdin(Stdio::null())
        .spawn()?)
}

fn await_parent(stage: &Path) -> Result<()> {
    File::create_new(stage.join("ready"))?;
    let mut command = Vec::new();
    std::io::stdin().take(8).read_to_end(&mut command)?;
    ensure!(command == b"install", "Update cancelled");
    Ok(())
}

pub(crate) fn apply(tag: &str, target: Option<PathBuf>, digest: Option<String>) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let stage = exe.parent().context("Missing stage")?;
    stage_id(stage)?;
    let root = stage.parent().context("Missing install directory")?;
    ensure!(exe == stage.join(helper_name()));
    let version = semver::Version::parse(tag.strip_prefix('v').context("Invalid tag")?)?;
    ensure!(
        version.pre.is_empty()
            && version.build.is_empty()
            && version > semver::Version::parse(env!("CARGO_PKG_VERSION"))?
    );
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(crate::data_dir().join("update.lock"))?;
    lock.try_lock()?;
    if let Some(target) = target {
        return setup::run(
            stage,
            &target,
            tag,
            &digest.context("Missing setup digest")?,
        );
    }
    let [desktop, gateway] = names();
    let installed = [root.join(&desktop), root.join(&gateway)];
    let candidates = [stage.join(&desktop), stage.join(&gateway)];
    let files = [&installed[0], &installed[1], &candidates[0], &candidates[1]];
    let fingerprints = || files.iter().map(|p| hash(p)).collect::<Result<Vec<_>>>();
    let expected = fingerprints()?;
    ensure!(hash(&exe)? == expected[0]);
    await_parent(stage)?;
    let result = (|| {
        ensure!(fingerprints()? == expected, "Application or update changed");
        replace(root, stage, || {
            let mut child = start(root, stage, false)?;
            let health = stage.join("healthy");
            if wait_for(&mut child, &health, 90).is_err()
                || fs::read_to_string(&health).ok().as_deref() != Some(tag)
            {
                let _ = child.kill();
                let _ = child.wait();
                if stage.join("resume-background").exists() {
                    crate::server::stop_user(&installed[0])?;
                }
                bail!("Updated desktop did not connect to its gateway");
            }
            Ok(())
        })
    })();
    if result.is_err() {
        // Never launch a mixed pair or discard backups if restoration failed.
        ensure!(hash(&installed[0])? == expected[0] && hash(&installed[1])? == expected[1]);
        start(root, stage, true)?;
    }
    for name in names() {
        let _ = fs::remove_file(stage.join(format!("{name}.previous")));
        let _ = fs::remove_file(stage.join(name));
    }
    let _ = fs::remove_file(stage.join("ready"));
    let _ = fs::remove_file(stage.join("healthy"));
    File::create_new(stage.join("finished"))?;
    result
}

pub(crate) fn acknowledge(id: &str, rollback: bool) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let mut stage = exe.parent().context("Missing install directory")?.join(id);
    ensure!(stage_id(&stage)? == id);
    if !stage.is_dir() {
        stage = crate::data_dir().join("updates").join(id);
    }
    ensure!(stage_id(&stage)? == id && stage.symlink_metadata()?.is_dir());
    if !rollback && !stage.join("finished").exists() {
        let mut file = tempfile::NamedTempFile::new_in(&stage)?;
        write!(file, "v{}", env!("CARGO_PKG_VERSION"))?;
        file.persist_noclobber(stage.join("healthy"))?;
    }
    std::thread::spawn(move || {
        for _ in 0..300 {
            if stage.join("finished").is_file()
                && fs::remove_file(stage.join(helper_name())).is_ok()
            {
                let _ = fs::remove_file(stage.join("resume-background"));
                let _ = fs::remove_file(stage.join("finished"));
                let _ = fs::remove_dir(stage);
                break;
            }
            std::thread::sleep(RETRY);
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_both_binaries_on_partial_replacement_or_failed_startup() -> Result<()> {
        for fail_second in [true, false] {
            let dir = tempfile::tempdir()?;
            let stage = tempfile::tempdir_in(dir.path())?;
            for (index, name) in names().iter().enumerate() {
                fs::write(dir.path().join(name), format!("old {index}"))?;
                if index == 0 || !fail_second {
                    fs::write(stage.path().join(name), "new")?;
                }
            }
            let result = replace(dir.path(), stage.path(), || {
                assert!(!fail_second);
                for name in names() {
                    assert_eq!(fs::read(dir.path().join(name))?, b"new");
                }
                bail!("simulated failed startup")
            });
            assert!(result.is_err());
            for (index, name) in names().iter().enumerate() {
                assert_eq!(
                    fs::read_to_string(dir.path().join(name))?,
                    format!("old {index}")
                );
            }
        }
        Ok(())
    }

    #[test]
    fn accepts_only_verified_complete_archives() -> Result<()> {
        let [desktop, gateway] = names();
        for extra in [None, Some("../escape"), Some("unknown")] {
            let stage = tempfile::tempdir()?;
            let mut zip = zip::ZipWriter::new(tempfile::tempfile()?);
            for name in [desktop.as_str(), gateway.as_str(), "LICENSE-APACHE"]
                .into_iter()
                .chain(extra)
            {
                zip.start_file(name, zip::write::SimpleFileOptions::default())?;
                zip.write_all(b"fixture")?;
            }
            let mut file = zip.finish()?;
            let digest = archive::digest(&mut file)?;
            assert!(archive::unpack(file.try_clone()?, stage.path(), "incorrect", true).is_err());
            assert_eq!(
                archive::unpack(file, stage.path(), &digest, true).is_ok(),
                extra.is_none()
            );
        }
        let stage = tempfile::tempdir()?;
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            tempfile::tempfile()?,
            flate2::Compression::fast(),
        ));
        for name in names() {
            let mut header = tar::Header::new_gnu();
            header.set_size(7);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, name, &b"fixture"[..])?;
        }
        let mut file = tar.into_inner()?.finish()?;
        let digest = archive::digest(&mut file)?;
        archive::unpack(file, stage.path(), &digest, false)?;
        Ok(())
    }
}
