use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use savfox_http_client::custom_ca::build_reqwest_client_with_custom_ca;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use zip::ZipArchive;

use crate::archive::{extract_entry, normalized_entry_name, publish_skill};
use crate::package::{SkillManifest, SkillPackage, SkillSource, SkillSourceType};

#[derive(Debug, Clone)]
pub enum InstallProgress {
    Downloading {
        bytes_downloaded: u64,
        total_bytes: u64,
    },
    Extracting {
        files_extracted: usize,
        total_files: usize,
    },
    Installing {
        name: String,
    },
    Completed {
        path: PathBuf,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct InstallResult {
    pub success: bool,
    pub name: String,
    pub version: String,
    pub install_path: PathBuf,
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct SkillInstaller {
    skills_dir: PathBuf,
    http_client: reqwest::Client,
}

impl SkillInstaller {
    #[must_use]
    pub fn new(skills_dir: PathBuf) -> Self {
        let builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .user_agent(format!(
                "savfox-skill-registry/{}",
                env!("CARGO_PKG_VERSION")
            ));
        let http_client = build_reqwest_client_with_custom_ca(builder).unwrap_or_else(|err| {
            warn!("failed to build skill registry HTTP client: {err}");
            reqwest::Client::new()
        });

        Self {
            skills_dir,
            http_client,
        }
    }

    /// Returns the install path for a package.
    ///
    /// The name may contain forward-slash path separators (e.g.
    /// `github.com/org/repo`) which `PathBuf::join` resolves into nested
    /// directories. The name comes from an untrusted registry manifest, so we
    /// validate every component to ensure the result cannot escape
    /// `skills_dir` (which would otherwise allow `remove_dir_all` / writes on
    /// arbitrary paths via `..` or an absolute name).
    fn install_path_for(&self, package: &SkillPackage) -> anyhow::Result<PathBuf> {
        let name = &package.manifest.name;
        validate_skill_name(name)?;
        let path = self.skills_dir.join(name);
        // Defense in depth: confirm the joined path still starts with the base.
        if !path.starts_with(&self.skills_dir) {
            anyhow::bail!("skill name escapes the skills directory: {name}");
        }
        Ok(path)
    }

    pub async fn install(
        &self,
        package: &SkillPackage,
        progress_tx: Option<tokio::sync::mpsc::Sender<InstallProgress>>,
    ) -> anyhow::Result<InstallResult> {
        let name = &package.manifest.name;
        let version = package.manifest.version.to_string();
        let install_path = self.install_path_for(package)?;

        info!(name = %name, version = %version, "installing skill");

        Self::send_progress(
            &progress_tx,
            InstallProgress::Installing { name: name.clone() },
        );

        match package.source.source_type {
            SkillSourceType::Registry | SkillSourceType::Http => {
                self.install_from_url(package, &install_path, progress_tx)
                    .await
            }
            SkillSourceType::Git => {
                let url = package
                    .source
                    .url
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("package has no git URL"))?;
                let subdir = package.source.subdir.clone();
                self.publish(package, &install_path, progress_tx, move |stage| {
                    let path = subdir
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !matches!(*s, "" | "." | "./"));
                    match path {
                        Some(path) => git_sparse_clone(&url, stage, path),
                        None => git_shallow_clone(&url, stage),
                    }
                    .map_err(anyhow::Error::msg)
                })
                .await
            }
            SkillSourceType::Local => {
                let source = package
                    .source
                    .path
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("package has no local path"))?;
                self.publish(package, &install_path, progress_tx, move |stage| {
                    let source = source.canonicalize()?;
                    anyhow::ensure!(
                        !stage.starts_with(&source),
                        "source contains the staging directory"
                    );
                    let mut options = fs_extra::dir::CopyOptions::new();
                    options.content_only = true;
                    fs_extra::dir::copy(source, stage, &options)?;
                    Ok(())
                })
                .await
            }
            SkillSourceType::Embedded => {
                let content = package.manifest.to_skill_md();
                self.publish(package, &install_path, progress_tx, move |stage| {
                    fs::write(stage.join("SKILL.md"), content)?;
                    Ok(())
                })
                .await
            }
        }
    }

    async fn install_from_url(
        &self,
        package: &SkillPackage,
        install_path: &Path,
        progress_tx: Option<tokio::sync::mpsc::Sender<InstallProgress>>,
    ) -> anyhow::Result<InstallResult> {
        let url = package
            .source
            .url
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("package has no download URL"))?;

