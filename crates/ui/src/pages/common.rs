//! Shared owner-scoped resources and semantic controls for gateway pages.
use std::rc::Rc;

use glory::prelude::*;
use serde_json::Value;

use crate::ui::{self, AppContext};

#[derive(Clone)]
pub struct Query {
    pub value: Cage<Value>,
    pub error: Cage<String>,
    pub busy: Cage<bool>,
    pub revision: Cage<u64>,
}
impl Query {
    pub fn refresh(&self) {
        ui::set(self.revision, self.revision.get().wrapping_add(1));
    }
}
pub fn query(ctx: &AppContext, method: &str, params: Option<Value>) -> Query {
    query_with_revision(ctx, method, params, ctx.scope.cage(0))
}

/// Queries sharing a revision refresh together after a successful mutation.
pub(super) fn query_with_revision(
    ctx: &AppContext,
    method: &str,
    params: Option<Value>,
    revision: Cage<u64>,
) -> Query {
    let result = Query {
        value: ctx.scope.cage(Value::Null),
        error: ctx.scope.cage(String::new()),
        busy: ctx.scope.cage(false),
        revision,
    };
    let context = ctx.clone();
    let method = method.to_owned();
    let result_effect = result.clone();
    ctx.scope.effect(move || {
        let connected = context.connected.get();
        let _revision = result_effect.revision.get();
        if !connected {
            return;
        }
        let context_async = context.clone();
        let method = method.clone();
        let params = params.clone();
        let result = result_effect.clone();
        context.spawn(async move {
            ui::set(result.busy, true);
            ui::set(result.error, String::new());
            match context_async.rpc.call::<Value>(&method, params).await {
                Ok(value) => ui::set(result.value, value),
                Err(error) => ui::set(result.error, error),
            }
            ui::set(result.busy, false);
        });
    });
    result
}
pub fn mutate(ctx: &AppContext, state: &Query, method: &str, params: Value) {
    if state.busy.get() {
        return;
    }
    ui::set(state.busy, true);
    ui::set(state.error, String::new());
    let context = ctx.clone();
    let state = state.clone();
    let method = method.to_owned();
    ctx.spawn(async move {
        match context.rpc.call::<Value>(&method, Some(params)).await {
            Ok(_) => {
                ui::set(state.busy, false);
                state.refresh();
            }
            Err(error) => {
                ui::set(state.error, error);
                ui::set(state.busy, false);
            }
        }
    });
}
pub fn status(ctx: &AppContext, state: &Query) -> Box<dyn Widget> {
    let busy = state.busy;
    let locale = ctx.locale;
    Box::new(
        col().class("page-status").fill((
            ui::error_text(ctx, state.error),
            sapid::loader()
                .class("loading-state")
                .size(sapid::Size::Small)
                .visible(busy)
                .name(
                    ctx.scope
                        .bond(move || ui::translate(locale.get(), "Loading…")),
                ),
        )),
    )
}
pub fn refresh(ctx: &AppContext, state: &Query) -> Box<dyn Widget> {
    let state = state.clone();
    let connected = ctx.connected;
    Box::new(
        sapid::button()
            .unstyled()
            .class("btn btn-secondary")
            .label(ui::label(ctx, "Refresh"))
            .enabled(connected)
            .on_press(move || state.refresh()),
    )
}
pub fn card(title: impl Into<Vary<String>>, children: Vec<Box<dyn Widget>>) -> Box<dyn Widget> {
    Box::new(
        sapid::card()
            .unstyled()
            .class("card")
            .title(title.into())
            .heading_level(2)
            .fill(children),
    )
}
pub fn paragraph(value: impl Into<Vary<String>>) -> Box<dyn Widget> {
    Box::new(text().content(value.into()))
}
pub fn toggle(label: impl Into<Vary<String>>, value: Cage<bool>) -> Box<dyn Widget> {
    Box::new(
        sapid::checkbox()
            .class("form-checkbox")
            .label(label.into())
            .checked(value)
            .on_checked_change(move |next| ui::set(value, next)),
    )
}

