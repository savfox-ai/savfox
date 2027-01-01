use crate::config_loader::ConfigLayerStack;
use crate::skills::loader::finish_skill_discovery;
use crate::skills::model::SkillError;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Semaphore;

use savfox_utils::absolute_path::AbsolutePathBuf;
use toml::Value as TomlValue;
use tracing::warn;

use crate::config::Config;
use crate::config::types::SkillsConfig;
use crate::config_loader::{CloudRequirementsLoader, LoaderOverrides, load_config_layers_state};
use crate::skills::SkillLoadOutcome;
use crate::skills::loader::{load_skills_from_roots, skill_roots_from_layer_stack_with_agents};
use crate::skills::system::install_system_skills;

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);
static SKILL_WORKERS: Semaphore = Semaphore::const_new(8);

#[derive(Default)]
struct CacheSlot {
    generation: Arc<()>,
    outcome: Option<SkillLoadOutcome>,
}

pub struct SkillsManager {
    savfox_home: PathBuf,
    cache_by_cwd: RwLock<HashMap<PathBuf, CacheSlot>>,
}

impl SkillsManager {
    pub fn new(
        savfox_home: PathBuf,
        registry_config: Option<&savfox_config::types::RegistryConfig>,
    ) -> Self {
        if let Err(err) = install_system_skills(&savfox_home, registry_config) {
            tracing::error!("failed to install system skills: {err}");
        }

        Self {
            savfox_home,
            cache_by_cwd: RwLock::new(HashMap::new()),
        }
    }

    /// Construct a manager without installing the network-backed system skill
    /// registry. Tests supply their own skill roots and must not turn every
    /// temporary Savfox home into a registry clone.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new_for_tests(savfox_home: PathBuf) -> Self {
        Self {
            savfox_home,
            cache_by_cwd: RwLock::new(HashMap::new()),
        }
    }

    /// Load skills for an already-constructed [`Config`], avoiding any additional config-layer
    /// loading. This also seeds the per-cwd cache for subsequent lookups.
    pub fn skills_for_config(&self, config: &Config) -> SkillLoadOutcome {
        let cwd = &config.cwd;
        let generation = match self.begin(cwd, false) {
            Ok(generation) => generation,
            Err(cached) => return cached,
        };
        let roots = skill_roots_from_layer_stack_with_agents(&config.config_layer_stack, cwd);
        let mut outcome = load_skills_from_roots(roots);
        outcome.disabled_paths = disabled_paths_from_stack(&config.config_layer_stack);
        self.publish(cwd, &generation, &outcome);
        outcome
    }

    fn begin(&self, cwd: &Path, reload: bool) -> Result<Arc<()>, SkillLoadOutcome> {
        let mut cache = self
            .cache_by_cwd
            .write()
            .unwrap_or_else(|err| err.into_inner());
        let slot = cache.entry(cwd.to_owned()).or_default();
        if !reload && let Some(hit) = &slot.outcome {
            return Err(hit.clone());
        }
        *slot = CacheSlot::default();
        Ok(slot.generation.clone())
    }

    fn publish(&self, cwd: &Path, generation: &Arc<()>, outcome: &SkillLoadOutcome) {
        let mut cache = self
            .cache_by_cwd
            .write()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(slot) = cache.get_mut(cwd)
            && Arc::ptr_eq(&slot.generation, generation)
        {
            slot.outcome = Some(outcome.clone());
        }
    }

    pub(crate) async fn skills_for_session(&self, config: &Config) -> SkillLoadOutcome {
        self.discover(&config.cwd, false, Some(config.config_layer_stack.clone()))
            .await
    }

    pub async fn skills_for_cwd(&self, cwd: &Path, force_reload: bool) -> SkillLoadOutcome {
        self.discover(cwd, force_reload, None).await
    }

    async fn discover(
        &self,
        cwd: &Path,
        reload: bool,
        stack: Option<ConfigLayerStack>,
    ) -> SkillLoadOutcome {
        let generation = match self.begin(cwd, reload) {
            Ok(generation) => generation,
            Err(cached) => return cached,
        };
        let failure = |message: String| SkillLoadOutcome {
            errors: vec![SkillError {
                path: cwd.to_owned(),
                message,
            }],
            ..Default::default()
        };
        let stack = if let Some(stack) = stack {
            stack
        } else {
            let cwd_abs = match AbsolutePathBuf::try_from(cwd) {
                Ok(path) => path,
                Err(err) => return failure(err.to_string()),
            };
            let cli_overrides: Vec<(String, TomlValue)> = Vec::new();
            match tokio::time::timeout(
                DISCOVERY_TIMEOUT,
                load_config_layers_state(
                    &self.savfox_home,
                    Some(cwd_abs),
                    &cli_overrides,
                    LoaderOverrides::default(),
                    CloudRequirementsLoader::default(),
                ),
            )
            .await
            {
                Ok(Ok(stack)) => stack,
                Ok(Err(err)) => return failure(err.to_string()),
                Err(_) => return failure("Timed out loading skill policy".to_owned()),
            }
        };
        let dir = cwd.to_owned();
        let prepared =
            crate::discovery::bounded(&SKILL_WORKERS, DISCOVERY_TIMEOUT, cwd, move || {
                let disabled = disabled_paths_from_stack(&stack);
                (
                    skill_roots_from_layer_stack_with_agents(&stack, &dir),
                    disabled,
                )
            })
            .await;
        let (roots, disabled_paths) = match prepared {
            Ok(pair) => pair,
            Err(err) => return failure(err.to_string()),
        };
        // Collect in root priority order, even when a lower priority root finishes first.
        let results = futures::future::join_all(roots.into_iter().map(|root| async move {
            let path = root.path.clone();
            crate::discovery::bounded(&SKILL_WORKERS, DISCOVERY_TIMEOUT, &path, move || {
                load_skills_from_roots([root])
            })
            .await
            .map_err(|err| SkillError {
                path,
                message: err.to_string(),
            })
        }))
        .await;
        let (outcome, complete) = merge_roots(results, disabled_paths);
        if complete {
            self.publish(cwd, &generation, &outcome);
        }
        outcome
    }

    pub fn clear_cache(&self) {
        match self.cache_by_cwd.write() {
            Ok(mut cache) => cache.clear(),
            Err(err) => err.into_inner().clear(),
        }
    }
}

