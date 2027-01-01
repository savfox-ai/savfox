use glory::prelude::*;
use serde_json::{Value, json};

use super::common::*;
use crate::ui::{self, AppContext};

fn format_cost(cost: Option<f64>) -> String {
    cost.map(|cost| format!("${cost:.4}"))
        .unwrap_or_else(|| "—".into())
}

fn estimated_cost(data: &Value) -> Option<f64> {
    data["total_cost"].as_f64().or_else(|| {
        let entries = data["entries"].as_array()?;
        if entries.is_empty() {
            return None;
        }
        entries.iter().map(|entry| entry["cost"].as_f64()).sum()
    })
}

pub fn render(ctx: &AppContext) -> Box<dyn Widget> {
    let locale = ctx.locale;

    let period = ctx.scope.cage("week".to_owned());
    let costs = ctx.scope.cage(Value::Null);
    let state = Query {
        value: costs,
        busy: ctx.scope.cage(false),
        error: ctx.scope.cage(String::new()),
        revision: ctx.scope.cage(0),
    };
    let busy = state.busy;
    let generation = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let context = ctx.clone();
    let error = state.error;
    let revision = state.revision;
    ctx.scope.effect(move || {
        let connected = context.connected.get();
        let period = period.get();
        let _ = revision.get();
        // Ignore late replies, including an earlier request for the same period.
        let ticket = generation.get().wrapping_add(1);
        generation.set(ticket);
        if !connected || !costs.with_untracked(|v| v["period"] == period) {
            ui::set(costs, Value::Null);
        }
        ui::set(busy, connected);
        ui::set(error, String::new());
        if !connected {
            return;
        }
        let generation = generation.clone();
        let rpc = context.rpc.clone();
        context.spawn(async move {
            let result = rpc
                .call::<Value>("usage.cost", Some(json!({"period":period})))
                .await;
            if generation.get() != ticket {
                return;
            }
            match result {
                Ok(data) => ui::set(costs, data),
                Err(message) => ui::set(error, message),
            }
            ui::set(busy, false);
        });
    });
    let metric = |label: &'static str, key: &'static str| -> Box<dyn Widget> {
        Box::new(
            col().class("usage-stat-card").fill((
                text()
                    .class("usage-stat-label")
                    .content(ui::label_for(locale, label)),
                text()
                    .class("usage-stat-value")
                    .content(costs.map(move |v| {
                        v[key]
                            .as_u64()
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "—".into())
                    })),
            )),
        )
    };
    let mut children = vec![
        status(ctx, &state),
        Box::new(
            row().class("usage-cost-hero").fill((
                col().class("usage-cost-hero__main").fill((
                    text()
                        .class("usage-cost-hero__label")
                        .content(ui::label_for(locale, "Estimated total cost")),
                    text()
                        .class("usage-cost-hero__amount")
                        .content(costs.map(|data| format_cost(estimated_cost(data)))),
                    text()
                        .class("usage-cost-hero__period")
                        .content(period.map(move |p| {
                            ui::translate(
                                locale.get(),
                                match p.as_str() {
                                    "today" => "Last 24 hours",
                                    "week" => "7 days",
                                    "month" => "30 days",
                                    _ => "All time",
                                },
                            )
                        })),
                )),
                row().class("usage-cost-hero__breakdown").fill((
                    metric("Input tokens", "prompt_tokens"),
                    metric("Output tokens", "completion_tokens"),
                )),
            )),
        ),
        Box::new(row().class("usage-stat-grid").fill((
            metric("Total tokens", "total_tokens"),
            metric("Sessions", "total_sessions"),
        ))),
        card(
            ui::label_for(locale, "Sessions by last update hour (UTC)"),
            vec![
                Box::new(
                    row().class("heatmap-grid").fill(
                        each(costs.map(|v| {
                            let rows = v["hourly_distribution"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            let max = rows
                                .iter()
                                .filter_map(Value::as_u64)
                                .max()
                                .unwrap_or(0)
                                .max(1);
                            (0..24)
                                .map(|i| (i, rows.get(i).and_then(Value::as_u64).unwrap_or(0), max))
                                .collect::<Vec<_>>()
                        }))
                        .key(|(hour, count, max)| format!("{hour}-{count}-{max}"))
                        .children(move |each_row| {
                            let item = each_row.value;
                            let (_, count, max) = item.get_untracked();
                            text()
                                .class(format!(
                                    "heatmap-cell heatmap-cell--{}",
                                    if count == 0 { 0 } else { 1 + (count * 4 / max) }
                                ))
                                .content(count.to_string())
                        }),
                    ),
                ),
                Box::new(row().class("heatmap-labels").fill((
                    text().content("0:00"),
                    text().content("6:00"),
                    text().content("12:00"),
                    text().content("18:00"),
                    text().content("23:00"),
                ))),
            ],
        ),
    ];
    let breakdown = costs.map(|value| {
        let mut result = std::collections::BTreeMap::<String, (u64, u64, Option<f64>)>::new();
        for entry in value["entries"].as_array().into_iter().flatten() {
            let model = string(entry, &["model"]);
            let row = result.entry(model).or_insert((0, 0, Some(0.0)));
            row.0 += entry["input_tokens"].as_u64().unwrap_or(0);
            row.1 += entry["output_tokens"].as_u64().unwrap_or(0);
            row.2 = row
                .2
                .zip(entry["cost"].as_f64())
                .map(|(total, cost)| total + cost);
        }
        result.into_iter().collect::<Vec<_>>()
    });
    children.push(card(
        ui::label_for(locale, "By model"),
        vec![Box::new(
            each(breakdown)
                .key(|(model, counts)| format!("{model}-{counts:?}"))
                .children(move |each_row| {
                    let item = each_row.value;
                    let (model, (input, output, cost)) = item.get_untracked();
                    paragraph(format!(
                        "{model} · {input} input / {output} output tokens · {}",
                        format_cost(cost)
                    ))
                }),
        )],
    ));
    children.push(ui::details(
        "usage-sessions",
        ui::label_for(locale, "Per-session cost tracking"),
        records(ctx, &state, &["entries"], move |entry, _| {
            metadata_for(
                locale,
                &entry,
                &[
                    ("session_id", "Session"),
                    ("model", "Model"),
                    ("input_tokens", "Input tokens"),
                    ("output_tokens", "Output tokens"),
                    ("tokens", "Total tokens"),
                    ("cost", "Cost"),
                ],
            )
        }),
    ));
    let mut exports = Vec::new();
    exports.push(ui::action(
        ui::label_for(locale, "Export JSON"),
        move || {
            crate::utils::download::trigger_download(
                "savfox-usage.json",
                &costs
                    .with_untracked(|data| serde_json::to_string_pretty(data).unwrap_or_default()),
                "application/json",
            )
        },
    ));
    exports.push(ui::action(ui::label_for(locale, "Export CSV"), move || {
        let mut csv = "session_id,model,input_tokens,output_tokens,total_tokens,cost\n".to_owned();
        costs.with_untracked(|data| {
            for entry in data["entries"].as_array().into_iter().flatten() {
                csv.push_str(
                    &[
                        "session_id",
                        "model",
                        "input_tokens",
                        "output_tokens",
                        "tokens",
                        "cost",
                    ]
                    .iter()
                    .map(|key| {
                        csv_escape(&entry[*key].as_str().map(str::to_owned).unwrap_or_else(|| {
                            if entry[*key].is_null() {
                                String::new()
                            } else {
                                entry[*key].to_string()
                            }
                        }))
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                );
                csv.push('\n');
            }
        });
        crate::utils::download::trigger_download("savfox-usage.csv", &csv, "text/csv");
    }));
    exports.push(refresh(ctx, &state));
    exports.insert(
        0,
        choice_for(
            locale,
            "Period",
            period,
            &[
                ("today", "Last 24 hours"),
                ("week", "7 days"),
                ("month", "30 days"),
                ("all", "All time"),
            ],
        ),
    );
    Box::new(
        col()
            .class("gateway-page management-page usage-page")
            .fill((
                row().class("usage-header").fill((
                    text()
                        .class("page-title")
                        .kind(TextKind::Heading(1))
                        .content(ui::label_for(locale, "Usage Analytics")),
                    row().class("usage-header__actions").fill(exports),
                )),
                col().class("page-body").fill(children),
            )),
    )
}
fn csv_escape(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_or_partial_costs_are_not_reported_as_free() {
        assert_eq!(estimated_cost(&json!({"entries":[]})), None);
        assert_eq!(
            estimated_cost(&json!({"entries":[{"cost":1},{"cost":null}]})),
            None
        );
        assert_eq!(estimated_cost(&json!({"entries":[{"cost":0}]})), Some(0.0));
        assert_eq!(
            estimated_cost(&json!({"total_cost":2,"entries":[{"cost":null}]})),
            Some(2.0)
        );
    }
    #[test]
    fn csv_quotes_commas_newlines_and_quotes() {
        assert_eq!(csv_escape("a,\"b\"\nc"), "\"a,\"\"b\"\"\nc\"");
    }
}
