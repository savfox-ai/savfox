use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::config::RegistryConfig;
use crate::git_registry::{GitRegistry, RegistrySearchResult};
use crate::installer::{InstallProgress, InstallResult, SkillInstaller};
use crate::package::{SkillPackage, SkillSource, SkillSourceType};

#[derive(Debug)]
pub struct SkillRegistry {
    skills_dir: PathBuf,
    git_registry: GitRegistry,
    installer: SkillInstaller,
}

impl SkillRegistry {
    #[must_use]
    pub fn new(savfox_home: &Path) -> Self {
        Self::with_config(savfox_home, RegistryConfig::default())
    }

    #[must_use]
    pub fn with_config(savfox_home: &Path, config: RegistryConfig) -> Self {
        let skills_dir = savfox_home.join("skills");
        Self {
            skills_dir: skills_dir.clone(),
            git_registry: GitRegistry::new(savfox_home.to_path_buf(), config),
            installer: SkillInstaller::new(skills_dir),
        }
    }

    /// Sync the git registry (pull latest changes).
    pub async fn sync_registry(&self) -> anyhow::Result<()> {
        self.git_registry.sync().await
    }

    /// Search for skills in the git registry.
    pub async fn search(&self, query: &str) -> anyhow::Result<Vec<SkillPackage>> {
        let results = self.git_registry.search(query).await?;
        let installed: HashMap<_, _> = self
            .list_installed()
            .await?
            .into_iter()
            .map(|pkg| (pkg.manifest.name.clone(), pkg))
            .collect();

        let packages = results
            .into_iter()
            .map(|r| {
                let mut pkg = search_result_to_package(&r);
                if let Some(installed_pkg) = installed.get(&pkg.manifest.name) {
                    pkg.installed = true;
                    pkg.installed_version = installed_pkg.installed_version.clone();
                    pkg.install_path = installed_pkg.install_path.clone();
                }
                pkg
            })
            .collect();

        Ok(packages)
    }

    /// List all available skills from the git registry.
    pub async fn list_available(&self, _force_refresh: bool) -> anyhow::Result<Vec<SkillPackage>> {
        // Search with empty query returns all skills.
        self.search("").await
    }

    pub async fn list_installed(&self) -> anyhow::Result<Vec<SkillPackage>> {
        self.installer.list_installed().await
    }

    pub async fn install(
        &self,
        package: &SkillPackage,
        progress_tx: Option<tokio::sync::mpsc::Sender<InstallProgress>>,
    ) -> anyhow::Result<InstallResult> {
        self.installer.install(package, progress_tx).await
    }

    pub async fn uninstall(&self, name: &str) -> anyhow::Result<bool> {
        self.installer.uninstall(name).await
    }

    pub async fn is_installed(&self, name: &str) -> bool {
        self.installer.is_installed(name).await
    }

    pub fn skills_dir(&self) -> &Path {
        &self.skills_dir
    }
}

/// Convert a git registry search result into a `SkillPackage`.
fn search_result_to_package(result: &RegistrySearchResult) -> SkillPackage {
    let entry = &result.entry;
    let version = entry
        .version
        .as_deref()
        .and_then(|v| semver::Version::parse(v).ok())
        .unwrap_or(semver::Version::new(0, 0, 0));

    SkillPackage {
        manifest: crate::package::SkillManifest {
            name: entry.name.clone(),
            version,
            description: entry
                .description
                .clone()
                .or_else(|| entry.summary.clone())
                .unwrap_or_default(),
            short_description: entry.summary.clone(),
            author: entry.author.clone(),
            keywords: entry.keywords.clone(),
            categories: entry.categories.clone(),
            repository: entry.git.clone(),
            ..Default::default()
        },
        source: SkillSource {
            source_type: SkillSourceType::Registry,
            url: entry.git.clone(),
            path: None,
            registry: Some(format!("{}/{}", result.realm, result.flock)),
            checksum: None,
            subdir: None,
        },
        installed: false,
        installed_version: None,
        install_path: None,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn registry_creation() {
        let tmp = TempDir::new().unwrap();
        let skills_dir = tmp.path().join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();
        let registry = SkillRegistry::new(tmp.path());
        assert!(registry.skills_dir().exists());
    }
}