        let response = self.http_client.get(url).send().await?.error_for_status()?;
        let total_bytes = response.content_length().unwrap_or(0);
        let mut downloaded: u64 = 0;

        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        use futures_util::StreamExt;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            bytes.extend_from_slice(&chunk);
            downloaded += chunk.len() as u64;

            Self::send_progress(
                &progress_tx,
                InstallProgress::Downloading {
                    bytes_downloaded: downloaded,
                    total_bytes,
                },
            );
        }

        if let Some(expected) = &package.source.checksum {
            let actual = Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            if actual != *expected {
                return Ok(InstallResult {
                    success: false,
                    name: package.manifest.name.clone(),
                    version: package.manifest.version.to_string(),
                    install_path: install_path.to_path_buf(),
                    error: Some(format!(
                        "checksum mismatch: expected {expected}, got {actual}"
                    )),
                });
            }
        }

        self.extract_and_install(bytes, package, install_path, progress_tx)
            .await
    }

    async fn extract_and_install(
        &self,
        zip_bytes: Vec<u8>,
        package: &SkillPackage,
        install_path: &Path,
        progress_tx: Option<tokio::sync::mpsc::Sender<InstallProgress>>,
    ) -> anyhow::Result<InstallResult> {
        self.publish(package, install_path, progress_tx, move |stage| {
            let mut archive = ZipArchive::new(Cursor::new(&zip_bytes))?;
            anyhow::ensure!(!archive.is_empty(), "empty skill archive");
            for index in 0..archive.len() {
                let name = archive
                    .name_for_index(index)
                    .ok_or_else(|| anyhow::anyhow!("missing ZIP entry {index}"))??;
                let relative = normalized_entry_name(name.as_ref())?;
                extract_entry(&mut archive, index, stage, &relative)?;
            }
            Ok(())
        })
        .await
    }

    async fn publish(
        &self,
        package: &SkillPackage,
        install_path: &Path,
        progress_tx: Option<tokio::sync::mpsc::Sender<InstallProgress>>,
        prepare: impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static,
    ) -> anyhow::Result<InstallResult> {
        let install_path = install_path.to_path_buf();
        let package_name = package.manifest.name.clone();
        let package_version = package.manifest.version.to_string();
        let skills_dir = self.skills_dir.clone();
        let manifest = package.manifest.clone();
        let result = tokio::task::spawn_blocking(move || {
            let outcome = publish_skill(&skills_dir, &install_path, false, |stage| {
                prepare(stage)?;
                validate_skills(stage)?;
                // Never follow a manifest link supplied by the source.
                let path = stage.join(".savfox-manifest.json");
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
                fs::write(path, serde_json::to_vec_pretty(&manifest)?)?;
                Ok(())
            });
            InstallResult {
                success: outcome.is_ok(),
                name: package_name,
                version: package_version,
                install_path,
                error: outcome.err().map(|err| format!("{err:#}")),
            }
        })
        .await?;

        if result.success {
            Self::send_progress(
                &progress_tx,
                InstallProgress::Completed {
                    path: result.install_path.clone(),
                },
            );
        }

        Ok(result)
    }

    pub async fn uninstall(&self, name: &str) -> anyhow::Result<bool> {
        validate_skill_name(name)?;
        let root = self.skills_dir.clone();
        let install_path = root.join(name);
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            if !root.exists() {
                return Ok(false);
            }
            let _lock = crate::archive::lock_and_recover(&root)?;
            // A namespace left by a nested install is not itself a package.
            if !is_installation(&root, &install_path) {
                return Ok(false);
            }
            match fs::remove_dir_all(&install_path) {
                Ok(()) => {
                    info!(name = %name, "skill uninstalled");
                    Ok(true)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err.into()),
            }
        })
        .await?
    }

    pub async fn is_installed(&self, name: &str) -> bool {
        if validate_skill_name(name).is_err() {
            return false;
        }
        let root = self.skills_dir.clone();
        let path = root.join(name);
        tokio::task::spawn_blocking(move || {
            let Ok(_lock) = crate::archive::lock_and_recover(&root) else {
                return false;
            };
            is_installation(&root, &path)
        })
        .await
        .unwrap_or(false)
    }

    pub async fn list_installed(&self) -> anyhow::Result<Vec<SkillPackage>> {
        let skills_dir = self.skills_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut installed = Vec::new();
            if !skills_dir.exists() {
                return Ok(installed);
            }

            let _lock = crate::archive::lock_and_recover(&skills_dir)?;
            let mut dirs = vec![(skills_dir.clone(), String::new(), false)];
            while let Some((dir, prefix, bundled)) = dirs.pop() {
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    if !entry.file_type()?.is_dir() {
                        continue;
                    }
                    let Ok(part) = entry.file_name().into_string() else {
                        continue;
                    };
                    let name = if prefix.is_empty() {
                        part
                    } else {
                        format!("{prefix}/{part}")
                    };
                    if validate_skill_name(&name).is_err() {
                        continue;
                    }
                    let path = entry.path();
                    let marker = path.join(".savfox-manifest.json");
                    let registered = regular_file(&marker);
                    let manifest = if registered {
                        read_matching_manifest(&marker, &name)
                    } else if !bundled && regular_file(&path.join("SKILL.md")) {
                        Some(SkillManifest {
                            name: name.clone(),
                            ..Default::default()
                        })
                    } else {
                        None
                    };
                    if let Some(manifest) = manifest {
                        installed.push(SkillPackage {
                            installed_version: registered.then(|| manifest.version.clone()),
                            manifest,
                            source: SkillSource {
                                source_type: SkillSourceType::Local,
                                url: None,
                                path: Some(path.clone()),
                                registry: None,
                                checksum: None,
                                subdir: None,
                            },
                            installed: true,
                            install_path: Some(path.clone()),
                        });
                    }
                    // A repository can contain many bundled SKILL.md files. Only
                    // independently published children have their own manifest.
                    let bundle = bundled || registered || regular_file(&path.join("SKILL.md"));
                    dirs.push((path, name, bundle));
                }
            }
            installed.sort_unstable_by(|a, b| a.manifest.name.cmp(&b.manifest.name));
            Ok(installed)
        })
        .await?
    }

    // Progress is advisory. A slow UI must not delay the actual result.
    fn send_progress(
        tx: &Option<tokio::sync::mpsc::Sender<InstallProgress>>,
        progress: InstallProgress,
    ) {
        if let Some(tx) = tx {
            let _ = tx.try_send(progress);
        }
    }
}

