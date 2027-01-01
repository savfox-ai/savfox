use glory::prelude::*;

use super::common::*;
use crate::ui::{self, AppContext};

pub fn render(ctx: &AppContext) -> Box<dyn Widget> {
    let locale = ctx.locale;
    let state = query(ctx, "logs.tail", None);
    let filter = ctx.scope.cage(String::new());
    let level = ctx.scope.cage(String::new());
    let rows = searchable_rows(
        &ctx.scope,
        state.value,
        &["entries", "logs", "lines"],
        filter,
    );
    let filtered = ctx.scope.bond(move || {
        let level = level.get();
        rows.with(|rows| {
            rows.iter()
                .filter(|entry| {
                    level.is_empty()
                        || entry["level"]
                            .as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case(&level))
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let export = ui::action(ui::label_for(locale, "Export filtered logs"), move || {
        crate::utils::download::trigger_download(
            "savfox-logs.json",
            &filtered.with_untracked(|rows| {
                serde_json::to_string_pretty(&rows.iter().map(|r| r.as_ref()).collect::<Vec<_>>())
                    .unwrap_or_default()
            }),
            "application/json",
        );
    });
    let levels = ["info", "warn", "error", "debug", "trace"].map(|name| {
        sapid::button()
            .unstyled()
            .class(level.map(move |current| {
                format!(
                    "logs-level-btn logs-level-btn--{name}{}",
                    if current.is_empty() || current == name {
                        " active"
                    } else {
                        ""
                    }
                )
            }))
            .label(name.to_uppercase())
            .on_press(move || {
                ui::set(
                    level,
                    if level.get() == name {
                        String::new()
                    } else {
                        name.to_owned()
                    },
                )
            })
    });
    Box::new(
        col().class("gateway-page management-page logs-page").fill((
            col().class("logs-toolbar").fill((
                row().class("logs-toolbar__top").fill((
                    row().class("logs-toolbar__title-row").fill((
                        text()
                            .class("page-title logs-title")
                            .kind(TextKind::Heading(1))
                            .content(ui::label_for(locale, "Logs")),
                        sapid::badge()
                            .unstyled()
                            .class("logs-count-badge")
                            .content(ctx.scope.bond(move || filtered.with(Vec::len).to_string())),
                    )),
                    row()
                        .class("logs-toolbar__actions")
                        .fill((export, refresh(ctx, &state))),
                )),
                row().class("logs-toolbar__filters").fill((
                    row()
                        .class("logs-level-toggles")
                        .fill(levels.into_iter().collect::<Vec<_>>()),
                    sapid::text_field()
                        .class("logs-search")
                        .name(ui::label_for(locale, "Search logs"))
                        .placeholder(ui::label_for(locale, "Search logs"))
                        .value(filter)
                        .on_value_change(move |value| ui::set(filter, value)),
                )),
            )),
            status(ctx, &state),
            ui::details(
                "logging-controls",
                ui::label_for(locale, "Server logging"),
                logging_controls(ctx),
            ),
            col()
                .class("logs-list")
                .fill(
                    each(filtered)
                        .key(|row| record_key(row))
                        .children(move |each_row| {
                            let item = each_row.value;
                            let entry = item.get_untracked();
                            let severity = string(&entry, &["level"]).to_lowercase();
                            let timestamp = string(&entry, &["timestamp", "time"]);
                            let time = timestamp
                                .split('T')
                                .nth(1)
                                .unwrap_or(&timestamp)
                                .split('.')
                                .next()
                                .unwrap_or("")
                                .to_owned();
                            row()
                                .class(format!("logs-entry logs-entry--{severity}"))
                                .fill((
                                    text().class("logs-entry__time").content(time),
                                    text()
                                        .class(format!(
                                            "logs-entry__level logs-entry__level--{severity}"
                                        ))
                                        .content(severity.to_uppercase()),
                                    text().class("logs-entry__message").content(
                                        entry.as_str().map(str::to_owned).unwrap_or_else(|| {
                                            string(&entry, &["message", "text"])
                                        }),
                                    ),
                                ))
                        }),
                ),
        )),
    )
}

fn logging_controls(ctx: &AppContext) -> Box<dyn Widget> {
    let locale = ctx.locale;
    let state = query(ctx, "log.get_level", None);
    let level = ctx.scope.cage("info".to_owned());
    let filter = ctx.scope.cage(String::new());
    let value = state.value;
    ctx.scope.effect(move || {
        if let Some(value) = value.get()["level"].as_str() {
            ui::set(level, value.to_owned());
        }
    });
    let context = ctx.clone();
    let log_state = state.clone();
    let save_log = ui::action(ui::label_for(locale, "Apply logging"), move || {
        let value = if filter.get().trim().is_empty() {
            level.get()
        } else {
            filter.get()
        };
        mutate(
            &context,
            &log_state,
            "log.set_level",
            serde_json::json!({"level":value}),
        );
    });
    card(
        ui::label_for(locale, "Logging"),
        vec![
            status(ctx, &state),
            choice_for(
                locale,
                "Log level",
                level,
                &[
                    ("error", "Error"),
                    ("warn", "Warning"),
                    ("info", "Info"),
                    ("debug", "Debug"),
                    ("trace", "Trace"),
                ],
            ),
            ui::field(
                ui::label_for(locale, "Custom RUST_LOG filter"),
                filter,
                false,
            ),
            save_log,
        ],
    )
}
