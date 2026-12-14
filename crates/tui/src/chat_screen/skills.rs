use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use savfox_core::config::normalize_skill_config_path;
use savfox_core::connectors::{AppInfo, connector_mention_slug};
use savfox_core::protocol::{
    ListSkillsResponseEvent, SkillMetadata as ProtocolSkillMetadata, SkillsListEntry,
};
use savfox_core::skills::injection::{
    ToolMentionKind, app_id_from_path, normalize_skill_path, parse_tool_mentions,
    tool_kind_for_path,
};
use savfox_core::skills::model::{
    SkillDependencies, SkillInterface, SkillMetadata, SkillToolDependency,
};

use super::ChatScreen;
use crate::app_event::AppEvent;
use crate::bottom_pane::custom_prompt_view::CustomPromptView;
use crate::bottom_pane::popup_consts::standard_popup_hint_line;
use crate::bottom_pane::{SelectionItem, SelectionViewParams, SkillsToggleItem, SkillsToggleView};
use crate::skills_helpers::{skill_description, skill_name};

impl ChatScreen {
    pub(crate) fn open_skills_list(&mut self) {
        self.insert_str("$");
    }

    pub(crate) fn open_skills_menu(&mut self) {
        let items = vec![
            SelectionItem {
                name: "List skills".to_owned(),
                description: Some("Tip: press $ to open this list directly.".to_owned()),
                actions: vec![Box::new(|tx| {
                    tx.send(AppEvent::OpenSkillsList);
                })],
                dismiss_on_select: true,
                ..Default::default()
            },
            SelectionItem {
                name: "Enable/Disable Skills".to_owned(),
                description: Some("Enable or disable skills.".to_owned()),
                actions: vec![Box::new(|tx| {
                    tx.send(AppEvent::OpenManageSkillsPopup);
                })],
                dismiss_on_select: true,
                ..Default::default()
            },
            SelectionItem {
                name: "Install from URL".to_owned(),
                description: Some("Install a skill from a git repository URL.".to_owned()),
                actions: vec![Box::new(|tx| {
                    tx.send(AppEvent::OpenInstallSkillFromUrl);
                })],
                dismiss_on_select: true,
                ..Default::default()
            },
        ];

        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some("Skills".to_owned()),
            subtitle: Some("Choose an action".to_owned()),
            footer_hint: Some(standard_popup_hint_line()),
            items,
            ..Default::default()
        });
    }

    pub(crate) fn open_install_skill_from_url(&mut self) {
        let tx = self.app_event_tx.clone();
        let view = CustomPromptView::new(
            "Install skill from URL".to_owned(),
            "https://github.com/user/my-skill.git".to_owned(),
            Some("Enter a git repository URL".to_owned()),
            Box::new(move |url: String| {
                let url = url.trim().to_owned();
                if !url.is_empty() {
                    tx.send(AppEvent::InstallSkillFromUrl { url });
                }
            }),
        );
        self.bottom_pane.show_view(Box::new(view));
    }

    pub(crate) fn open_manage_skills_popup(&mut self) {
        if self.skills_all.is_empty() {
            self.add_info_message("No skills available.".to_owned(), None);
            return;
        }

        let mut initial_state = HashMap::new();
        for skill in &self.skills_all {
            initial_state.insert(normalize_skill_config_path(&skill.path), skill.enabled);
        }
        self.skills_initial_state = Some(initial_state);

        let items: Vec<SkillsToggleItem> = self
            .skills_all
            .iter()
            .map(|skill| {
                let core_skill = protocol_skill_to_core(skill);
                let name = skill_name(&core_skill).to_owned();
                let description = skill_description(&core_skill).to_owned();
                let skill_name = core_skill.name.clone();
                let path = core_skill.path;
                SkillsToggleItem {
                    name,
                    skill_name,
                    description,
                    enabled: skill.enabled,
                    path,
                }
            })
            .collect();

        let view = SkillsToggleView::new(items, self.app_event_tx.clone());
        self.bottom_pane.show_view(Box::new(view));
    }

    pub(crate) fn update_skill_enabled(&mut self, path: PathBuf, enabled: bool) {
        let target = normalize_skill_config_path(&path);
        for skill in &mut self.skills_all {
            if normalize_skill_config_path(&skill.path) == target {
                skill.enabled = enabled;
            }
        }
        self.set_skills(Some(enabled_skills_for_mentions(&self.skills_all)));
    }

    pub(crate) fn handle_manage_skills_closed(&mut self) {
        let Some(initial_state) = self.skills_initial_state.take() else {
            return;
        };
        let mut current_state = HashMap::new();
        for skill in &self.skills_all {
            current_state.insert(normalize_skill_config_path(&skill.path), skill.enabled);
        }

        let mut enabled_count = 0;
        let mut disabled_count = 0;
        for (path, was_enabled) in initial_state {
            let Some(is_enabled) = current_state.get(&path) else {
                continue;
            };
            if was_enabled != *is_enabled {
                if *is_enabled {
                    enabled_count += 1;
                } else {
                    disabled_count += 1;
                }
            }
        }

        if enabled_count == 0 && disabled_count == 0 {
            return;
        }
        self.add_info_message(
            format!("{enabled_count} skills enabled, {disabled_count} skills disabled"),
            None,
        );
    }

    pub(crate) fn set_skills_from_response(&mut self, response: &ListSkillsResponseEvent) {
        let skills = skills_for_cwd(&self.config.cwd, &response.skills);
        self.skills_all = skills;
        self.set_skills(Some(enabled_skills_for_mentions(&self.skills_all)));
    }
}