/// Keep a field and its action together without stretching the action across a card.
pub fn form_row(children: Vec<Box<dyn Widget>>) -> Box<dyn Widget> {
    Box::new(row().class("form-row").fill(children))
}
/// Sapid selects semantic option keys; application values remain independent.
pub fn select(
    label: &str,
    value: Cage<String>,
    mut options: Vec<(String, String)>,
) -> Box<dyn Widget> {
    let initial = value.get_untracked();
    if !options.iter().any(|(key, _)| *key == initial) {
        options.push((
            initial.clone(),
            if initial.is_empty() {
                "Unspecified".to_owned()
            } else {
                format!("{initial} (saved)")
            },
        ));
    }
    let values = std::rc::Rc::new(
        options
            .iter()
            .map(|(value, _)| value.clone())
            .collect::<Vec<_>>(),
    );
    let selected_values = values.clone();
    let native_options = options
        .into_iter()
        .enumerate()
        .map(|(i, (value, label))| sapid::select_option(format!("option-{i}"), label).value(value));
    Box::new(
        col().class("form-group form-field").fill((
            text().class("form-label").content(label.to_owned()),
            crate::ui::select_control(select_key(label))
                .class("form-select")
                .label(label.to_owned())
                .value(value.map(move |current| {
                    selected_values
                        .iter()
                        .position(|value| value == current)
                        .map(|index| format!("option-{index}"))
                }))
                .options(native_options)
                .on_value_change(move |key| {
                    if let Some(next) = key
                        .and_then(|key| {
                            key.strip_prefix("option-")
                                .and_then(|index| index.parse::<usize>().ok())
                        })
                        .and_then(|index| values.get(index))
                    {
                        ui::set(value, next.clone());
                    }
                }),
        )),
    )
}
pub(super) fn select_key(label: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    label.hash(&mut hash);
    format!("select-{:016x}", hash.finish())
}
pub fn select_source(
    ctx: &AppContext,
    label: &str,
    value: Cage<String>,
    options: impl Into<Vary<Vec<(String, String)>>>,
) -> Box<dyn Widget> {
    let source = options.into();
    let label = label.to_owned();
    let locale = ctx.locale;
    let rows = ctx.scope.bond(move || vec![source.get()]);
    Box::new(
        each(rows)
            .key(|options| {
                options
                    .iter()
                    .map(|(key, label)| format!("{key}:{label}"))
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .children(move |each_row| {
                let options = each_row.value;
                select_for(locale, &label, value, options.get_untracked())
            }),
    )
}

pub fn select_for(
    locale: Cage<crate::i18n::Locale>,
    label: &str,
    value: Cage<String>,
    options: Vec<(String, String)>,
) -> Box<dyn Widget> {
    let label = label.to_owned();
    let options = std::rc::Rc::new(options);
    Box::new(
        each(locale.map(|locale| vec![*locale]))
            .key(|locale| locale.code().to_owned())
            .children(move |each_row| {
                let current = each_row.value;
                let label = label.clone();
                let options = options.clone();
                widget(move |scope| {
                    let locale = current.get_untracked();
                    let mut options = options
                        .iter()
                        .map(|(key, label)| (key.clone(), ui::translate(locale, label)))
                        .collect::<Vec<_>>();
                    let saved = value.get_untracked();
                    if !options.iter().any(|(key, _)| *key == saved) {
                        options.push((
                            saved.clone(),
                            if saved.is_empty() {
                                ui::translate(locale, "Unspecified")
                            } else {
                                saved
                            },
                        ));
                    }
                    let mut control = select(&ui::translate(locale, &label), value, options);
                    control.build(scope)?;
                    scope.retain(control)
                })
            }),
    )
}
pub fn choice_for(
    locale: Cage<crate::i18n::Locale>,
    label: &str,
    value: Cage<String>,
    options: &[(&str, &str)],
) -> Box<dyn Widget> {
    select_for(
        locale,
        label,
        value,
        options
            .iter()
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect(),
    )
}

pub fn secret(label: impl Into<Vary<String>>, value: Cage<String>) -> Box<dyn Widget> {
    let label = label.into();
    Box::new(
        col().class("form-group form-field").fill((
            text().class("form-label").content(label.clone()),
            sapid::password_input()
                .class("form-input")
                .name(label)
                .value(value)
                .on_value_change(move |next| ui::set(value, next)),
        )),
    )
}
pub fn item_id(value: &Value) -> String {
    ["id", "agent_id", "node_id", "host", "name", "key", "path"]
        .iter()
        .find_map(|key| value[*key].as_str())
        .unwrap_or("")
        .to_owned()
}
pub fn string(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| value[*key].as_str())
        .unwrap_or("")
        .to_owned()
}
pub fn array(value: &Value, keys: &[&str]) -> Vec<Value> {
    if let Some(items) = value.as_array() {
        return items.clone();
    }
    keys.iter()
        .find_map(|key| value[*key].as_array().cloned())
        .unwrap_or_default()
}
/// Preserve substring matching across JSON keys and nested values. Rebuild
/// the index only when the response changes, and share rows across queries.
pub(super) fn searchable_rows(
    scope: &Scope,
    source: Cage<Value>,
    keys: &'static [&'static str],
    filter: Cage<String>,
) -> Bond<Vec<Rc<Value>>> {
    let index = source.map(move |data| {
        array(data, keys)
            .into_iter()
            .map(|row| (row.to_string().to_lowercase(), Rc::new(row)))
            .collect::<Vec<_>>()
    });
    scope.bond(move || {
        let search = filter.with(|s| s.to_lowercase());
        index.with(|items| {
            items
                .iter()
                .filter(|(text, _)| text.contains(&search))
                .map(|(_, row)| Rc::clone(row))
                .collect()
        })
    })
}

