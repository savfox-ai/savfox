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
    let mut staged = Command::new("git");
    staged
        .current_dir(&root)
        .args(["diff", "--cached", "--color"]);
    let mut tracked = Command::new("git");
    tracked.current_dir(&root).args(["diff", "--color"]);
    let mut files = Command::new("git");
    files
        .current_dir(&root)
        .args(["ls-files", "--others", "--exclude-standard", "-z"]);
    let (staged, tracked, files) =
        tokio::try_join!(staged.output(), tracked.output(), files.output())?;
    for result in [&staged, &tracked, &files] {
        if !result.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&result.stderr).into_owned(),
            ));
        }
    }
    let mut unstaged = String::from_utf8_lossy(&tracked.stdout).into_owned();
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
            unstaged.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    let mut diff = String::new();
    if !staged.stdout.is_empty() {
        diff.push_str("Staged changes\n");
        diff.push_str(&String::from_utf8_lossy(&staged.stdout));
    }
    if !unstaged.is_empty() {
        if !diff.is_empty() {
            diff.push('\n');
        }
        diff.push_str("Unstaged changes\n");
        diff.push_str(&unstaged);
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

    async fn git(root: &Path, args: &[&str]) -> io::Result<()> {
        let result = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .await?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(())
    }

    #[tokio::test]
    async fn staged_changes_before_first_commit_and_clean_worktree() -> io::Result<()> {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        git(root, &["init"]).await?;
        assert_eq!(get_git_diff(root).await?, (true, String::new()));
        std::fs::write(root.join("new.txt"), "first version\n")?;
        git(root, &["add", "new.txt"]).await?;
        let (_, diff) = get_git_diff(root).await?;
        let diff = crate::ansi::ansi_escape(&diff).to_string();
        assert!(
            diff.starts_with("Staged changes\n") && diff.contains("+first version"),
            "{diff}"
        );
        assert!(!diff.contains("Unstaged changes"), "{diff}");
        Ok(())
    }

    #[tokio::test]
    async fn staged_and_unstaged_edits_that_cancel_remain_visible() -> io::Result<()> {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        git(root, &["init"]).await?;
        let path = root.join("tracked.txt");
        std::fs::write(&path, "base\n")?;
        git(root, &["add", "."]).await?;
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "base",
            ],
        )
        .await?;
        std::fs::write(&path, "indexed\n")?;
        git(root, &["add", "tracked.txt"]).await?;
        std::fs::write(&path, "base\n")?;
        let (_, diff) = get_git_diff(root).await?;
        let diff = crate::ansi::ansi_escape(&diff).to_string();
        let (staged, unstaged) = diff.split_once("Unstaged changes\n").expect("both layers");
        assert!(
            staged.contains("-base") && staged.contains("+indexed"),
            "{staged}"
        );
        assert!(
            unstaged.contains("-indexed") && unstaged.contains("+base"),
            "{unstaged}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn git_path_preserves_non_utf8_bytes_without_filesystem_conversion() {
        use std::os::unix::ffi::OsStrExt;
        let raw = b"line\nraw-\xff";
        let path = git_path(raw).expect("Unix paths are byte sequences");
        assert_eq!(path.as_bytes(), raw);
    }

    #[tokio::test]
    async fn session_subdirectory_sees_root_changes_and_quoted_names() -> io::Result<()> {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        git(root, &["init"]).await?;
        std::fs::create_dir(root.join("sub"))?;
        std::fs::write(root.join(" tracked.txt"), "original\n")?;
        git(root, &["add", "."]).await?;
        std::fs::write(root.join(" tracked.txt"), "tracked-marker\n")?;
        std::fs::write(root.join(" 中文.txt"), "untracked-marker\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw = root.join(OsString::from_vec(b"line\nraw-\xff".to_vec()));
            // Filesystems such as APFS reject invalid UTF-8 at creation.
            // Still exercise Git's newline quoting and lookup from the subdirectory.
            if let Err(err) = std::fs::write(raw, "raw-name-marker") {
                if err.raw_os_error() != Some(libc::EILSEQ) {
                    return Err(err);
                }
                std::fs::write(root.join("line\nraw-中文"), "raw-name-marker")?;
            }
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
