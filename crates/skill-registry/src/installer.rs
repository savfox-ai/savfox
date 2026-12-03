use std::io::Cursor;
use std::path::{Path, PathBuf};

use savfox_http_client::custom_ca::build_reqwest_client_with_custom_ca;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use zip::ZipArchive;

use crate::archive::{extract_entry, normalized_entry_name, replace_from_archive};
use crate::package::{SkillManifest, SkillPackage, SkillSourceType};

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

        let root = self.skills_dir.clone();
        let target = install_path.clone();
        tokio::task::spawn_blocking(move || crate::archive::prepare_skill_parent(&root, &target))
            .await??;

        info!(name = %name, version = %version, "installing skill");

        self.send_progress(
            &progress_tx,
            InstallProgress::Installing { name: name.clone() },
        )
        .await;

        match package.source.source_type {
            SkillSourceType::Registry | SkillSourceType::Http => {
                self.install_from_url(package, &install_path, progress_tx)
                    .await
            }
            SkillSourceType::Git => self.install_from_git(package, &install_path).await,
            SkillSourceType::Local => self.install_from_local(package, &install_path).await,
            SkillSourceType::Embedded => self.install_embedded(package, &install_path).await,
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

            self.send_progress(
                &progress_tx,
                InstallProgress::Downloading {
                    bytes_downloaded: downloaded,
                    total_bytes,
                },
            )
            .await;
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
        let install_path = install_path.to_path_buf();
        let package_name = package.manifest.name.clone();
        let package_version = package.manifest.version.to_string();
        let skills_dir = self.skills_dir.clone();
        let manifest = package.manifest.clone();
        let result = tokio::task::spawn_blocking(move || {
            let outcome = replace_from_archive(&skills_dir, &install_path, false, |stage| {
                let mut archive = ZipArchive::new(Cursor::new(&zip_bytes))?;
                anyhow::ensure!(!archive.is_empty(), "empty skill archive");
                for index in 0..archive.len() {
                    let name = archive
                        .name_for_index(index)
                        .ok_or_else(|| anyhow::anyhow!("missing ZIP entry {index}"))??;
                    let relative = normalized_entry_name(name.as_ref())?;
                    extract_entry(&mut archive, index, stage, &relative)?;
                }
                std::fs::write(
                    stage.join(".savfox-manifest.json"),
                    serde_json::to_vec_pretty(&manifest)?,
                )?;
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
            self.send_progress(
                &progress_tx,
                InstallProgress::Completed {
                    path: result.install_path.clone(),
                },
            )
            .await;
        }

        Ok(result)
    }

    async fn install_from_git(
        &self,
        package: &SkillPackage,
        install_path: &Path,
    ) -> anyhow::Result<InstallResult> {
        let url = package
            .source
            .url
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("package has no git URL"))?
            .clone();
        let install_path = install_path.to_path_buf();
        let package_name = package.manifest.name.clone();
        let package_version = package.manifest.version.to_string();
        let manifest = package.manifest.clone();

        // Determine if we need a sparse checkout (subdir is set and meaningful).
        let subdir = package
            .source
            .subdir
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && *s != "." && *s != "./");
        let subdir_owned = subdir.map(|s| s.to_owned());

        let result = tokio::task::spawn_blocking(move || {
            if install_path.exists()
                && let Err(err) = std::fs::remove_dir_all(&install_path)
            {
                return InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(format!("failed to remove existing dir: {err}")),
                };
            }

            let clone_result = if let Some(ref subdir) = subdir_owned {
                // Sparse checkout: only materialise the target sub-directory.
                git_sparse_clone(&url, &install_path, subdir)
            } else {
                // Full shallow clone.
                git_shallow_clone(&url, &install_path)
            };

            match clone_result {
                Ok(()) => {
                    let manifest_path = install_path.join(".savfox-manifest.json");
                    if let Ok(json) = serde_json::to_string_pretty(&manifest) {
                        let _ = std::fs::write(&manifest_path, json);
                    }
                    InstallResult {
                        success: true,
                        name: package_name,
                        version: package_version,
                        install_path,
                        error: None,
                    }
                }
                Err(err) => InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(err),
                },
            }
        })
        .await?;

        Ok(result)
    }

    async fn install_from_local(
        &self,
        package: &SkillPackage,
        install_path: &Path,
    ) -> anyhow::Result<InstallResult> {
        let source_path = package
            .source
            .path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("package has no local path"))?
            .clone();
        let install_path = install_path.to_path_buf();
        let package_name = package.manifest.name.clone();
        let package_version = package.manifest.version.to_string();
        let manifest = package.manifest.clone();

        let result = tokio::task::spawn_blocking(move || {
            if install_path.exists()
                && let Err(err) = std::fs::remove_dir_all(&install_path)
            {
                return InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(format!("failed to remove existing dir: {err}")),
                };
            }

            if let Err(err) = fs_extra::dir::copy(
                &source_path,
                &install_path,
                &fs_extra::dir::CopyOptions::new(),
            ) {
                return InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(format!("failed to copy directory: {err}")),
                };
            }

            let manifest_path = install_path.join(".savfox-manifest.json");
            if let Ok(json) = serde_json::to_string_pretty(&manifest) {
                let _ = std::fs::write(&manifest_path, json);
            }

            InstallResult {
                success: true,
                name: package_name,
                version: package_version,
                install_path,
                error: None,
            }
        })
        .await?;

        Ok(result)
    }

    async fn install_embedded(
        &self,
        package: &SkillPackage,
        install_path: &Path,
    ) -> anyhow::Result<InstallResult> {
        let skill_md = package.manifest.to_skill_md();
        let install_path = install_path.to_path_buf();
        let package_name = package.manifest.name.clone();
        let package_version = package.manifest.version.to_string();
        let manifest = package.manifest.clone();

        let result = tokio::task::spawn_blocking(move || {
            if install_path.exists()
                && let Err(err) = std::fs::remove_dir_all(&install_path)
            {
                return InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(format!("failed to remove existing dir: {err}")),
                };
            }
            if let Err(err) = std::fs::create_dir_all(&install_path) {
                return InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(format!("failed to create dir: {err}")),
                };
            }

            let skill_file = install_path.join("SKILL.md");
            if let Err(err) = std::fs::write(&skill_file, &skill_md) {
                return InstallResult {
                    success: false,
                    name: package_name,
                    version: package_version,
                    install_path,
                    error: Some(format!("failed to write SKILL.md: {err}")),
                };
            }

            let manifest_path = install_path.join(".savfox-manifest.json");
            if let Ok(json) = serde_json::to_string_pretty(&manifest) {
                let _ = std::fs::write(&manifest_path, json);
            }

            InstallResult {
                success: true,
                name: package_name,
                version: package_version,
                install_path,
                error: None,
            }
        })
        .await?;

        Ok(result)
    }

    pub async fn uninstall(&self, name: &str) -> anyhow::Result<bool> {
        let install_path = self.skills_dir.join(name);
        let name = name.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            if install_path.exists() {
                match std::fs::remove_dir_all(&install_path) {
                    Ok(()) => {
                        info!(name = %name, "skill uninstalled");
                        true
                    }
                    Err(_) => false,
                }
            } else {
                false
            }
        })
        .await?;
        Ok(result)
    }

    pub async fn is_installed(&self, name: &str) -> bool {
        let path = self.skills_dir.join(name);
        path.join("SKILL.md").exists() || path.join(".savfox-manifest.json").exists()
    }

    pub async fn list_installed(&self) -> anyhow::Result<Vec<(String, String)>> {
        let skills_dir = self.skills_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut installed = Vec::new();
            if !skills_dir.exists() {
                return Ok(installed);
            }

            let entries = match std::fs::read_dir(&skills_dir) {
                Ok(e) => e,
                Err(_) => return Ok(installed),
            };

            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let manifest_path = path.join(".savfox-manifest.json");
                    if manifest_path.exists()
                        && let Ok(content) = std::fs::read_to_string(&manifest_path)
                        && let Ok(manifest) = serde_json::from_str::<SkillManifest>(&content)
                    {
                        installed.push((manifest.name, manifest.version.to_string()));
                        continue;
                    }
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                        .to_owned();
                    installed.push((name, "unknown".to_owned()));
                }
            }

            Ok(installed)
        })
        .await?
    }

    async fn send_progress(
        &self,
        tx: &Option<tokio::sync::mpsc::Sender<InstallProgress>>,
        progress: InstallProgress,
    ) {
        if let Some(tx) = tx {
            let _ = tx.send(progress).await;
        }
    }
}

// ── Git clone helpers ────────────────────────────────────────────────────────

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
    crate::archive::check_skill_root_name(name.split('/').next().unwrap_or_default())?;
    for component in name.split('/') {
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
        zip.write_all(b"complete").unwrap();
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
            "complete"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(target.join(".savfox-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["description"], "example skill");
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