fn read_matching_manifest(path: &Path, name: &str) -> Option<SkillManifest> {
    match fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SkillManifest>(&bytes).ok())
    {
        Some(manifest) if manifest.name == name => Some(manifest),
        _ => {
            warn!(
                skill = name,
                "skipping unreadable, invalid or misplaced skill manifest"
            );
            None
        }
    }
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

// Match list_installed even for direct queries. Never descend through a
// directory link or treat a bundled SKILL.md as its own installation.
fn is_installation(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_owned();
    let mut bundled = false;
    for part in relative {
        current.push(part);
        if !fs::symlink_metadata(&current).is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
        let managed = regular_file(&current.join(".savfox-manifest.json"));
        if current == path {
            if managed {
                let name = relative.to_string_lossy().replace('\\', "/");
                return read_matching_manifest(&current.join(".savfox-manifest.json"), &name)
                    .is_some();
            }
            return !bundled && regular_file(&current.join("SKILL.md"));
        }
        bundled |= managed || regular_file(&current.join("SKILL.md"));
    }
    false
}

// ── Git clone helpers ────────────────────────────────────────────────────────

/// A repository may contain several skills below the checkout root.
fn validate_skills(root: &Path) -> anyhow::Result<()> {
    let mut found = false;
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() && entry.file_name() == "SKILL.md" {
                let manifest = crate::manifest::load_skill_manifest(&entry.path())?;
                anyhow::ensure!(
                    !manifest.name.trim().is_empty() && !manifest.description.trim().is_empty(),
                    "skill name and description are required"
                );
                found = true;
            }
            if kind.is_dir() && entry.file_name() != ".git" {
                dirs.push(entry.path());
            }
        }
    }
    anyhow::ensure!(found, "missing SKILL.md in skill package");
    Ok(())
}

