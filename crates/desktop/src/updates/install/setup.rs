//! The Windows installer owns UAC and rollback. The waiting helper and the
//! restarted application retain the initiating user's identity and profile.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Portable,
    AllUsers,
    CurrentUser,
}

pub(crate) fn scope(root: &Path) -> Result<Scope> {
    if !cfg!(windows) {
        return Ok(Scope::Portable);
    }
    let marker = root.join("savfox-all-users");
    if marker.try_exists()? {
        return Ok(Scope::AllUsers);
    }
    if root.join("savfox-current-user").try_exists()? {
        return Ok(Scope::CurrentUser);
    }
    from_write_probe(tempfile::NamedTempFile::new_in(root).map(drop))
}

fn from_write_probe(probe: std::io::Result<()>) -> Result<Scope> {
    match probe {
        Ok(_) => Ok(Scope::Portable),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(Scope::AllUsers),
        Err(e) => Err(e.into()),
    }
}

fn installer_command(path: &Path, root: &Path, scope: Scope) -> Result<Command> {
    let mut dir = std::ffi::OsString::from("/DIR=");
    dir.push(dunce::simplified(root));
    let mut command = Command::new(path);
    command
        .current_dir(path.parent().context("Missing setup directory")?)
        .arg(match scope {
            Scope::AllUsers => "/ALLUSERS",
            Scope::CurrentUser => "/CURRENTUSER",
            Scope::Portable => bail!("Installation scope changed"),
        })
        .args(["/SILENT", "/SP-", "/NORESTART", "/NORESTARTAPPLICATIONS"])
        .arg(dir);
    Ok(command)
}

pub(super) fn run(stage: &Path, target: &Path, tag: &str, digest: &str) -> Result<()> {
    ensure!(cfg!(windows) && target.is_absolute());
    ensure!(stage.parent() == Some(crate::data_dir().join("updates").canonicalize()?.as_path()));
    let root = target.parent().context("Missing install directory")?;
    ensure!(target == root.join(&names()[0]) && hash(target)? == hash(&stage.join(helper_name()))?);
    let setup = stage.join("setup.exe");
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
    }
    let mut file = options.open(&setup)?;
    ensure!(archive::digest(&mut file)? == digest);
    let mut command = installer_command(&setup, root, scope(root)?)?;
    await_parent(stage)?;
    let result = (|| {
        ensure!(hash(target)? == hash(&stage.join(helper_name()))?);
        ensure!(command.status()?.success(), "Setup failed or was cancelled");
        check_version(target, tag)
    })();
    drop(file);
    let _ = fs::remove_file(setup);
    let _ = fs::remove_file(stage.join("ready"));
    let _ = File::create_new(stage.join("finished"));
    // Setup may have been cancelled at the UAC prompt. Reopen either way.
    reopen_after_setup(result, |failed| start(root, stage, failed).map(drop))
}

fn reopen_after_setup(result: Result<()>, restart: impl FnOnce(bool) -> Result<()>) -> Result<()> {
    restart(result.is_err())?;
    result
}

#[test]
fn cancelled_setup_reopens_as_failed() {
    let mut reopened = None;
    let result = reopen_after_setup(Err(anyhow::anyhow!("cancelled")), |failed| {
        reopened = Some(failed);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(reopened, Some(true));
}

#[test]
fn protected_folder_without_marker_uses_setup() -> Result<()> {
    assert_eq!(
        from_write_probe(Err(std::io::ErrorKind::PermissionDenied.into()))?,
        Scope::AllUsers
    );
    assert!(from_write_probe(Err(std::io::ErrorKind::NotFound.into())).is_err());
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn global_install_keeps_original_directory_and_scope() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert_eq!(scope(root.path())?, Scope::Portable);
    File::create(root.path().join("savfox-current-user"))?;
    assert_eq!(scope(root.path())?, Scope::CurrentUser);
    File::create(root.path().join("savfox-all-users"))?;
    assert_eq!(scope(root.path())?, Scope::AllUsers);
    let cmd = installer_command(
        Path::new(r"C:\temp\setup.exe"),
        Path::new(r"\\?\C:\Program Files\Savfox Desktop"),
        Scope::AllUsers,
    )?;
    let args: Vec<_> = cmd.get_args().collect();
    assert_eq!(args[0], "/ALLUSERS");
    assert_eq!(args[4], "/NORESTARTAPPLICATIONS");
    assert_eq!(args[5], r"/DIR=C:\Program Files\Savfox Desktop");
    Ok(())
}
