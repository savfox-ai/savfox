use std::io::Cursor;
use std::path::{Path, PathBuf};

use tracing::info;
use zip::ZipArchive;

use crate::archive::{extract_entry, normalized_entry_name, replace_from_archive};

/// Strategy for handling conflicts when installing skills from a zip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictStrategy {
    /// Overwrite existing skill directories.
    Overwrite,
    /// Skip skills that already exist.
    Skip,
}

/// Information about a conflict found during zip installation.
#[derive(Debug, Clone)]
pub struct ZipConflict {
    pub name: String,
    pub existing_path: PathBuf,
}

/// Result of a zip installation attempt.
#[derive(Debug, Clone)]
pub struct ZipInstallResult {
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<(String, String)>,
}

/// Install skills from zip bytes into the skills directory.
///
/// The zip is inspected for top-level folders:
/// - If there is a single top-level folder named "skills", its children are used.
/// - Otherwise, all top-level folders are treated as individual skills.
///
/// Each folder is installed to `{skills_dir}/{folder_name}`.
pub async fn install_from_zip_bytes(
    zip_bytes: Vec<u8>,
    skills_dir: PathBuf,
    strategy: ConflictStrategy,
) -> anyhow::Result<ZipInstallResult> {
    tokio::task::spawn_blocking(move || install_zip_sync(&zip_bytes, &skills_dir, strategy)).await?
}

/// Detect which top-level folders are present in a zip and return conflicts.
pub fn detect_conflicts(zip_bytes: &[u8], skills_dir: &Path) -> anyhow::Result<Vec<ZipConflict>> {
    let reader = Cursor::new(zip_bytes);
    let archive = ZipArchive::new(reader)?;
    crate::archive::recover_before_inspection(skills_dir)?;
    let mut conflicts = Vec::new();
    for skill in archive_skills(&archive)? {
        let target = skills_dir.join(&skill.name);
        if target.exists() {
            conflicts.push(ZipConflict {
                name: skill.name,
                existing_path: target,
            });
        }
    }
    Ok(conflicts)
}

fn install_zip_sync(
    zip_bytes: &[u8],
    skills_dir: &Path,
    strategy: ConflictStrategy,
) -> anyhow::Result<ZipInstallResult> {
    std::fs::create_dir_all(skills_dir)?;

    let reader = Cursor::new(zip_bytes);
    let mut archive = ZipArchive::new(reader)?;
    let skills = archive_skills(&archive)?;
    let mut result = ZipInstallResult {
        installed: Vec::new(),
        skipped: Vec::new(),
        errors: Vec::new(),
    };
    for skill in skills {
        let target = skills_dir.join(&skill.name);
        let outcome = replace_from_archive(
            skills_dir,
            &target,
            strategy == ConflictStrategy::Skip,
            |stage| {
                for (index, relative) in &skill.entries {
                    extract_entry(&mut archive, *index, stage, relative)?;
                }
                Ok(())
            },
        );
        match outcome {
            Ok(true) => {
                info!(name = %skill.name, path = %target.display(), "installed skill from zip");
                result.installed.push(skill.name);
            }
            Ok(false) => result.skipped.push(skill.name),
            Err(err) => result.errors.push((skill.name, format!("{err:#}"))),
        }
    }
    Ok(result)
}

struct ArchiveSkill {
    name: String,
    entries: Vec<(usize, String)>,
}

