//! A separate process lets the startup code change PATH before threads exist.
use std::process::Command;

fn main() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    if std::env::var_os("SAVFOX_BOOTSTRAP_TEST_CHILD").is_none() {
        // This harness must stay single-threaded before initialize changes PATH.
        // Nextest asks for both the complete and ignored lists before execution.
        let args = std::env::args_os().skip(1).collect::<Vec<_>>();
        if args.iter().any(|arg| arg == "--ignored") {
            return Ok(());
        }
        if args.iter().any(|arg| arg == "--list") {
            println!("startup: test");
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        std::fs::write(
            home.path().join(".env"),
            "BOOTSTRAP_EXAMPLE=loaded\nSAVFOX_TEST_RESERVED=ignored\n",
        )?;
        let status = Command::new(exe)
            .current_dir(home.path())
            .env("SAVFOX_BOOTSTRAP_TEST_CHILD", "1")
            .env("SAVFOX_HOME", home.path())
            .env_remove("BOOTSTRAP_EXAMPLE")
            .env_remove("SAVFOX_TEST_RESERVED")
            .status()?;
        anyhow::ensure!(status.success(), "startup test child failed");
        return Ok(());
    }

    let aliases = savfox_bootstrap::initialize();
    assert_eq!(std::env::var("BOOTSTRAP_EXAMPLE")?, "loaded");
    assert!(std::env::var_os("SAVFOX_TEST_RESERVED").is_none());
    if cfg!(debug_assertions) {
        let dir = aliases
            .as_ref()
            .expect("debug builds support temporary homes")
            .path();
        assert_eq!(
            std::env::split_paths(&std::env::var_os("PATH").expect("aliases require PATH"))
                .next()
                .as_deref(),
            Some(dir)
        );
        for name in ["apply_patch", "applypatch"] {
            #[cfg(unix)]
            assert_eq!(std::fs::read_link(dir.join(name))?, exe);
            #[cfg(windows)]
            assert!(
                std::fs::read_to_string(dir.join(format!("{name}.bat")))?
                    .contains(savfox_apply_patch::SAVFOX_APPLY_PATCH_ARG1)
            );
        }
        #[cfg(target_os = "linux")]
        assert_eq!(std::fs::read_link(dir.join("savfox-linux-sandbox"))?, exe);
    }
    let status = Command::new(exe)
        .arg(savfox_apply_patch::SAVFOX_APPLY_PATCH_ARG1)
        .arg("*** Begin Patch\n*** Add File: example.txt\n+patched\n*** End Patch")
        .status()?;
    anyhow::ensure!(status.success(), "patch dispatch failed");
    assert_eq!(std::fs::read_to_string("example.txt")?, "patched\n");
    Ok(())
}
