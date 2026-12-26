//! Build the same ordered patch for command verification and execution.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::TempPath;

use crate::{
    AffectedPaths, ApplyPatchError, ApplyPatchFileChange, Hunk, IoError, apply_chunks, unified_diff,
};

struct Edit {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
    touches: usize,
}

#[derive(Default)]
pub(super) struct PatchPlan {
    files: Vec<Edit>,
    indices: HashMap<PathBuf, usize>,
    moves: Vec<(usize, usize)>,
    affected: AffectedPaths,
}

impl PatchPlan {
    pub(super) fn new(hunks: &[Hunk], cwd: &Path) -> Result<Self, ApplyPatchError> {
        let mut plan = Self::default();
        for hunk in hunks {
            let path = hunk.resolve_path(cwd);
            match hunk {
                Hunk::AddFile { contents, .. } => {
                    let index = plan.touch(&path, true)?;
                    plan.files[index].after = Some(contents.clone());
                    plan.affected.added.push(path);
                }
                Hunk::DeleteFile { .. } => {
                    let index = plan.touch(&path, false).map_err(|err| IoError {
                        context: format!("Failed to read file to delete {}", path.display()),
                        source: err.source,
                    })?;
                    plan.files[index].after = None;
                    plan.affected.deleted.push(path);
                }
                Hunk::UpdateFile {
                    move_path, chunks, ..
                } => {
                    let source = plan.touch(&path, false)?;
                    let original = plan.files[source].after.as_deref().ok_or_else(|| {
                        ApplyPatchError::ComputeReplacements(format!(
                            "File already removed: {}",
                            path.display()
                        ))
                    })?;
                    let contents = apply_chunks(&path, original, chunks)?;
                    let dest = if let Some(dest) = move_path {
                        plan.touch(&cwd.join(dest), true)?
                    } else {
                        source
                    };
                    if source != dest {
                        plan.files[source].after = None;
                        plan.moves.push((source, dest));
                    }
                    plan.files[dest].after = Some(contents);
                    plan.affected.modified.push(plan.files[dest].path.clone());
                }
            }
        }
        // Preserve each spelling for approval and diagnostics, but compare
        // actual destinations, including aliases of not-yet-created files.
        let mut targets = HashSet::new();
        for (path, &index) in &plan.indices {
            let target =
                target_identity(path, plan.files[index].before.is_some()).map_err(|source| {
                    IoError {
                        context: format!("Failed to prepare target {}", path.display()),
                        source,
                    }
                })?;
            if !targets.insert(target) {
                return Err(ApplyPatchError::ComputeReplacements(format!(
                    "Multiple paths refer to the same file: {}",
                    path.display()
                )));
            }
        }
        for path in &targets {
            if let Some(parent) = path.ancestors().skip(1).find(|p| targets.contains(*p)) {
                return Err(ApplyPatchError::ComputeReplacements(format!(
                    "Patch target {} is also a parent of {}",
                    parent.display(),
                    path.display()
                )));
            }
        }
        Ok(plan)
    }

    fn touch(&mut self, path: &Path, allow_new: bool) -> Result<usize, IoError> {
        let context = || {
            if allow_new {
                format!("Failed to prepare file {}", path.display())
            } else {
                format!("Failed to read file to update {}", path.display())
            }
        };
        let error = |source| IoError {
            context: context(),
            source,
        };
        // Keep the caller's spelling for diagnostics. Absolute keys also match
        // references to a relative target via its absolute path.
        let key = std::path::absolute(path).map_err(error)?;
        if let Some(&index) = self.indices.get(&key) {
            let file = &mut self.files[index];
            if !allow_new && file.after.is_none() {
                return Err(error(io::Error::other(
                    "file already removed by this patch",
                )));
            }
            file.touches += 1;
            return Ok(index);
        }
        let before = snapshot(path, allow_new).map_err(error)?;
        let index = self.files.len();
        self.indices.insert(key, index);
        self.files.push(Edit {
            path: path.to_owned(),
            after: before.clone(),
            before,
            touches: 1,
        });
        Ok(index)
    }