fn archive_skills(archive: &ZipArchive<Cursor<&[u8]>>) -> anyhow::Result<Vec<ArchiveSkill>> {
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let name = archive
            .name_for_index(index)
            .ok_or_else(|| anyhow::anyhow!("missing ZIP entry {index}"))??;
        let path = normalized_entry_name(name.as_ref())?;
        if path.contains('/') {
            entries.push((index, path));
        }
    }
    let wrapped = entries.iter().all(|(_, path)| {
        path.split('/')
            .next()
            .is_some_and(|root| root.eq_ignore_ascii_case("skills"))
    });
    let mut groups = Vec::<ArchiveSkill>::new();
    let mut indices = std::collections::HashMap::new();
    for (index, path) in entries {
        let path = if wrapped {
            path.split_once('/').map_or("", |(_, rest)| rest)
        } else {
            &path
        };
        let Some((skill, relative)) = path.split_once('/') else {
            continue;
        };
        crate::archive::check_skill_root_name(skill)?;
        let group = *indices.entry(skill.to_owned()).or_insert_with(|| {
            groups.push(ArchiveSkill {
                name: skill.to_owned(),
                entries: Vec::new(),
            });
            groups.len() - 1
        });
        groups[group].entries.push((index, relative.to_owned()));
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            if name.ends_with('/') {
                writer.add_directory(*name, options).unwrap();
            } else {
                writer.start_file(*name, options).unwrap();
                std::io::Write::write_all(&mut writer, data).unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn wrapped_zip_conflicts_and_partial_write_failures_are_per_skill() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join("one");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("SKILL.md"), "previous version").unwrap();
        let zip = make_test_zip(&[
            ("skills/one/file", b"regular file"),
            ("skills/one/file/nested", b"cannot be written"),
            ("skills/two/SKILL.md", b"new independent skill"),
        ]);
        assert_eq!(detect_conflicts(&zip, home.path()).unwrap()[0].name, "one");
        let result = install_zip_sync(&zip, home.path(), ConflictStrategy::Overwrite).unwrap();
        assert_eq!(result.installed, ["two"]);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].0, "one");
        assert_eq!(
            std::fs::read_to_string(old.join("SKILL.md")).unwrap(),
            "previous version"
        );
        assert!(!old.join("file").exists());
    }

    #[tokio::test]
    async fn install_zip_basic() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().to_path_buf();

        let zip_bytes = make_test_zip(&[
            ("my-skill/", b""),
            ("my-skill/SKILL.md", b"---\nname: my-skill\n---\nHello"),
        ]);

        let result =
            install_from_zip_bytes(zip_bytes, skills_dir.clone(), ConflictStrategy::Overwrite)
                .await
                .unwrap();

        assert_eq!(result.installed, vec!["my-skill"]);
        assert!(skills_dir.join("my-skill/SKILL.md").exists());
    }

    #[test]
    fn parent_paths_are_rejected_before_overwriting_existing_directories() {
        for unsafe_name in [b"../x/SKILL.md", b"..\\x\\SKILL.md"] {
            let tmp = tempfile::tempdir().unwrap();
            let skills = tmp.path().join("skills");
            std::fs::create_dir(&skills).unwrap();
            let sentinel = tmp.path().join("sentinel.txt");
            std::fs::write(&sentinel, b"retained").unwrap();
            let mut archive = make_test_zip(&[("safe/SKILL.md", b"content")]);
            let offsets: Vec<_> = archive
                .windows(unsafe_name.len())
                .enumerate()
                .filter_map(|(index, bytes)| (bytes == b"safe/SKILL.md").then_some(index))
                .collect();
            assert_eq!(
                offsets.len(),
                2,
                "local and central names must both be changed"
            );
            for offset in offsets {
                archive[offset..offset + unsafe_name.len()].copy_from_slice(unsafe_name);
            }
            assert!(detect_conflicts(&archive, &skills).is_err());
            assert!(install_zip_sync(&archive, &skills, ConflictStrategy::Overwrite).is_err());
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"retained");
            assert!(skills.is_dir());
        }
    }

    #[test]
    fn ambiguous_windows_names_are_rejected_on_every_platform() {
        for name in [
            ".. /skill/SKILL.md",
            "C:/skill/SKILL.md",
            "skill./SKILL.md",
            "skill/file:stream",
        ] {
            assert!(normalized_entry_name(name).is_err(), "{name}");
        }
        assert_eq!(
            normalized_entry_name("./skill/SKILL.md").unwrap(),
            "skill/SKILL.md"
        );
    }

    #[tokio::test]
    async fn install_zip_skip_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().to_path_buf();
        let custom = skills_dir.join("existing");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(custom.join("SKILL.md"), "old").unwrap();

        let zip_bytes = make_test_zip(&[("existing/", b""), ("existing/SKILL.md", b"new content")]);

        let result = install_from_zip_bytes(zip_bytes, skills_dir.clone(), ConflictStrategy::Skip)
            .await
            .unwrap();

        assert_eq!(result.skipped, vec!["existing"]);
        let content = std::fs::read_to_string(skills_dir.join("existing/SKILL.md")).unwrap();
        assert_eq!(content, "old");
    }
}
