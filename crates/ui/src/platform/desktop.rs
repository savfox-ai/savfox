//! Native IPC is available only in authenticated Desktop views.
use glory::prelude::*;
use serde_json::{Value, json};

#[cfg(target_arch = "wasm32")]
use crate::ui;
use crate::ui::AppContext;

#[cfg(target_arch = "wasm32")]
fn snapshot() -> Option<Value> {
    let raw = js_sys::Reflect::get(&web_sys::window()?.into(), &"savfoxUpdate".into())
        .ok()?
        .as_string()?;
    let mut status: Value = serde_json::from_str(&raw).ok()?;
    status["previous_failure"] = json!(
        js_sys::Reflect::get(&web_sys::window()?.into(), &"savfoxUpdateFailed".into())
            .ok()?
            .as_bool()
    );
    Some(status)
}

pub(crate) fn available() -> bool {
    #[cfg(target_arch = "wasm32")]
    return snapshot().is_some();
    #[cfg(not(target_arch = "wasm32"))]
    false
}

pub(crate) fn watch_connection(ctx: &AppContext) {
    #[cfg(target_arch = "wasm32")]
    if available() {
        let connected = ctx.connected;
        ctx.scope.effect(move || {
            if connected.get() {
                send(json!("Connected"));
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = ctx;
}

pub(crate) fn manage() {
    send(json!("Manage"));
}

pub(crate) fn send(value: Value) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        if let Some(window) = web_sys::window()
            && let Ok(callback) = js_sys::Reflect::get(&window, &"savfoxDesktop".into())
            && let Some(callback) = callback.dyn_ref::<js_sys::Function>()
        {
            let payload = if value == "Connected" {
                "Connected".to_owned()
            } else {
                value.to_string()
            };
            let _ = callback.call1(&window, &payload.into());
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = value;
}

pub(crate) fn observe(ctx: &AppContext) -> Cage<Value> {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;
        let state = ctx.scope.cage(snapshot().unwrap_or_default());
        if let Some(window) = web_sys::window() {
            let listener = Closure::wrap(Box::new(move || {
                if let Some(next) = snapshot() {
                    ui::set(state, next);
                }
            }) as Box<dyn FnMut()>);
            let _ = window.add_event_listener_with_callback(
                "savfox:update",
                listener.as_ref().unchecked_ref(),
            );
            let _ = ctx.scope.on_cleanup(move || {
                let _ = window.remove_event_listener_with_callback(
                    "savfox:update",
                    listener.as_ref().unchecked_ref(),
                );
            });
        }
        state
    }
    #[cfg(not(target_arch = "wasm32"))]
    ctx.scope.cage(Value::Null)
}
