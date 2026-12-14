use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};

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

const JOURNAL: &str = ".savfox-archive-transaction.json";
pub(super) const STAGE_PREFIX: &str = ".savfox-install-";

#[derive(serde::Serialize, serde::Deserialize)]
struct Replacement {
    // Both paths are relative so a relocated skills directory can still recover.
    target: PathBuf,
    stage_name: String,
}

/// Archive administration files share the root with package directories.
pub(super) fn check_skill_root_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.eq_ignore_ascii_case(JOURNAL)
            && !name.eq_ignore_ascii_case(".savfox-archive.lock")
            && !name.to_ascii_lowercase().starts_with(STAGE_PREFIX),
        "skill name conflicts with an archive administration file: {name}"
    );
    Ok(())
}

impl Replacement {
    fn persist(&self, root: &Path) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(root.join(JOURNAL))?;
        Ok(())
    }
}

pub(super) fn lock_and_recover(root: &Path) -> Result<fs::File> {
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".savfox-archive.lock"))?;
    lock.lock()?;
    let journal = root.join(JOURNAL);
    let file = match fs::File::open(&journal) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(lock),
        Err(err) => return Err(err.into()),
    };
    let transaction: Replacement =
        serde_json::from_reader(file).context("invalid skill replacement journal")?;
    anyhow::ensure!(
        transaction
            .target
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
            && transaction.target.file_name().is_some()
            && Path::new(&transaction.stage_name)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(&transaction.stage_name)
            && transaction.stage_name.starts_with(STAGE_PREFIX),
        "invalid skill replacement paths"
    );
    let target = root.join(&transaction.target);
    let parent = target
        .parent()
        .context("skill needs a parent directory")?
        .canonicalize()?;
    anyhow::ensure!(
        parent.starts_with(root.canonicalize()?),
        "skill parent outside skills directory"
    );
    let stage = parent.join(&transaction.stage_name);
    match stage.symlink_metadata() {
        Ok(metadata) => {
            anyhow::ensure!(metadata.is_dir(), "invalid skill staging directory");
            match target.symlink_metadata() {
                Ok(installed) => {
                    anyhow::ensure!(
                        installed.is_dir(),
                        "unexpected file at installed skill path"
                    );
                    anyhow::ensure!(
                        !(stage.join("new").try_exists()?
                            && stage.join("previous").try_exists()?),
                        "target was recreated during interrupted replacement; previous skill retained at {}",
                        stage.join("previous").display()
                    );
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::rename(stage.join("previous"), &target)
                        .context("cannot restore interrupted skill replacement")?;
                }
                Err(err) => return Err(err.into()),
            }
            fs::remove_dir_all(&stage).context("cannot clean up interrupted skill replacement")?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            anyhow::ensure!(
                target.is_dir(),
                "both installed and staged skill are missing"
            );
        }
        Err(err) => return Err(err.into()),
    }
    fs::remove_file(journal)?;
    Ok(lock)
}

pub(super) fn recover_before_inspection(root: &Path) -> Result<()> {
    if root.join(JOURNAL).try_exists()? {
        drop(lock_and_recover(root)?);
    }
    Ok(())
}

fn prepare_skill_parent(skills_dir: &Path, target: &Path) -> Result<PathBuf> {
    fs::create_dir_all(skills_dir)?;
    // A missing ancestor may itself be the target of an interrupted replacement.
    let _lock = lock_and_recover(skills_dir)?;
    let parent = target.parent().context("skill needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    anyhow::ensure!(
        parent.starts_with(skills_dir.canonicalize()?),
        "skill parent outside skills directory"
    );
    Ok(parent)
}

/// Prepare the complete tree before publishing. Concurrent installers recheck skip/overwrite
/// under the same filesystem lock. A failed replacement restores the previous directory.
pub(super) fn publish_skill(
    skills_dir: &Path,
    target: &Path,
    skip_existing: bool,
    prepare: impl FnOnce(&Path) -> Result<()>,
) -> Result<bool> {
    let parent = prepare_skill_parent(skills_dir, target)?;
    if skip_existing && target.is_dir() {
        return Ok(false);
    }
    let staging = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(&parent)?;
    let prepared = staging.path().join("new");
    fs::create_dir(&prepared)?;
    prepare(&prepared)?;

    let _lock = lock_and_recover(skills_dir)?;
    let backup = staging.path().join("previous");
    let had_previous = match fs::symlink_metadata(target) {
        Ok(meta) => {
            anyhow::ensure!(meta.is_dir(), "existing skill is not a directory");
            if skip_existing {
                return Ok(false);
            }
            Replacement {
                target: target.strip_prefix(skills_dir)?.to_owned(),
                stage_name: staging
                    .path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("invalid skill staging directory name")?
                    .to_owned(),
            }
            .persist(skills_dir)?;
            if let Err(err) = fs::rename(target, &backup) {
                fs::remove_file(skills_dir.join(JOURNAL))?;
                return Err(err).context("cannot move previous skill");
            }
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
        if had_previous {
            fs::remove_file(skills_dir.join(JOURNAL))?;
        }
        return Err(error.into());
    }
    if had_previous {
        // Release the journal after the old tree has been retired.
        staging
            .close()
            .context("cannot retire previous skill after publishing replacement")?;
        fs::remove_file(skills_dir.join(JOURNAL))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_install_recovers_interrupted_publication_before_skip() {
        for published in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path();
            let target = root.join("org").join("my-skill");
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("SKILL.md"), "old").unwrap();
            let stage = target.parent().unwrap().join(".savfox-install-test");
            fs::create_dir(&stage).unwrap();
            Replacement {
                target: PathBuf::from("org/my-skill"),
                stage_name: ".savfox-install-test".into(),
            }
            .persist(root)
            .unwrap();
            fs::rename(&target, stage.join("previous")).unwrap();
            if published {
                fs::create_dir(&target).unwrap();
                fs::write(target.join("SKILL.md"), "new").unwrap();
            }
            assert!(!publish_skill(root, &target, true, |_| panic!("existing skill")).unwrap());
            assert_eq!(
                fs::read_to_string(target.join("SKILL.md")).unwrap(),
                if published { "new" } else { "old" }
            );
            assert!(!stage.exists());
            assert!(!root.join(JOURNAL).exists());
            recover_before_inspection(root).unwrap();
        }
    }

    #[test]
    fn nested_install_recovers_its_parent_before_creating_directories() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let stage = root.join(".savfox-install-test");
        fs::create_dir_all(stage.join("new")).unwrap();
        fs::create_dir(stage.join("previous")).unwrap();
        fs::write(stage.join("previous/SKILL.md"), "parent").unwrap();
        Replacement {
            target: "org".into(),
            stage_name: ".savfox-install-test".into(),
        }
        .persist(root)
        .unwrap();
        let child = root.join("org/child");
        publish_skill(root, &child, true, |new| {
            fs::write(new.join("SKILL.md"), "child")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("org/SKILL.md")).unwrap(),
            "parent"
        );
        assert_eq!(fs::read_to_string(child.join("SKILL.md")).unwrap(), "child");
    }

    #[test]
    fn concurrent_skip_installs_publish_exactly_one_complete_skill() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let target = root.join("shared");
        let prepared = std::sync::Barrier::new(2);
        let install = |value: &str| {
            publish_skill(root, &target, true, |stage| {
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