pub fn records(
    ctx: &AppContext,
    query: &Query,
    keys: &'static [&'static str],
    render: impl Fn(Value, AppContext) -> Box<dyn Widget> + 'static,
) -> Box<dyn Widget> {
    let items = ctx.scope.bond({
        let value = query.value;
        move || {
            value
                .with(|data| array(data, keys))
                .into_iter()
                .enumerate()
                .map(|(i, value)| (format!("{i}-{}", record_key(&value)), value))
                .collect::<Vec<_>>()
        }
    });
    let context = ctx.clone();
    let render = std::rc::Rc::new(render);
    let empty_locale = ctx.locale;
    Box::new(
        col().class("record-list").fill((
            when(
                ctx.scope.bond(move || items.with(Vec::is_empty)),
                move || {
                    sapid::empty_state()
                        .unstyled()
                        .class("empty-state")
                        .title(ui::label_for(empty_locale, "No entries"))
                },
            ),
            each(items)
                .key(|(key, _)| key.clone())
                .children(move |each_row| {
                    let item = each_row.value;
                    let context = context.clone();
                    let render = render.clone();
                    widget(move |scope| {
                        let mut content = render(item.get_untracked().1, context.with_scope(scope));
                        content.build(scope)?;
                        scope.retain(content)
                    })
                }),
        )),
    )
}
pub fn metadata(value: &Value, fields: &[(&str, &str)]) -> Box<dyn Widget> {
    let rows = fields
        .iter()
        .filter_map(|(key, label)| {
            let value = &value[*key];
            if value.is_null() {
                return None;
            }
            let value = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            Some(Box::new(text().content(format!("{label}: {value}"))) as Box<dyn Widget>)
        })
        .collect::<Vec<_>>();
    Box::new(col().class("metadata").fill(rows))
}
pub fn metadata_for(
    locale: Cage<crate::i18n::Locale>,
    value: &Value,
    fields: &[(&str, &str)],
) -> Box<dyn Widget> {
    let rows = fields
        .iter()
        .filter_map(|(key, label)| {
            let value = &value[*key];
            if value.is_null() {
                return None;
            }
            let value = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            Some(Box::new(
                col().class("metadata-item").fill((
                    text()
                        .class("metadata-label")
                        .content(ui::label_for(locale, *label)),
                    text().class("metadata-value").content(value),
                )),
            ) as Box<dyn Widget>)
        })
        .collect::<Vec<_>>();
    Box::new(row().class("metadata").fill(rows))
}

