use glory::prelude::*;
use serde_json::{Value, json};

use super::common::*;
use crate::ui::{self, AppContext};

fn timestamp(value: &Value) -> Option<String> {
    value
        .as_i64()
        .map(|ms| crate::utils::time::format_timestamp(ms / 1000))
}

fn token_params(node: &Value) -> Option<Value> {
    let device = node["device_id"].as_str()?;
    let request = node["request_id"].as_str()?;
    (node["status"] == "approved" && !device.trim().is_empty() && !request.trim().is_empty())
        .then(|| json!({"device_id":device,"request_id":request}))
}

fn pending_request(request: &Value) -> Option<&str> {
    request["requestId"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && request["status"] == "pending")
}

pub fn render(ctx: &AppContext, path: &str) -> Box<dyn Widget> {
    let locale = ctx.locale;
    let state = query(ctx, "node.list", Some(json!({"compact":true})));
    let devices = query_with_revision(
        ctx,
        "node.pair.list",
        Some(json!({"pending_only":true})),
        state.revision,
    );
    let detail = path
        .strip_prefix("/devices/nodes/")
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let row_state = state.clone();
    let has_detail = detail.is_some();
    let list_context = ctx.clone();
    let node_rows = state.value.map(|value| array(value, &["nodes"]));
    let list = col().class("split-view__list agent-list-pane").fill((
        row().class("panel-header").fill((
            text()
                .class("page-title panel-header__title")
                .kind(TextKind::Heading(1))
                .content(ui::label_for(locale, "Nodes")),
            refresh(ctx, &state),
        )),
        status(ctx, &state),
        col().class("agent-list-scroll").fill((
            when(
                ctx.scope.bond(move || node_rows.with(Vec::is_empty)),
                move || {
                    col().class("nodes-empty-list").fill((
                        text().class("shell-icon shell-icon--network").content(""),
                        text().content(ui::label_for(locale, "No nodes connected")),
                    ))
                },
            ),
            each(node_rows).key(record_key).children(move |each_row| {
                let item = each_row.value;
                let node = item.get_untracked();
                let id = string(&node, &["id", "node_id"]);
                let context = list_context.clone();
                col().class("agent-list-item").fill((
                    sapid::button()
                        .unstyled()
                        .class("btn-plain agent-select")
                        .label(string(&node, &["name", "node_id", "id"]))
                        .on_press(move || context.navigate(&format!("/devices/nodes/{id}"))),
                    text()
                        .class("list-item__subtitle")
                        .content(string(&node, &["status", "platform"])),
                ))
            }),
        )),
        col()
            .class("nodes-pair-action")
            .fill(nav(ctx, "Pair device", "/devices/pair")),
    ));
    let selected_node = detail.clone();
    let mut children = Vec::new();
    if let Some(id) = detail.clone() {
        let info = query_with_revision(
            ctx,
            "node.describe",
            Some(json!({"node_id":id})),
            state.revision,
        );
        children.push(card(
            ui::label_for(locale, "Node details"),
            vec![status(ctx, &info), ui::json_text(ctx, info.value)],
        ));
    }
    children.push(records(ctx, &state, &["nodes"], move |node, context| {
        let id = string(&node, &["id", "node_id"]);
        if selected_node.as_deref() != Some(id.as_str()) {
            return Box::new(group()) as Box<dyn Widget>;
        }
        let name = context.scope.cage(string(&node, &["name"]));
        let mut actions = Vec::new();
        if let Some(params) = token_params(&node) {
            for (label, method) in [
                ("Rotate token", "device.token.rotate"),
                ("Revoke token", "device.token.revoke"),
            ] {
                let context = context.clone();
                let state = row_state.clone();
                let params = params.clone();
                actions.push(ui::action(ui::label_for(locale, label), move || {
                    let context_mutate = context.clone();
                    let state = state.clone();
                    let params = params.clone();
                    context.confirm_action("Change this device's access token?", move || {
                        mutate(&context_mutate, &state, method, params);
                    });
                }));
            }
        }
        let mut node = node;
        node["updated_at"] = json!(timestamp(&node["updated_at"]));
        let context_rename = context.clone();
        let state_rename = row_state.clone();
        let id_rename = id.clone();
        card(
            string(&node, &["name", "node_id", "id"]),
            vec![
                metadata_for(
                    locale,
                    &node,
                    &[
                        ("status", "Status"),
                        ("device_id", "Device ID"),
                        ("updated_at", "Updated (UTC)"),
                    ],
                ),
                ui::field(ui::label_for(locale, "Node name"), name, false),
                ui::action(ui::label_for(locale, "Rename"), move || {
                    mutate(
                        &context_rename,
                        &state_rename,
                        "node.rename",
                        json!({"node_id":id_rename,"name":name.get()}),
                    )
                }),
                Box::new(row().class("actions").fill(actions)),
            ],
        )
    }));
    let pair_state = devices.clone();
    children.push(card(
        ui::label_for(locale, "Device pairing requests"),
        vec![
            status(ctx, &devices),
            records(ctx, &devices, &["requests"], move |mut device, context| {
                let Some(request_id) = pending_request(&device) else {
                    return Box::new(group()) as Box<dyn Widget>;
                };
                let mut actions = vec![];
                for (label, method) in [
                    ("Accept", "node.pair.approve"),
                    ("Reject", "node.pair.reject"),
                ] {
                    let context = context.clone();
                    let state = pair_state.clone();
                    let id = request_id.to_owned();
                    actions.push(ui::action(ui::label_for(locale, label), move || {
                        mutate(&context, &state, method, json!({"request_id":id}))
                    }));
                }
                device["createdAt"] = json!(timestamp(&device["createdAt"]));
                card(
                    string(&device, &["deviceName", "deviceId", "nodeId", "requestId"]),
                    vec![
                        metadata_for(
                            locale,
                            &device,
                            &[
                                ("nodeId", "Node ID"),
                                ("deviceId", "Device ID"),
                                ("status", "Status"),
                                ("createdAt", "Requested (UTC)"),
                            ],
                        ),
                        Box::new(row().class("actions").fill(actions)),
                    ],
                )
            }),
        ],
    ));
    let detail: Box<dyn Widget> = if has_detail {
        Box::new(col().class("nodes-detail-content").fill(children))
    } else {
        Box::new(
            sapid::empty_state()
                .unstyled()
                .class("agent-empty-detail")
                .title(ui::label_for(locale, "Select a node to view details"))
                .fill(ui::details(
                    "node-pairing-requests",
                    ui::label_for(locale, "Device pairing requests"),
                    Box::new(col().fill(children)),
                )),
        )
    };
    Box::new(row().class(if has_detail {"gateway-page management-page agent-workspace nodes-workspace split-view split-view--detail"}else{"gateway-page management-page agent-workspace nodes-workspace split-view"}).fill((list,col().class("split-view__detail").fill(detail))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_token_actions_use_distinct_identifiers() {
        let mut request = json!({"nodeId":"n","requestId":"r","deviceId":"d","status":"pending"});
        assert_eq!(pending_request(&request), Some("r"));
        request["status"] = json!("approved");
        assert_eq!(pending_request(&request), None);
        assert_eq!(
            token_params(
                &json!({"node_id":"n","device_id":"d","request_id":"r","status":"approved"})
            ),
            Some(json!({"device_id":"d","request_id":"r"}))
        );
        assert_eq!(
            token_params(&json!({"node_id":"n","status":"approved"})),
            None
        );
        assert_eq!(
            token_params(&json!({"device_id":"d","request_id":"r","status":"revoked"})),
            None
        );
    }

    #[test]
    fn pairing_times_are_milliseconds() {
        assert_eq!(
            timestamp(&json!(1704067200000_i64)).as_deref(),
            Some("2024-01-01 00:00:00")
        );
        assert_eq!(timestamp(&Value::Null), None);
    }
}