fn skills_for_cwd(cwd: &Path, skills_entries: &[SkillsListEntry]) -> Vec<ProtocolSkillMetadata> {
    skills_entries
        .iter()
        .find(|entry| entry.cwd.as_path() == cwd)
        .map(|entry| entry.skills.clone())
        .unwrap_or_default()
}

fn enabled_skills_for_mentions(skills: &[ProtocolSkillMetadata]) -> Vec<SkillMetadata> {
    skills
        .iter()
        .filter(|skill| skill.enabled)
        .map(protocol_skill_to_core)
        .collect()
}

fn protocol_skill_to_core(skill: &ProtocolSkillMetadata) -> SkillMetadata {
    SkillMetadata {
        name: skill.name.clone(),
        description: skill.description.clone(),
        short_description: skill.short_description.clone(),
        interface: skill.interface.clone().map(|interface| SkillInterface {
            name: interface.name,
            short_description: interface.short_description,
            icon_small: interface.icon_small,
            icon_large: interface.icon_large,
            brand_color: interface.brand_color,
            default_prompt: interface.default_prompt,
        }),
        dependencies: skill
            .dependencies
            .clone()
            .map(|dependencies| SkillDependencies {
                tools: dependencies
                    .tools
                    .into_iter()
                    .map(|tool| SkillToolDependency {
                        r#type: tool.r#type,
                        value: tool.value,
                        description: tool.description,
                        transport: tool.transport,
                        command: tool.command,
                        url: tool.url,
                    })
                    .collect(),
            }),
        path: skill.path.clone(),
        scope: skill.scope,
    }
}

pub(crate) fn collect_tool_mentions(
    text: &str,
    mention_paths: &HashMap<String, String>,
) -> ToolMentions {
    let mut mentions = ToolMentions {
        names: HashSet::new(),
        linked_paths: Vec::new(),
    };
    for mention in parse_tool_mentions(text) {
        let target = mention.target.or_else(|| {
            mention_paths
                .get(mention.name)
                .map(|path| (tool_kind_for_path(path), path.as_str()))
        });
        match target {
            Some((ToolMentionKind::Skill | ToolMentionKind::App, path)) => {
                mentions
                    .linked_paths
                    .push((mention.name.to_owned(), path.to_owned()));
            }
            Some(_) => {}
            None => {
                mentions.names.insert(mention.name.to_owned());
            }
        }
    }
    mentions
}

pub(crate) fn find_skill_mentions_with_tool_mentions(
    mentions: &ToolMentions,
    skills: &[SkillMetadata],
) -> Vec<SkillMetadata> {
    let mention_skill_paths: HashSet<&str> = mentions
        .linked_paths
        .iter()
        .map(|(_, path)| path)
        .filter(|path| tool_kind_for_path(path) == ToolMentionKind::Skill)
        .map(|path| normalize_skill_path(path))
        .collect();

    let mut counts = HashMap::new();
    for skill in skills {
        *counts.entry(skill.name.as_str()).or_insert(0usize) += 1;
    }
    let mut seen_names = HashSet::new();
    let mut seen_paths = HashSet::new();
    let mut matches: Vec<SkillMetadata> = Vec::new();

    for skill in skills {
        if seen_paths.contains(&skill.path) {
            continue;
        }
        let path_str = skill.path.to_string_lossy();
        if mention_skill_paths.contains(path_str.as_ref()) {
            seen_paths.insert(skill.path.clone());
            seen_names.insert(skill.name.clone());
            matches.push(skill.clone());
        }
    }

    for skill in skills {
        if seen_paths.contains(&skill.path) {
            continue;
        }
        if counts.get(skill.name.as_str()) == Some(&1)
            && mentions.names.contains(&skill.name)
            && seen_names.insert(skill.name.clone())
        {
            seen_paths.insert(skill.path.clone());
            matches.push(skill.clone());
        }
    }

    matches
}

pub(crate) fn find_app_mentions(
    mentions: &ToolMentions,
    apps: &[AppInfo],
    skill_names_lower: &HashSet<String>,
) -> Vec<AppInfo> {
    let mut explicit_names = HashSet::new();
    let mut selected_ids = HashSet::new();
    for (name, path) in &mentions.linked_paths {
        if let Some(connector_id) = app_id_from_path(path) {
            explicit_names.insert(name.clone());
            selected_ids.insert(connector_id.to_owned());
        }
    }

    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    for app in apps {
        let slug = connector_mention_slug(app);
        *slug_counts.entry(slug).or_insert(0) += 1;
    }

    for app in apps {
        let slug = connector_mention_slug(app);
        let slug_count = slug_counts.get(&slug).copied().unwrap_or(0);
        if mentions.names.contains(&slug)
            && !explicit_names.contains(&slug)
            && slug_count == 1
            && !skill_names_lower.contains(&slug)
        {
            selected_ids.insert(app.id.clone());
        }
    }

    apps.iter()
        .filter(|app| selected_ids.contains(&app.id))
        .cloned()
        .collect()
}

pub(crate) struct ToolMentions {
    names: HashSet<String>,
    linked_paths: Vec<(String, String)>,
}

#[test]
fn explicit_links_do_not_collapse_or_fall_back_to_plain_skill_names() {
    let mentions = collect_tool_mentions(
        "[$foo](a/SKILL.md) [$foo](b/SKILL.md) [$foo](other.txt) $HOME",
        &HashMap::new(),
    );
    assert!(mentions.names.is_empty());
    assert_eq!(
        mentions.linked_paths,
        vec![
            ("foo".to_owned(), "a/SKILL.md".to_owned()),
            ("foo".to_owned(), "b/SKILL.md".to_owned())
        ]
    );
}