/// Validate a skill name (from an untrusted registry manifest) used to build
/// the on-disk install path. Forward slash is the only legitimate logical
/// separator (`github.com/org/repo`); a backslash, drive-letter colon, leading
/// slash, NUL, or any `.`/`..`/empty component is rejected so the joined path
/// cannot escape the skills directory (which would otherwise allow
/// `remove_dir_all` / writes on arbitrary paths).
fn validate_skill_name(name: &str) -> anyhow::Result<()> {
    if name.trim().is_empty() {
        anyhow::bail!("skill name is empty");
    }
    if name.starts_with('/') || name.contains('\\') || name.contains(':') || name.contains('\0') {
        anyhow::bail!("skill name contains an unsafe path component: {name}");
    }
    // The old registry checkout is not a collection of installed packages.
    anyhow::ensure!(
        !name
            .split('/')
            .next()
            .is_some_and(|root| root.eq_ignore_ascii_case("registry")),
        "reserved registry checkout: {name}"
    );
    for component in name.split('/') {
        crate::archive::check_skill_root_name(component)?;
        anyhow::ensure!(
            !component.eq_ignore_ascii_case(".git") && !component.eq_ignore_ascii_case(".system"),
            "reserved skill directory: {component}"
        );
        if component.is_empty() || component == "." || component == ".." {
            anyhow::bail!("skill name contains an unsafe path component: {name}");
        }
    }
    normalized_entry_name(name)?;
    Ok(())
}