pub fn nav(ctx: &AppContext, label: &str, path: impl Into<String>) -> Box<dyn Widget> {
    let context = ctx.clone();
    let path = path.into();
    ui::action(ui::label(ctx, label), move || context.navigate(&path))
}
pub fn record_key(value: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{}-{:x}", item_id(value), hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_app() -> (App, glory::ssr::Renderer) {
        let mut output = None;
        let app = App::new(|runtime| {
            let renderer = glory::ssr::Renderer::new(runtime);
            output = Some(renderer.clone());
            renderer
        });
        (app, output.expect("created SSR renderer"))
    }

    #[test]
    fn search_shares_rows_until_the_response_changes() {
        let (app, _) = snapshot_app();
        let scope = app.scope();
        let source = scope.cage(serde_json::json!({"lines":[{"meta":{"name":"Écho"}}, "other"]}));
        let filter = scope.cage(String::new());
        let rows = searchable_rows(&scope, source, &["entries", "lines"], filter);
        let initial = rows.get_untracked();
        assert_eq!(initial.len(), 2);
        ui::set(filter, "ÉCH".to_owned());
        let matches = rows.get_untracked();
        assert_eq!(matches.len(), 1);
        assert!(Rc::ptr_eq(&matches[0], &initial[0]));
        ui::set(source, serde_json::json!(["new"]));
        assert!(rows.get_untracked().is_empty());
        ui::set(filter, String::new());
        assert_eq!(*rows.get_untracked()[0], "new");
    }

    #[test]
    fn records_refresh_same_id_reorder_and_remove_without_stale_rows() {
        let (app, output) = snapshot_app();
        let context = AppContext::new(app.scope());
        let state = Query {
            value: context.scope.cage(serde_json::json!({"items": [
                {"id": "one", "name": "first version"},
                {"id": "two", "name": "second record"}
            ]})),
            error: context.scope.cage(String::new()),
            busy: context.scope.cage(false),
            revision: context.scope.cage(0),
        };
        app.mount(records(&context, &state, &["items"], |value, _| {
            paragraph(value["name"].as_str().unwrap().to_owned())
        }))
        .unwrap();
        assert!(output.snapshot().unwrap().contains("first version"));

        ui::set(
            state.value,
            serde_json::json!({"items": [
                {"id": "two", "name": "second record"},
                {"id": "one", "name": "updated version"}
            ]}),
        );
        app.flush().unwrap();
        let html = output.snapshot().unwrap();
        assert!(!html.contains("first version"));
        assert_eq!(html.matches("updated version").count(), 1);
        assert!(html.find("second record").unwrap() < html.find("updated version").unwrap());

        ui::set(state.value, serde_json::json!({"items": []}));
        ui::set(context.locale, crate::i18n::Locale::ZhCn);
        app.flush().unwrap();
        let html = output.snapshot().unwrap();
        assert!(!html.contains("second record"));
        assert!(!html.contains("updated version"));
        assert!(html.contains("暂无记录"));
    }

    #[test]
    fn select_source_updates_options_and_translates_after_locale_change() {
        let (app, output) = snapshot_app();
        let context = AppContext::new(app.scope());
        let value = context.scope.cage("enabled".to_owned());
        let options = context
            .scope
            .cage(vec![("enabled".to_owned(), "Enabled".to_owned())]);
        app.mount(select_source(&context, "Name", value, options))
            .unwrap();
        let html = output.snapshot().unwrap();
        assert!(html.contains("Enabled"));
        assert!(!html.contains("Disabled"));

        ui::set(
            options,
            vec![
                ("enabled".to_owned(), "Enabled".to_owned()),
                ("disabled".to_owned(), "Disabled".to_owned()),
            ],
        );
        ui::set(context.locale, crate::i18n::Locale::ZhCn);
        app.flush().unwrap();
        let html = output.snapshot().unwrap();
        assert!(html.contains("名称"));
        assert!(html.contains("已启用"));
        assert!(html.contains("已禁用"));
        assert_eq!(value.get(), "enabled");
    }

    #[test]
    fn select_maps_empty_and_long_values_to_bounded_keys() {
        for initial in [
            String::new(),
            "account/".to_owned() + &"long-model".repeat(20),
            "unknown-saved-value".to_owned(),
        ] {
            let html = glory::ssr::render_with(|scope| {
                select(
                    "I/O protocol (configured)",
                    scope.cage(initial),
                    vec![
                        (String::new(), "Inherit".to_owned()),
                        (
                            "account/".to_owned() + &"long-model".repeat(20),
                            "Long model".to_owned(),
                        ),
                    ],
                )
            })
            .expect("application values must never become semantic keys");
            assert!(html.contains("Inherit"));
            assert!(html.contains("Long model"));
        }
    }
}
