use glory::prelude::*;
use serde_json::{Value, json};

use super::common::*;
use crate::ui::{self, AppContext};

fn critical_count(report: &Value) -> Option<u64> {
    report.pointer("/summary/critical").and_then(Value::as_u64)
}

fn scheduler_label(data: &Value) -> Option<&'static str> {
    data["running"]
        .as_bool()
        .map(|running| if running { "Enabled" } else { "Disabled" })
}

#[test]
fn unavailable_scheduler_is_distinct_from_disabled() {
    assert_eq!(scheduler_label(&Value::Null), None);
    assert_eq!(scheduler_label(&json!({"running":false})), Some("Disabled"));
    assert_eq!(
        scheduler_label(&json!({"running":true,"running_jobs":0})),
        Some("Enabled")
    );
}

pub fn render(ctx: &AppContext) -> Box<dyn Widget> {
    let locale = ctx.locale;
    let gateway = query(ctx, "status", Some(json!({"include_security_audit":false})));
    let channels = query(ctx, "channels.status", Some(json!({"probe":false})));
    let models = query(ctx, "models.list", None);
    let sessions = query(ctx, "sessions.list", Some(json!({"summary_only":true})));
    let report = query(ctx, "security.audit", None);
    let cron = query(ctx, "cron.status", None);
    let connected = ctx.connected;
    let model_data = models.value;
    let session_data = sessions.value;
    let session_count = session_data.map(|v| {
        v["total_persistent"]
            .as_u64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| "—".into())
    });
    let gateway_data = gateway.value;
    let cron_data = cron.value;
    let connection = ctx.scope.bond(move || {
        ui::translate(
            locale.get(),
            if connected.get() {
                "Connected"
            } else {
                "Disconnected"
            },
        )
    });
    let hero = col().class("ov-hero").fill((
        col().class("ov-hero__copy").fill((
            text()
                .class("ov-hero__eyebrow")
                .content(ui::label_for(locale, "Foxfire Control Room")),
            text()
                .class("page-title ov-hero__title")
                .kind(TextKind::Heading(1))
                .content(
                    ctx.scope
                        .bond(move || crate::i18n::t(locale.get(), "nav.overview")),
                ),
            text().class("ov-hero__desc").content(ui::label_for(
                locale,
                "A sharper command deck for your agents, channels, and sessions. Savfox keeps the backstage hot, watchful, and ready to work.",
            )),
            row().class("ov-hero__chips").fill((
                sapid::badge()
                    .unstyled()
                    .class("ov-hero__chip ov-hero__chip--live")
                    .content(connection),
                sapid::badge()
                    .unstyled()
                    .class("ov-hero__chip")
                    .content(ctx.scope.bond(move || {
                        format!(
                            "{} {}",
                            model_data.with(|v| v["models"].as_array().map_or(0,Vec::len)),
                            ui::translate(locale.get(), "Models")
                        )
                    })),
                sapid::badge()
                    .unstyled()
                    .class("ov-hero__chip")
                    .content(ctx.scope.bond(move || {
                        format!(
                            "{} {}",
                            session_count.get(),
                            ui::translate(locale.get(), "Sessions")
                        )
                    })),
            )),
        )),
        col().class("ov-hero__aside").fill((
            hero_stat(
                locale,
                "Build",
                ctx.scope.bond(move || {
                    gateway_data.get()["version"]
                        .as_str()
                        .unwrap_or(env!("CARGO_PKG_VERSION"))
                        .to_owned()
                }),
            ),
            hero_stat(
                locale,
                "Security",
                ctx.scope.bond(move || {
                    report.value.with(critical_count)
                        .map(|n| {
                            if n == 0 {
                                ui::translate(locale.get(), "No critical issues")
                            } else {
                                format!("{n} {}", ui::translate(locale.get(), "Critical"))
                            }
                        })
                        .unwrap_or_else(|| "—".into())
                }),
            ),
            hero_stat(
                locale,
                "Cron scheduler",
                ctx.scope.bond(move || {
                    cron_data.with(|data| scheduler_label(data)
                        .map(|label| ui::translate(locale.get(), label))
                        .unwrap_or_else(|| "—".into()))
                }),
            ),
        )),
    ));
    let stats = row().class("stats-grid").fill((
        stat(
            locale,
            "Version",
            gateway_data.map(|v| {
                v["version"]
                    .as_str()
                    .unwrap_or(env!("CARGO_PKG_VERSION"))
                    .to_owned()
            }),
        ),
        stat(
            locale,
            "Connected clients",
            gateway_data.map(|v| v["connected_clients"].as_u64().unwrap_or(0).to_string()),
        ),
        stat(locale, "Sessions", session_count),
        stat(
            locale,
            "Models",
            model_data.map(|v| v["models"].as_array().map_or(0, Vec::len).to_string()),
        ),
        stat(
            locale,
            "Total tokens",
            session_data.map(|v| {
                v["total_tokens"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into())
            }),
        ),
        stat(
            locale,
            "Channels",
            channels.value.map(|data| {
                data.get("instances")
                    .or_else(|| data.get("channels"))
                    .and_then(Value::as_object)
                    .map(|items| items.len().to_string())
                    .unwrap_or_else(|| "—".into())
            }),
        ),
    ));
    let security_summary = report.value;
    let connection_card = card(
        ui::label_for(locale, "Connection"),
        vec![Box::new(
            row().class("ov-connection-row").fill((
                text().class("status-ok").content(connection),
                text()
                    .class("ov-security-summary")
                    .content(
                        ctx.scope
                            .bond(move || match security_summary.with(critical_count) {
                                None => String::new(),
                                Some(0) => ui::translate(locale.get(), "No critical issues"),
                                Some(_) => ui::translate(locale.get(), "Review security findings"),
                            }),
                    ),
            )),
        )],
    );
    let system_stats = row().class("ov-system-grid").fill(
        [
            ("Cron jobs", "job_count"),
            ("Enabled jobs", "enabled_jobs"),
            ("Running jobs", "running_jobs"),
        ]
        .map(|(label, key)| {
            stat(
                locale,
                label,
                cron_data.map(move |data| {
                    data[key]
                        .as_u64()
                        .map(|count| count.to_string())
                        .unwrap_or_else(|| "—".into())
                }),
            )
        })
        .into_iter()
        .collect::<Vec<_>>(),
    );
    let channel_data = channels.value;
    let channel_rows = ctx.scope.bond(move || {
        let value = channel_data.get();
        value
            .get("instances")
            .or_else(|| value.get("channels"))
            .and_then(Value::as_object)
            .map(|items| {
                items
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    let channel_cards = each(channel_rows)
        .key(|(id, value)| format!("{id}-{}", record_key(value)))
        .children(move |each_row| {
            let entry = each_row.value;
            let (id, value) = entry.get_untracked();
            let label = string(&value, &["channel_name", "name", "platform"]);
            let name = if label.is_empty() { id } else { label };
            let healthy = value["connected"].as_bool().unwrap_or(false);
            row().class("ov-channel-card").fill((
                col().class("ov-channel-info").fill((
                    text().class("ov-channel-name").content(name),
                    text()
                        .class(if healthy {
                            "ov-channel-status status-ok"
                        } else {
                            "ov-channel-status"
                        })
                        .content(ui::label_for(
                            locale,
                            if healthy { "Connected" } else { "Disconnected" },
                        )),
                )),
                text()
                    .class(if healthy {
                        "status-dot status-dot--success"
                    } else {
                        "status-dot"
                    })
                    .content(""),
            ))
        });
    let listed_models = model_data.map(|value| {
        array(value, &["models"])
            .into_iter()
            .take(6)
            .collect::<Vec<_>>()
    });
    let model_rows = each(listed_models)
        .key(record_key)
        .children(move |each_row| {
            let model = each_row.value;
            let model = model.get_untracked();
            row().class("ov-model-row").fill((
                col().class("ov-model-name").fill((
                    text()
                        .class("ov-model-id")
                        .content(string(&model, &["name", "model_slug", "id"])),
                    sapid::badge()
                        .unstyled()
                        .class("ov-model-provider-badge")
                        .content(string(&model, &["provider_name", "provider"])),
                )),
                text()
                    .class("ov-model-status status-ok")
                    .content(ui::label_for(locale, "Available")),
            ))
        });
    let refresh_resources = [
        gateway.clone(),
        channels.clone(),
        models.clone(),
        sessions.clone(),
        report.clone(),
        cron.clone(),
    ];
    let refresh_all = ui::primary_action(ui::label_for(locale, "Refresh All"), move || {
        for resource in &refresh_resources {
            resource.refresh();
        }
    });
    let trio = row().class("ov-trio-grid").fill((
        card(
            ui::label_for(locale, "Channel Health"),
            vec![
                status(ctx, &channels),
                Box::new(col().class("ov-channel-grid").fill(channel_cards)),
                Box::new(row().class("ov-card-footer").fill(nav(
                    ctx,
                    "Manage channels",
                    "/channels",
                ))),
            ],
        ),
        card(
            ui::label_for(locale, "Model Availability"),
            vec![
                status(ctx, &models),
                Box::new(col().class("ov-model-list").fill(model_rows)),
                Box::new(
                    row()
                        .class("ov-card-footer")
                        .fill(nav(ctx, "Models", "/models")),
                ),
            ],
        ),
        card(
            ui::label_for(locale, "Security audit"),
            vec![
                status(ctx, &report),
                records(ctx, &report, &["findings"], move |finding, _| {
                    metadata_for(
                        locale,
                        &finding,
                        &[
                            ("severity", "Severity"),
                            ("title", "Finding"),
                            ("detail", "Details"),
                        ],
                    )
                }),
                Box::new(row().class("ov-card-footer").fill(refresh(ctx, &report))),
            ],
        ),
    ));
    Box::new(
        col()
            .class("gateway-page management-page overview-page")
            .fill((
                hero,
                row().class("ov-actions").fill((
                    refresh_all,
                    nav(ctx, "View Logs", "/logs"),
                    nav(ctx, "Connect provider", "/models/connect-provider"),
                )),
                status(ctx, &gateway),
                status(ctx, &sessions),
                status(ctx, &cron),
                connection_card,
                stats,
                system_stats,
                trio,
            )),
    )
}
fn hero_stat(
    locale: Cage<crate::i18n::Locale>,
    label: &str,
    value: impl Into<Vary<String>>,
) -> Box<dyn Widget> {
    Box::new(
        col().class("ov-hero__stat").fill((
            text()
                .class("ov-hero__stat-label")
                .content(ui::label_for(locale, label)),
            text().class("ov-hero__stat-value").content(value),
        )),
    )
}
fn stat(
    locale: Cage<crate::i18n::Locale>,
    label: &str,
    value: impl Into<Vary<String>>,
) -> Box<dyn Widget> {
    Box::new(
        col().class("stat-card").fill((
            text()
                .class("stat-label")
                .content(ui::label_for(locale, label)),
            text().class("stat-value").content(value),
        )),
    )
}