/// Reject git remote URLs that could be abused to execute commands or read
/// local files. Only plain HTTP(S) remotes are permitted; transports such as
/// `ext::`, `file://`, `ssh://`, and option-looking values (`--upload-pack=…`)
/// are refused before the value ever reaches `git`.
fn validate_git_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("git URL is empty".to_owned());
    }
    if trimmed.starts_with('-') {
        return Err(format!("git URL must not start with '-': {trimmed}"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err(format!(
            "unsupported git URL scheme (only http/https allowed): {trimmed}"
        ));
    }
    Ok(())
}

/// Shallow clone a repository (single branch, depth 1).
fn git_shallow_clone(url: &str, dest: &Path) -> Result<(), String> {
    validate_git_url(url)?;
    let output = std::process::Command::new("git")
        .args([
            "clone",
            "--depth",
            "1",
            "--single-branch",
            "--",
            url,
            &dest.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}

/// Shallow-clone a repository with sparse checkout so only `subdir` is
/// materialised on disk.
///
/// Steps:
/// 1. `git clone --depth 1 --single-branch --filter=blob:none --sparse <url> <dest>`
/// 2. `git sparse-checkout set <subdir>`   (inside the clone)
fn git_sparse_clone(url: &str, dest: &Path, subdir: &str) -> Result<(), String> {
    validate_git_url(url)?;
    if subdir.starts_with('-') {
        return Err(format!(
            "sparse-checkout subdir must not start with '-': {subdir}"
        ));
    }
    // Step 1 — clone with sparse checkout enabled and blobs filtered out.
    let output = std::process::Command::new("git")
        .args([
            "clone",
            "--depth",
            "1",
            "--single-branch",
            "--filter=blob:none",
            "--sparse",
            "--",
            url,
            &dest.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }

    // Step 2 — narrow the checkout to only the requested sub-directory. The
    // `--` terminator keeps a `subdir` that looks like a flag from being parsed
    // as one.
    let output = std::process::Command::new("git")
        .args(["sparse-checkout", "set", "--", subdir])
        .current_dir(dest)
        .output()
        .map_err(|e| format!("failed to run git sparse-checkout: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "git sparse-checkout set failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(())
}

#[cfg(test)]
mod validation_tests {
    use super::{validate_git_url, validate_skill_name};

    #[tokio::test]
    async fn registry_zip_keeps_old_content_and_metadata_until_install_succeeds() {
        use std::io::{Cursor, Write};

        use super::{SkillInstaller, SkillPackage};

        let home = tempfile::tempdir().unwrap();
        let installer = SkillInstaller::new(home.path().to_owned());
        let package: SkillPackage = serde_json::from_value(serde_json::json!({
            "manifest": {"name":"demo", "version":"1.2.0", "description":"example skill"},
            "source": {"type":"http"}, "installed": false
        }))
        .unwrap();
        let target = home.path().join("demo");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("old"), "original").unwrap();
        let failed = installer
            .extract_and_install(Vec::new(), &package, &target, None)
            .await
            .unwrap();
        assert!(!failed.success);
        assert_eq!(
            std::fs::read_to_string(target.join("old")).unwrap(),
            "original"
        );

        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("SKILL.md", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"---\nname: demo\ndescription: example\n---\ncomplete")
            .unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        assert!(
            installer
                .extract_and_install(bytes, &package, &target, None)
                .await
                .unwrap()
                .success
        );
        assert!(!target.join("old").exists());
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "---\nname: demo\ndescription: example\n---\ncomplete"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(target.join(".savfox-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["description"], "example skill");
    }

    fn package(source: serde_json::Value) -> super::SkillPackage {
        serde_json::from_value(serde_json::json!({
            "manifest": {"name":"demo", "version":"1.2.0", "description":"example skill"},
            "source": source, "installed": false
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_full_progress_queue_does_not_block_publication() {
        let home = tempfile::tempdir().unwrap();
        let installer = super::SkillInstaller::new(home.path().join("skills"));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let embedded = package(serde_json::json!({"type":"embedded"}));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            installer.install(&embedded, Some(tx)),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.success);
        let invalid = home.path().join("invalid-header");
        std::fs::create_dir(&invalid).unwrap();
        std::fs::write(invalid.join("SKILL.md"), "missing frontmatter").unwrap();
        let candidate = package(serde_json::json!({"type":"local","path":invalid}));
        let failed = installer.install(&candidate, None).await.unwrap();
        assert!(!failed.success);
        assert!(crate::load_skill_manifest(&result.install_path.join("SKILL.md")).is_ok());
    }

    #[tokio::test]
    async fn failed_sources_leave_the_previous_skill_and_manifest_intact() {
        let home = tempfile::tempdir().unwrap();
        let installer = super::SkillInstaller::new(home.path().join("skills"));
        let initial = installer
            .install(&package(serde_json::json!({"type":"embedded"})), None)
            .await
            .unwrap();
        assert!(initial.success);
        let target = initial.install_path;
        let entry = target.join("SKILL.md");
        let manifest = target.join(".savfox-manifest.json");
        let old = (
            std::fs::read(&entry).unwrap(),
            std::fs::read(&manifest).unwrap(),
        );
        let invalid = home.path().join("invalid");
        std::fs::create_dir(&invalid).unwrap();
        for source in [
            serde_json::json!({"type":"git", "url":"invalid"}),
            serde_json::json!({"type":"local", "path":home.path().join("missing")}),
            serde_json::json!({"type":"local", "path":invalid}),
        ] {
            let result = installer.install(&package(source), None).await.unwrap();
            assert!(!result.success);
            assert_eq!(std::fs::read(&entry).unwrap(), old.0);
            assert_eq!(std::fs::read(&manifest).unwrap(), old.1);
        }

        std::fs::write(
            invalid.join("SKILL.md"),
            "---\nname: demo\ndescription: candidate\n---",
        )
        .unwrap();
        std::fs::create_dir(invalid.join(".savfox-manifest.json")).unwrap();
        let result = installer
            .install(
                &package(serde_json::json!({"type":"local","path":invalid})),
                None,
            )
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(std::fs::read(&entry).unwrap(), old.0);
        assert_eq!(std::fs::read(&manifest).unwrap(), old.1);
    }

    #[tokio::test]
    async fn local_and_embedded_replacements_publish_only_complete_trees() {
        let home = tempfile::tempdir().unwrap();
        let installer = super::SkillInstaller::new(home.path().join("skills"));
        let local = home.path().join("source");
        std::fs::create_dir_all(local.join("nested")).unwrap();
        std::fs::write(
            local.join("nested/SKILL.md"),
            "---\nname: nested\ndescription: example\n---\nnested skill",
        )
        .unwrap();
        std::fs::write(local.join(".savfox-manifest.json"), "stale manifest").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let result = installer
            .install(
                &package(serde_json::json!({"type":"local", "path":local})),
                Some(tx),
            )
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        let target = result.install_path;
        assert_eq!(
            std::fs::read_to_string(target.join("nested/SKILL.md")).unwrap(),
            "---\nname: nested\ndescription: example\n---\nnested skill"
        );
        assert!(matches!(
            rx.recv().await,
            Some(super::InstallProgress::Installing { .. })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(super::InstallProgress::Completed { .. })
        ));
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(target.join(".savfox-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["name"], "demo");
        let result = installer
            .install(&package(serde_json::json!({"type":"embedded"})), None)
            .await
            .unwrap();
        assert!(result.success);
        assert!(target.join("SKILL.md").is_file());
        assert!(!target.join("nested").exists());
    }

    #[tokio::test]
    async fn nested_packages_round_trip_without_listing_namespaces_or_bundled_skills() {
        let home = tempfile::tempdir().unwrap();
        let installer = super::SkillInstaller::new(home.path().to_owned());
        let mut pkg = package(serde_json::json!({"type":"embedded"}));
        let name = "github.com/org/repo";
        pkg.manifest.name = name.into();
        let installed = installer.install(&pkg, None).await.unwrap();
        assert!(installed.success, "{:?}", installed.error);
        for folder in [
            "github.com/org/repo/bundled",
            "github.com/.savfox-install-123/new",
            ".system/builtin",
            "github.com/.git/test",
            "local",
        ] {
            let dir = home.path().join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "fixture").unwrap();
        }
        let bundled = "github.com/org/repo/bundled";
        assert!(!installer.is_installed(bundled).await);
        assert!(!installer.uninstall(bundled).await.unwrap());
        assert!(home.path().join(bundled).join("SKILL.md").exists());
        assert!(!installer.uninstall("github.com").await.unwrap());
        assert!(installer.is_installed(name).await);
        let packages = installer.list_installed().await.unwrap();
        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].manifest.name, name);
        assert_eq!(
            packages[0].installed_version,
            Some(pkg.manifest.version.clone())
        );
        assert_eq!(packages[1].manifest.name, "local");
        assert_eq!(packages[1].installed_version, None);
        pkg.manifest.version = "2.0.0".parse().unwrap();
        assert!(installer.install(&pkg, None).await.unwrap().success);
        assert_eq!(
            installer.list_installed().await.unwrap()[0]
                .manifest
                .version
                .to_string(),
            "2.0.0"
        );
        assert!(installer.uninstall(name).await.unwrap());
        let packages = installer.list_installed().await.unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].manifest.name, "local");
    }

    #[tokio::test]
    async fn bad_manifests_and_legacy_checkouts_do_not_pollute_inventory() {
        let home = tempfile::tempdir().unwrap();
        let installer = super::SkillInstaller::new(home.path().to_owned());
        for name in [
            "valid",
            "valid/bundled",
            "registry/org/repo",
            "bad",
            "renamed",
        ] {
            let dir = home.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "fixture").unwrap();
        }
        for (name, data) in [
            ("bad", "{"),
            ("renamed", r#"{"name":"old","description":"old"}"#),
        ] {
            std::fs::write(home.path().join(name).join(".savfox-manifest.json"), data).unwrap();
        }
        let packages = installer.list_installed().await.unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].manifest.name, "valid");
        for name in ["bad", "renamed", "valid/bundled", "registry/org/repo"] {
            assert!(!installer.is_installed(name).await);
            assert!(!installer.uninstall(name).await.unwrap_or(false));
            assert!(home.path().join(name).join("SKILL.md").exists());
        }
    }

    #[tokio::test]
    async fn active_staging_trees_are_not_installed_skills() {
        let home = tempfile::tempdir().unwrap();
        let installer = super::SkillInstaller::new(home.path().to_owned());
        let stage = format!("{}candidate", crate::archive::STAGE_PREFIX);
        std::fs::create_dir_all(home.path().join(&stage)).unwrap();
        std::fs::write(home.path().join(&stage).join("SKILL.md"), "partial").unwrap();
        assert!(installer.list_installed().await.unwrap().is_empty());
        assert!(!installer.is_installed(&stage).await);
        assert!(installer.uninstall(&stage).await.is_err());
        assert!(home.path().join(&stage).exists());
    }

    #[test]
    fn skill_name_accepts_normal_and_slashed_names() {
        assert!(validate_skill_name("my-skill").is_ok());
        assert!(validate_skill_name("github.com/org/repo").is_ok());
    }

    #[test]
    fn skill_name_rejects_traversal_and_absolute() {
        for bad in [
            "",
            "   ",
            "../etc/passwd",
            "a/../../b",
            "/abs/path",
            ".",
            "a/./b",
            r"a\b",
            r"C:\Windows",
            "a\0b",
        ] {
            assert!(
                validate_skill_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn git_url_allows_http_https_only() {
        assert!(validate_git_url("https://github.com/org/repo.git").is_ok());
        assert!(validate_git_url("http://example.com/repo").is_ok());
    }

    #[test]
    fn git_url_rejects_dangerous_transports_and_flags() {
        for bad in [
            "ext::sh -c id",
            "file:///etc/passwd",
            "ssh://git@host/repo",
            "git://host/repo",
            "--upload-pack=touch pwned",
            "-oProxyCommand=evil",
            "",
        ] {
            assert!(
                validate_git_url(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }
}
