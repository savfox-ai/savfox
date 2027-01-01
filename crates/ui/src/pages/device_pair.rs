use glory::prelude::*;
use serde::Deserialize;
use serde_json::json;

use crate::ui::{self, AppContext};

#[derive(Deserialize)]
struct PairingResponse {
    request: PairingRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingRequest {
    verification_code: String,
}

pub fn render(ctx: &AppContext) -> Box<dyn Widget> {
    let locale = ctx.locale;
    let node = ctx.scope.cage(String::new());
    let device = ctx.scope.cage(String::new());
    let code = ctx.scope.cage(String::new());
    let error = ctx.scope.cage(String::new());
    let busy = ctx.scope.cage(false);
    let context = ctx.clone();
    let connected = ctx.connected;
    let ready = ctx.scope.bond(move || {
        connected.get()
            && !busy.get()
            && node.with(|id| !id.trim().is_empty())
            && device.with(|id| !id.trim().is_empty())
    });
    ui::localized_page(
        ctx,
        "nav.device_pair",
        "Enter the node and device IDs to request a pairing code. Approve the request under Nodes.",
        vec![
            ui::field(ui::label_for(locale, "Node ID"), node, false),
            ui::field(ui::label_for(locale, "Device ID"), device, false),
            ui::error_text(ctx, error),
            Box::new(text().class("pairing-code").content(code)),
            Box::new(
                sapid::button()
                    .unstyled()
                    .class("btn btn-primary")
                    .label(ui::label_for(locale, "Generate pairing code"))
                    .loading(busy)
                    .enabled(ready)
                    .on_press(move || {
                        if !ready.get() {
                            return;
                        }
                        let context_async = context.clone();
                        let node_id = node.get();
                        let device_id = device.get();
                        let params = json!({"node_id":node_id.trim(),"device_id":device_id.trim()});
                        ui::set(code, String::new());
                        ui::set(busy, true);
                        ui::set(error, String::new());
                        context.spawn(async move {
                            match context_async
                                .rpc
                                .call::<PairingResponse>("node.pair.request", Some(params))
                                .await
                            {
                                Ok(value) => ui::set(
                                    code,
                                    format!(
                                        "{} / {} · {}",
                                        node_id.trim(),
                                        device_id.trim(),
                                        value.request.verification_code
                                    ),
                                ),
                                Err(message) => ui::set(error, message),
                            }
                            ui::set(busy, false);
                        });
                    }),
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn pairing_code_comes_from_the_created_request() {
        let response: super::PairingResponse = serde_json::from_value(serde_json::json!({
            "request": {"requestId":"r","verificationCode":"ABCD1234","status":"pending"}
        }))
        .unwrap();
        assert_eq!(response.request.verification_code, "ABCD1234");
    }
}
