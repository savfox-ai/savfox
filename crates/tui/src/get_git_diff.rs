//! Compute the worktree diff shown by the TUI's /diff command.
use std::ffi::OsString;
use std::io;
use std::path::Path;

use futures::{StreamExt, stream};
use tokio::process::Command;

/// Returns whether the session is in a worktree and its tracked and untracked changes.
pub(crate) async fn get_git_diff(cwd: &Path) -> io::Result<(bool, String)> {
    // --show-cdup returns only "../" components, even for non-UTF-8 worktree names.
    let relative = match Command::new("git")
        .current_dir(cwd)
        .args(["rev-parse", "--show-cdup"])
        .output()
        .await
    {
        Ok(output) if output.status.success() => output.stdout,
        Ok(_) => return Ok((false, String::new())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((false, String::new())),
        Err(e) => return Err(e),
    };
    let root = cwd.join(String::from_utf8_lossy(&relative).trim_end());
    let mut tracked = Command::new("git");
    tracked.current_dir(&root).args(["diff", "--color"]);
    let mut files = Command::new("git");
    files
        .current_dir(&root)
        .args(["ls-files", "--others", "--exclude-standard", "-z"]);
    let (tracked, files) = tokio::try_join!(tracked.output(), files.output())?;
    for result in [&tracked, &files] {
        if !result.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&result.stderr).into_owned(),
            ));
        }
    }
    let mut diff = String::from_utf8_lossy(&tracked.stdout).into_owned();
    let names: Vec<OsString> = files
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .filter_map(git_path)
        .collect();
    let mut additions = stream::iter(names)
        .map(|path| {
            let root = &root;
            async move {
                let output = Command::new("git")
                    .current_dir(root)
                    .args(["diff", "--color", "--no-index", "--", "/dev/null"])
                    .arg(Path::new(".").join(path))
                    .output()
                    .await
                    .ok()?;
                matches!(output.status.code(), Some(0 | 1)).then_some(output.stdout)
            }
        })
        .buffered(8);
    while let Some(output) = additions.next().await {
        if let Some(bytes) = output {
            diff.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    Ok((true, diff))
}

#[cfg(unix)]
fn git_path(name: &[u8]) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Some(OsString::from_vec(name.to_vec()))
}

#[cfg(not(unix))]
fn git_path(name: &[u8]) -> Option<OsString> {
    std::str::from_utf8(name).ok().map(OsString::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_subdirectory_sees_root_changes_and_quoted_names() -> io::Result<()> {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        assert!(
            Command::new("git")
                .current_dir(root)
                .arg("init")
                .output()
                .await?
                .status
                .success()
        );
        std::fs::create_dir(root.join("sub"))?;
        std::fs::write(root.join(" tracked.txt"), "original\n")?;
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(["add", "."])
                .output()
                .await?
                .status
                .success()
        );
        std::fs::write(root.join(" tracked.txt"), "tracked-marker\n")?;
        std::fs::write(root.join(" 中文.txt"), "untracked-marker\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            std::fs::write(
                root.join(OsString::from_vec(b"line\nraw-\xff".to_vec())),
                "raw-name-marker",
            )?;
        }
        let (inside, diff) = get_git_diff(&root.join("sub")).await?;
        assert!(inside);
        assert_eq!(get_git_diff(root).await?.1, diff);
        assert!(
            diff.contains("original") && diff.contains("untracked-marker"),
            "{diff}"
        );
        #[cfg(unix)]
        assert!(diff.contains("raw-name-marker"));
        Ok(())
    }
}