fn merge_roots(
    results: Vec<Result<SkillLoadOutcome, SkillError>>,
    disabled_paths: HashSet<PathBuf>,
) -> (SkillLoadOutcome, bool) {
    let mut outcome = SkillLoadOutcome {
        disabled_paths,
        ..Default::default()
    };
    let mut complete = true;
    for result in results {
        match result {
            Ok(root) => {
                outcome.skills.extend(root.skills);
                outcome.errors.extend(root.errors);
            }
            Err(err) => {
                complete = false;
                outcome.errors.push(err);
            }
        }
    }
    (finish_skill_discovery(outcome), complete)
}

fn disabled_paths_from_stack(
    config_layer_stack: &crate::config_loader::ConfigLayerStack,
) -> HashSet<PathBuf> {
    let mut disabled = HashSet::new();
    let mut configs = HashMap::new();
    // Skills config is user-layer only for now; higher-precedence layers are ignored.
    let Some(user_layer) = config_layer_stack.get_user_layer() else {
        return disabled;
    };
    let Some(skills_value) = user_layer.config.get("skills") else {
        return disabled;
    };
    let skills: SkillsConfig = match skills_value.clone().try_into() {
        Ok(skills) => skills,
        Err(err) => {
            warn!("invalid skills config: {err}");
            return disabled;
        }
    };

    for entry in skills.config {
        let path = normalize_override_path(entry.path.as_path());
        configs.insert(path, entry.enabled);
    }

    for (path, enabled) in configs {
        if !enabled {
            disabled.insert(path);
        }
    }

    disabled
}

fn normalize_override_path(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;
    use crate::config::{ConfigBuilder, ConfigOverrides};

    #[test]
    fn skill_discovery_late_refresh_cannot_replace_new_policy() {
        let manager = SkillsManager::new_for_tests(PathBuf::new());
        let cwd = Path::new("cwd");
        let old = manager.begin(cwd, true).unwrap();
        let new = manager.begin(cwd, true).unwrap();
        let mut current = SkillLoadOutcome::default();
        current.disabled_paths.insert("disabled".into());
        manager.publish(cwd, &new, &current);
        manager.publish(cwd, &old, &SkillLoadOutcome::default());
        assert_eq!(
            manager.begin(cwd, false).unwrap_err().disabled_paths,
            current.disabled_paths
        );
        manager.clear_cache();
        manager.publish(cwd, &new, &current);
        assert!(manager.begin(cwd, false).is_ok());
    }

    fn write_user_skill(savfox_home: &TempDir, dir: &str, name: &str, description: &str) {
        let skill_dir = savfox_home.path().join("skills").join(dir);
        fs::create_dir_all(&skill_dir).unwrap();
        let content = format!("---\nname: {name}\ndescription: {description}\n---\n\n# Body\n");
        fs::write(skill_dir.join("SKILL.md"), content).unwrap();
    }

    #[tokio::test]
    async fn skills_for_config_seeds_cache_by_cwd() {
        let savfox_home = tempfile::tempdir().expect("tempdir");
        let cwd = tempfile::tempdir().expect("tempdir");

        let cfg = ConfigBuilder::default()
            .savfox_home(savfox_home.path().to_path_buf())
            .harness_overrides(ConfigOverrides {
                cwd: Some(cwd.path().to_path_buf()),
                ..Default::default()
            })
            .build()
            .await
            .expect("defaults for test should always succeed");

        let skills_manager = SkillsManager::new_for_tests(savfox_home.path().to_path_buf());

        write_user_skill(&savfox_home, "a", "skill-a", "from a");
        let outcome1 = skills_manager.skills_for_session(&cfg).await;
        let (partial, complete) = merge_roots(
            vec![
                Err(SkillError {
                    path: "slow".into(),
                    message: "timeout".into(),
                }),
                Ok(outcome1.clone()),
            ],
            HashSet::new(),
        );
        assert!(!complete);
        assert_eq!(partial.skills, outcome1.skills);
        assert!(
            outcome1.skills.iter().any(|s| s.name == "skill-a"),
            "expected skill-a to be discovered"
        );

        // Write a new skill after the first call; the second call should hit the cache and not
        // reflect the new file.
        write_user_skill(&savfox_home, "b", "skill-b", "from b");
        let outcome2 = skills_manager.skills_for_config(&cfg);
        assert_eq!(outcome2.errors, outcome1.errors);
        assert_eq!(outcome2.skills, outcome1.skills);
    }
}
