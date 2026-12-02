use std::fs;
use std::io::{self, Read, Seek};
use std::path::Path;

use anyhow::{Context, Result};
use zip::ZipArchive;

// Normalize separators before checking components, so an archive produced on
// another platform cannot turn a parent directory into an overwrite target.
pub(super) fn normalized_entry_name(raw: &str) -> anyhow::Result<String> {
    use std::path::Component;

    let name = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for component in Path::new(&name).components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("ZIP path is not UTF-8"))?;
                if part.contains([':', '\0']) || part.ends_with('.') || part.ends_with(' ') {
                    anyhow::bail!("ZIP path has an ambiguous component: {raw}");
                }
                parts.push(part);
            }
            Component::CurDir => {}
            _ => anyhow::bail!("ZIP path leaves its installation directory: {raw}"),
        }
    }
    let mut normalized = parts.join("/");
    if name.ends_with('/') && !normalized.is_empty() {
        normalized.push('/');
    }
    Ok(normalized)
}

/// Extract only into a newly created staging directory.
pub(super) fn extract_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    root: &Path,
    relative: &str,
) -> Result<()> {
    let mut file = archive.by_index(index)?;
    if relative.is_empty() {
        return Ok(());
    }
    let target = root.join(relative);
    if file.is_dir() {
        fs::create_dir_all(&target)?;
    } else {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        io::copy(&mut file, &mut fs::File::create(&target)?)
            .with_context(|| format!("cannot extract {relative}"))?;
    }
    Ok(())
}

/// Prepare the complete tree before publishing. Concurrent ZIP installers recheck skip/overwrite
/// under the same filesystem lock. A failed replacement restores the previous directory.
pub(super) fn replace_from_archive(
    skills_dir: &Path,
    target: &Path,
    skip_existing: bool,
    prepare: impl FnOnce(&Path) -> Result<()>,
) -> Result<bool> {
    let parent = target.parent().context("skill needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    anyhow::ensure!(
        parent.starts_with(skills_dir.canonicalize()?),
        "skill parent outside skills directory"
    );
    if skip_existing && target.is_dir() {
        return Ok(false);
    }
    let staging = tempfile::Builder::new()
        .prefix(".savfox-install-")
        .tempdir_in(&parent)?;
    let prepared = staging.path().join("new");
    fs::create_dir(&prepared)?;
    prepare(&prepared)?;

    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(skills_dir.join(".savfox-archive.lock"))?;
    lock.lock()?;
    let backup = staging.path().join("previous");
    let had_previous = match fs::symlink_metadata(target) {
        Ok(meta) => {
            anyhow::ensure!(meta.is_dir(), "existing skill is not a directory");
            if skip_existing {
                return Ok(false);
            }
            fs::rename(target, &backup).context("cannot move previous skill")?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if let Err(error) = fs::rename(&prepared, target) {
        if had_previous && let Err(restore) = fs::rename(&backup, target) {
            let retained = staging.keep().join("previous");
            anyhow::bail!(
                "install failed ({error}); restore failed ({restore}); previous skill at {}",
                retained.display()
            );
        }
        return Err(error.into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_skip_installs_publish_exactly_one_complete_skill() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let target = root.join("shared");
        let prepared = std::sync::Barrier::new(2);
        let install = |value: &str| {
            replace_from_archive(root, &target, true, |stage| {
                fs::write(stage.join("SKILL.md"), value)?;
                prepared.wait();
                Ok(())
            })
            .unwrap()
        };
        let (a, b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| install("first"));
            let second = scope.spawn(|| install("second"));
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_ne!(a, b);
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).unwrap(),
            if a { "first" } else { "second" }
        );
    }
}