    pub(super) fn changes(&self) -> HashMap<PathBuf, ApplyPatchFileChange> {
        let mut changes = HashMap::new();
        for file in &self.files {
            let change = match (&file.before, &file.after) {
                (None, Some(content)) => ApplyPatchFileChange::Add {
                    content: content.clone(),
                },
                (Some(content), None) => ApplyPatchFileChange::Delete {
                    content: content.clone(),
                },
                // Keep intermediate paths visible to approval checks even
                // when the patch adds and then removes a temporary file.
                (before, after) => ApplyPatchFileChange::Update {
                    unified_diff: unified_diff(
                        before.as_deref().unwrap_or_default(),
                        after.as_deref().unwrap_or_default(),
                        1,
                    ),
                    move_path: None,
                    new_content: after.clone().unwrap_or_default(),
                },
            };
            changes.insert(file.path.clone(), change);
        }
        // Represent a simple move once. Chains and overwrites retain all
        // path-specific diffs so the preview includes every affected path.
        for &(from, to) in &self.moves {
            let source = &self.files[from];
            let dest = &self.files[to];
            if source.touches == 1
                && dest.touches == 1
                && dest.before.is_none()
                && let (Some(before), Some(after)) = (&source.before, &dest.after)
            {
                changes.remove(&dest.path);
                changes.insert(
                    source.path.clone(),
                    ApplyPatchFileChange::Update {
                        unified_diff: unified_diff(before, after, 1),
                        move_path: Some(dest.path.clone()),
                        new_content: after.clone(),
                    },
                );
            }
        }
        changes
    }

    pub(super) fn commit(mut self) -> Result<AffectedPaths, ApplyPatchError> {
        if self.files.is_empty() {
            return Err(ApplyPatchError::ComputeReplacements(
                "No files were modified.".into(),
            ));
        }
        self.files
            .retain(|edit| edit.before.is_some() || edit.after.is_some());
        // Install destinations before deleting any sources.
        self.files.sort_by_key(|edit| edit.after.is_none());
        let mut created = Vec::new();
        let mut applied = 0;
        let result = (|| {
            let staged = self
                .files
                .iter()
                .map(|edit| {
                    edit.stage(&mut created).map_err(|source| IoError {
                        context: format!("Failed to stage {}", edit.path.display()),
                        source,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            for (edit, temp) in self.files.iter().zip(staged) {
                edit.install(temp).map_err(|source| IoError {
                    context: format!("Failed to commit {}", edit.path.display()),
                    source,
                })?;
                applied += 1;
            }
            Ok::<_, IoError>(())
        })();
        if let Err(source) = result {
            created.reverse();
            created.retain(|dir| fs::remove_dir(dir).is_err());
            if applied == 0 && created.is_empty() {
                return Err(source.into());
            }
            let (done, pending) = self.files.split_at(applied);
            return Err(ApplyPatchError::PartialApplication {
                applied: done.iter().map(|file| file.path.clone()).collect(),
                pending: pending.iter().map(|file| file.path.clone()).collect(),
                directories: created,
                source,
            });
        }
        Ok(self.affected)
    }
}

/// Resolve symlinks and parent references in the existing prefix before
/// appending missing directories. Never collapse a parent reference through
/// a missing directory: creating it could change how the path resolves.
fn target_identity(path: &Path, exists: bool) -> io::Result<PathBuf> {
    for parent in path.ancestors().skip(1) {
        let meta = match fs::metadata(parent) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        if !meta.is_dir() || (cfg!(unix) && meta.permissions().readonly()) {
            return Err(io::Error::other("expected writable directory"));
        }
        if exists {
            return path.canonicalize();
        }
        let suffix = path.strip_prefix(parent).map_err(io::Error::other)?;
        if suffix
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(io::Error::other("unresolved parent reference"));
        }
        #[cfg(windows)]
        let suffix = suffix.to_string_lossy().to_lowercase();
        return Ok(parent.canonicalize()?.join(suffix));
    }
    Err(io::Error::other("no existing parent directory"))
}

fn snapshot(path: &Path, allow_new: bool) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Err(err) if allow_new && err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
        Ok(metadata) if !metadata.is_file() => Err(io::Error::other("expected a regular file")),
        Ok(metadata) if metadata.permissions().readonly() => {
            Err(io::Error::other("read-only file"))
        }
        Ok(_) => fs::read_to_string(path).map(Some),
    }
}

fn ensure_parent(dir: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        ensure_parent(parent, created)?;
    }
    fs::create_dir(dir)?;
    created.push(dir.to_path_buf());
    Ok(())
}

impl Edit {
    fn stage(&self, created: &mut Vec<PathBuf>) -> io::Result<Option<TempPath>> {
        let Some(content) = &self.after else {
            return Ok(None);
        };
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        ensure_parent(parent, created)?;
        let mut temp = match &self.before {
            Some(_) => {
                // Replacing a file must not bypass its write permissions.
                let target = fs::OpenOptions::new().write(true).open(&self.path)?;
                let temp = tempfile::NamedTempFile::new_in(parent)?;
                temp.as_file()
                    .set_permissions(target.metadata()?.permissions())?;
                temp
            }
            #[cfg(unix)]
            None => {
                use std::os::unix::fs::PermissionsExt;
                tempfile::Builder::new()
                    .permissions(fs::Permissions::from_mode(0o666))
                    .tempfile_in(parent)?
            }
            #[cfg(not(unix))]
            None => tempfile::NamedTempFile::new_in(parent)?,
        };
        temp.write_all(content.as_bytes())?;
        Ok(Some(temp.into_temp_path()))
    }

    fn install(&self, temp: Option<TempPath>) -> io::Result<()> {
        if snapshot(&self.path, true)? != self.before {
            return Err(io::Error::other("file changed during patch application"));
        }
        match temp {
            Some(temp) if self.before.is_none() => {
                temp.persist_noclobber(&self.path).map_err(|err| err.error)
            }
            Some(temp) => temp.persist(&self.path).map_err(|err| err.error),
            None => fs::remove_file(&self.path),
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    use super::*;
    use crate::parse_patch;

    fn plan(root: &Path, body: &str) -> Result<PatchPlan, ApplyPatchError> {
        let patch = parse_patch(&format!("*** Begin Patch\n{body}\n*** End Patch"))?;
        PatchPlan::new(&patch.hunks, root)
    }

    #[test]
    fn failed_second_install_reports_exact_residue_and_preserves_source() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let source = root.join("original");
        let dest = root.join("dest");
        let saved = root.join("new/saved");
        fs::write(&source, "original\n").unwrap();
        fs::write(&dest, "before\n").unwrap();
        let patch = plan(root, "*** Add File: new/saved\n+saved\n*** Update File: original\n*** Move to: dest\n@@\n-original\n+new").unwrap();

        // An independent edit lands after planning. The second replacement
        // must not overwrite it, and no source deletion may have happened.
        fs::write(&dest, "external\n").unwrap();
        let error = patch.commit().err().expect("second install should fail");
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("Do not replay the whole patch"));
        for path in [&source, &dest, &saved] {
            assert!(diagnostic.contains(&format!("{path:?}")));
        }
        let ApplyPatchError::PartialApplication {
            applied,
            pending,
            directories,
            source: cause,
        } = error
        else {
            panic!("expected partial application");
        };
        assert_eq!(applied, vec![saved.clone()]);
        assert_eq!(pending, vec![dest.clone(), source.clone()]);
        assert_eq!(directories, vec![root.join("new")]);
        assert!(cause.to_string().contains("file changed"));
        assert_eq!(fs::read_to_string(&saved).unwrap(), "saved\n");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "external\n");
        assert_eq!(fs::read_to_string(&source).unwrap(), "original\n");
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
        assert_eq!(fs::read_dir(root.join("new")).unwrap().count(), 1);

        // Simulate a user changing the successful write before recovery.
        fs::write(&saved, "user edit\n").unwrap();
        plan(
            root,
            "*** Update File: dest\n@@\n-external\n+external\n+new\n*** Delete File: original",
        )
        .unwrap()
        .commit()
        .unwrap();
        assert_eq!(fs::read_to_string(saved).unwrap(), "user edit\n");
        assert_eq!(fs::read_to_string(dest).unwrap(), "external\nnew\n");
        assert!(!source.exists());
    }

    #[test]
    fn failed_staging_removes_temporary_files_and_new_directories() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let patch = plan(
            root,
            "*** Add File: a/b/file\n+ok\n*** Add File: blocked/file\n+bad",
        )
        .unwrap();
        fs::write(root.join("blocked"), "intervening edit").unwrap();
        assert!(matches!(patch.commit(), Err(ApplyPatchError::IoError(_))));
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(root.join("blocked")).unwrap(),
            "intervening edit"
        );
    }

    #[test]
    fn repeated_edits_preview_one_diff_from_the_original() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "start\n").unwrap();
        let patch = plan(
            dir.path(),
            "*** Update File: file\n@@\n-start\n+step\n*** Update File: ./file\n@@\n-step\n+end",
        )
        .unwrap();
        assert_eq!(
            patch.changes()[&path],
            ApplyPatchFileChange::Update {
                unified_diff: "@@ -1 +1 @@\n-start\n+end\n".into(),
                move_path: None,
                new_content: "end\n".into(),
            }
        );
        patch.commit().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "end\n");
    }

    #[test]
    fn intermediate_paths_stay_visible_to_approval_without_touching_disk() {
        let dir = tempdir().unwrap();
        let patch = plan(
            dir.path(),
            "*** Add File: nested/temp\n+first\n*** Delete File: nested/temp",
        )
        .unwrap();
        assert!(
            patch
                .changes()
                .contains_key(&dir.path().join("nested/temp"))
        );
        patch.commit().unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn conflicting_file_and_directory_are_rejected_in_either_order() {
        let dir = tempdir().unwrap();
        for body in [
            "*** Add File: parent\n+a\n*** Add File: parent/child\n+b",
            "*** Add File: parent/child\n+b\n*** Add File: parent\n+a",
        ] {
            assert!(matches!(
                plan(dir.path(), body),
                Err(ApplyPatchError::ComputeReplacements(_))
            ));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn new_targets_cannot_conflict_with_an_aliased_parent() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let patch = "*** Add File: missing/parent\n+file\n*** Add File: sub/../missing/parent/child\n+child";
        assert!(plan(dir.path(), patch).is_err());
        assert!(!dir.path().join("missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn existing_and_symlink_parents_cannot_alias_new_files() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("link")).unwrap();
        for name in ["sub/../file", "link/file", "missing/../file"] {
            let body = format!("*** Add File: file\n+first\n*** Add File: {name}\n+second");
            assert!(plan(dir.path(), &body).is_err(), "{name}");
        }
        assert!(!dir.path().join("file").exists());
        assert!(!dir.path().join("missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_targets_and_preserves_executable_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempdir().unwrap();
        let file = dir.path().join("script");
        fs::write(&file, "run\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
        symlink(&file, dir.path().join("link")).unwrap();
        assert!(plan(dir.path(), "*** Add File: link\n+replacement").is_err());
        let patch = plan(dir.path(), "*** Update File: script\n@@\n-run\n+execute").unwrap();
        patch.commit().unwrap();
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o751
        );
    }
}
