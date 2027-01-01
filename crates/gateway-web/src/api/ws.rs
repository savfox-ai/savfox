use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use futures::channel::oneshot;
use glory::Cage;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{MessageEvent, WebSocket};

use super::types::JsonRpcError;

type HmacSha256 = Hmac<Sha256>;

// ── localStorage helpers ────────────────────────────────────────────

pub fn get_token() -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    return None;
    #[cfg(target_arch = "wasm32")]
    {
        let window = web_sys::window()?;
        if let Ok(value) = js_sys::Reflect::get(&window, &"savfoxDesktopToken".into())
            && let Some(token) = value.as_string()
        {
            return Some(token);
        }
        window
            .local_storage()
            .ok()??
            .get_item("savfox_token")
            .ok()?
    }
}

pub fn set_token(token: &str) {
    if let Some(storage) = web_sys::window()
        .and_then(|w| w.local_storage().ok())
        .flatten()
    {
        let _ = storage.set_item("savfox_token", token);
    }
}

pub fn clear_token() {
    if let Some(storage) = web_sys::window()
        .and_then(|w| w.local_storage().ok())
        .flatten()
    {
        let _ = storage.remove_item("savfox_token");
    }
}

// ── Notification handler type ───────────────────────────────────────

type NotificationHandler = (u64, Rc<dyn Fn(Value)>);

// ── WebSocket JSON-RPC client ───────────────────────────────────────

#[derive(Clone)]
pub struct WsRpc {
    inner: Rc<WsRpcInner>,
}

impl PartialEq for WsRpc {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Default for WsRpc {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum number of consecutive reconnection attempts before giving up.
const MAX_RECONNECT_ATTEMPTS: u32 = 20;
const PROTOCOL_VERSION: u32 = 1;

struct WsRpcInner {
    ws: RefCell<Option<WebSocket>>,
    authenticated: Cell<bool>,
    connect_waiters: RefCell<Vec<oneshot::Sender<()>>>,
    next_id: Cell<u64>,
    next_subscription: Cell<u64>,
    pending: RefCell<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    notification_handlers: RefCell<HashMap<String, Vec<NotificationHandler>>>,
    reconnect_delay: Cell<u32>,
    reconnect_attempts: Cell<u32>,
    reconnect_scheduled: Cell<bool>,
    manual_disconnect: Cell<bool>,
    closures: RefCell<Vec<JsValue>>,
}

impl WsRpcInner {
    fn mark_connected(&self) {
        self.authenticated.set(true);
        for waiter in self.connect_waiters.take() {
            let _ = waiter.send(());
        }
    }
}

/// Retiring a page cancels its awaiting task. Remove the corresponding sender
/// immediately even if a server never returns the abandoned request.
struct PendingRequest {
    inner: Weak<WsRpcInner>,
    id: u64,
}
impl Drop for PendingRequest {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.pending.borrow_mut().remove(&self.id);
        }
    }
}

impl WsRpc {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(WsRpcInner {
                ws: RefCell::new(None),
                authenticated: Cell::new(false),
                connect_waiters: RefCell::default(),
                next_id: Cell::new(1),
                next_subscription: Cell::new(1),
                pending: RefCell::new(HashMap::new()),
                notification_handlers: RefCell::new(HashMap::new()),
                reconnect_delay: Cell::new(1000),
                reconnect_attempts: Cell::new(0),
                reconnect_scheduled: Cell::new(false),
                manual_disconnect: Cell::new(false),
                closures: RefCell::new(Vec::new()),
            }),
        }
    }

    /// Register a handler for server-push notifications (messages with `method` but no `id`).
    pub fn on_notification(&self, method: &str, handler: impl Fn(Value) + 'static) {
        self.subscribe(method, handler);
    }

    pub fn subscribe(&self, method: &str, handler: impl Fn(Value) + 'static) -> u64 {
        let id = self.inner.next_subscription.get();
        self.inner.next_subscription.set(id.wrapping_add(1));
        self.inner
            .notification_handlers
            .borrow_mut()
            .entry(method.to_string())
            .or_default()
            .push((id, Rc::new(handler)));
        id
    }

    /// Register a mutable handler for server-push notifications.
    pub fn on_notification_mut(&self, method: &str, handler: impl FnMut(Value) + 'static) {
        // Use RefCell to allow FnMut in Fn context
        let handler = std::cell::RefCell::new(handler);
        self.subscribe(method, move |v| {
            if let Ok(mut h) = handler.try_borrow_mut() {
                h(v);
            }
        });
    }

    pub fn connected(&self) -> bool {
        self.inner.authenticated.get()
            && self
                .inner
                .ws
                .borrow()
                .as_ref()
                .map(|ws| ws.ready_state() == WebSocket::OPEN)
                .unwrap_or(false)
    }

    /// Wait across transient reconnects, up to the original five-second limit.
    pub async fn wait_connected(&self) {
        if self.connected() || self.inner.manual_disconnect.get() {
            return;
        }
        let ready = self.connection_waiter();
        let _ = futures::future::select(ready, Box::pin(crate::utils::sleep_ms(5000))).await;
    }

    fn connection_waiter(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let mut waiters = self.inner.connect_waiters.borrow_mut();
        waiters.retain(|sender| !sender.is_canceled());
        waiters.push(tx);
        rx
    }

    fn schedule_reconnect(&self, connected_signal: Cage<bool>, reconnect_epoch: Cage<u64>) {
        if self.inner.manual_disconnect.get() || self.inner.reconnect_scheduled.get() {
            return;
        }

        // Give up after too many consecutive failures.
        let attempts = self.inner.reconnect_attempts.get() + 1;
        self.inner.reconnect_attempts.set(attempts);
        if attempts > MAX_RECONNECT_ATTEMPTS {
            web_sys::console::warn_1(
                &format!("WebSocket: giving up after {MAX_RECONNECT_ATTEMPTS} reconnect attempts")
                    .into(),
            );
            crate::ui::set(connected_signal, false);
            return;
        }

        crate::ui::set(connected_signal, false);
        let base_delay = self.inner.reconnect_delay.get();
        // Add jitter (±25%) to prevent thundering-herd when multiple clients reconnect.
        let jitter = (js_sys::Math::random() * 0.5 - 0.25) * base_delay as f64;
        let delay = (base_delay as f64 + jitter).max(500.0) as u32;
        self.inner.reconnect_delay.set((base_delay * 2).min(30_000));
        self.inner.reconnect_scheduled.set(true);

        let sc = self.clone();
        let reconnect = Closure::once(move || {
            sc.inner.reconnect_scheduled.set(false);
            if sc.inner.manual_disconnect.get() {
                return;
            }
            sc.connect(connected_signal, reconnect_epoch);
        });

        if let Some(w) = web_sys::window() {
            let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(
                reconnect.as_ref().unchecked_ref(),
                delay as i32,
            );
            reconnect.forget();
        } else {
            self.inner.reconnect_scheduled.set(false);
        }
    }

    pub fn connect(&self, connected_signal: Cage<bool>, reconnect_epoch: Cage<u64>) {
        self.inner.manual_disconnect.set(false);

        // Don't reconnect if already open or connecting.
        if let Some(ws) = self.inner.ws.borrow().as_ref() {
            let state = ws.ready_state();
            if state == WebSocket::OPEN || state == WebSocket::CONNECTING {
                return;
            }
        }

        self.inner.authenticated.set(false);

        let window = match web_sys::window() {
            Some(w) => w,
            None => return,
        };
        let location = window.location();
        let protocol = if location.protocol().unwrap_or_default() == "https:" {
            "wss:"
        } else {
            "ws:"
        };
        let host = location.host().unwrap_or_default();
        let url = window
            .local_storage()
            .ok()
            .flatten()
            .and_then(|storage| storage.get_item("savfox_gateway_url").ok().flatten())
            .filter(|_| !crate::pages::desktop::available())
            .filter(|url| url.starts_with("wss://") || url.starts_with("ws://"))
            .unwrap_or_else(|| format!("{protocol}//{host}/ws"));

        let ws = match WebSocket::new(&url) {
            Ok(ws) => ws,
            Err(_) => {
                self.schedule_reconnect(connected_signal, reconnect_epoch);
                return;
            }
        };

        self.inner.closures.borrow_mut().clear();

        // onopen
        let inner = self.inner.clone();
        let on_open = Closure::wrap(Box::new(move || {
            inner.authenticated.set(false);
        }) as Box<dyn FnMut()>);
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        self.inner
            .closures
            .borrow_mut()
            .push(on_open.into_js_value());

        // onmessage
        let inner = self.inner.clone();
        let ws_auth = ws.clone();
        let on_message_connected = connected_signal;
        let on_message_epoch = reconnect_epoch;
        let on_message = Closure::wrap(Box::new(move |e: MessageEvent| {
            let data = e.data();
            if let Some(text) = data.as_string() {
                let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                    return;
                };
                if let Some(frame_type) = frame.get("type").and_then(Value::as_str) {
                    match frame_type {
                        "connectChallenge" => {
                            let Some(nonce) = frame.get("nonce").and_then(Value::as_str) else {
                                web_sys::console::warn_1(
                                    &"WebSocket auth challenge did not include a nonce".into(),
                                );
                                ws_auth.close().ok();
                                return;
                            };
                            let Some(token) = get_token() else {
                                web_sys::console::warn_1(
                                    &"WebSocket auth token is not available".into(),
                                );
                                ws_auth.close().ok();
                                return;
                            };
                            match challenge_signature(&token, nonce) {
                                Ok(signature) => {
                                    let connect = serde_json::json!({
                                        "type": "connect",
                                        "token": signature,
                                        "client_info": {
                                            "name": "savfox-gateway-glory",
                                            "version": env!("CARGO_PKG_VERSION"),
                                            "platform": "web",
                                        },
                                        "min_protocol": PROTOCOL_VERSION,
                                        "max_protocol": PROTOCOL_VERSION,
                                        "role": "operator",
                                    });
                                    if let Err(err) = ws_auth.send_with_str(&connect.to_string()) {
                                        web_sys::console::warn_1(
                                            &format!(
                                                "WebSocket auth connect frame failed: {err:?}"
                                            )
                                            .into(),
                                        );
                                        ws_auth.close().ok();
                                    }
                                }
                                Err(err) => {
                                    web_sys::console::warn_1(
                                        &format!("WebSocket auth signing failed: {err}").into(),
                                    );
                                    ws_auth.close().ok();
                                }
                            }
                            return;
                        }
                        "connected" => {
                            inner.mark_connected();
                            inner.reconnect_delay.set(1000);
                            inner.reconnect_attempts.set(0);
                            inner.reconnect_scheduled.set(false);
                            crate::ui::set(on_message_connected, true);
                            let _ = on_message_epoch.try_revise(|epoch| *epoch += 1);
                            crate::ui::flush();
                            return;
                        }
                        "error" => {
                            if frame.get("code").and_then(Value::as_i64) == Some(401) {
                                clear_token();
                                if let Some(w) = web_sys::window() {
                                    w.location().reload().ok();
                                }
                            }
                            web_sys::console::warn_1(
                                &format!("WebSocket gateway error: {frame}").into(),
                            );
                            ws_auth.close().ok();
                            return;
                        }
                        _ => {}
                    }
                }

                if frame.get("id").is_some() {
                    if let Some((numeric_id, result)) = response(frame)
                        && let Some(tx) = inner.pending.borrow_mut().remove(&numeric_id)
                    {
                        if tx.send(result).is_err() {
                            web_sys::console::warn_1(
                                &format!(
                                    "WsRpc: response for id {numeric_id} dropped (caller gone)"
                                )
                                .into(),
                            );
                        }
                    }
                } else if let Some((method, params)) = notification(frame) {
                    // Server-push notification (has `method` but no `id`).
                    if matches!(method.as_str(), "system.disconnected" | "system.kicked") {
                        inner.manual_disconnect.set(true);
                    }
                    let handlers = inner.notification_handlers.borrow().get(&method).cloned();
                    if let Some(list) = handlers {
                        let last = list.len().saturating_sub(1);
                        for (i, (_, handler)) in list.iter().enumerate() {
                            if i == last {
                                // Last handler takes ownership, avoiding a final clone.
                                handler(params);
                                break;
                            }
                            handler(params.clone());
                        }
                    }
                }
            }
        }) as Box<dyn FnMut(MessageEvent)>);
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        self.inner
            .closures
            .borrow_mut()
            .push(on_message.into_js_value());

        // onclose
        let self_clone = self.clone();
        let on_close_connected = connected_signal;
        let on_close_epoch = reconnect_epoch;
        let on_close = Closure::wrap(Box::new(move || {
            self_clone.inner.authenticated.set(false);
            crate::ui::set(on_close_connected, false);
            // Reject all pending requests.
            for (_, tx) in self_clone.inner.pending.borrow_mut().drain() {
                let _ = tx.send(Err("Connection closed".into()));
            }
            self_clone.schedule_reconnect(on_close_connected, on_close_epoch);
        }) as Box<dyn FnMut()>);
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        self.inner
            .closures
            .borrow_mut()
            .push(on_close.into_js_value());

        // onerror – just close so the onclose handler can reconnect.
        let ws_err = ws.clone();
        let on_error = Closure::wrap(Box::new(move || {
            ws_err.close().ok();
        }) as Box<dyn FnMut()>);
        ws.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        self.inner
            .closures
            .borrow_mut()
            .push(on_error.into_js_value());

        *self.inner.ws.borrow_mut() = Some(ws);
    }

    pub fn disconnect(&self) {
        self.inner.manual_disconnect.set(true);
        self.inner.connect_waiters.borrow_mut().clear();
        self.inner.reconnect_scheduled.set(false);
        self.inner.authenticated.set(false);
        for (_, sender) in self.inner.pending.borrow_mut().drain() {
            let _ = sender.send(Err("Connection closed".into()));
        }
        if let Some(ws) = self.inner.ws.borrow_mut().take() {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onclose(None);
            ws.set_onerror(None);
            ws.close().ok();
        }
        self.inner.closures.borrow_mut().clear();
    }

    pub async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<T, String> {
        let id = self.inner.next_id.get();
        self.inner.next_id.set(id + 1);

        let (tx, rx) = oneshot::channel();
        self.inner.pending.borrow_mut().insert(id, tx);
        let _pending = PendingRequest {
            inner: Rc::downgrade(&self.inner),
            id,
        };

        // Send within a limited borrow scope.
        {
            let ws_guard = self.inner.ws.borrow();
            let ws = ws_guard.as_ref().ok_or_else(|| {
                self.inner.pending.borrow_mut().remove(&id);
                "WebSocket not connected".to_string()
            })?;
            if ws.ready_state() != WebSocket::OPEN {
                self.inner.pending.borrow_mut().remove(&id);
                return Err("WebSocket not connected".into());
            }

            let request = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });

            ws.send_with_str(&serde_json::to_string(&request).map_err(|e| e.to_string())?)
                .map_err(|e| {
                    self.inner.pending.borrow_mut().remove(&id);
                    format!("{e:?}")
                })?;
        }

        // Pairing must leave its busy state even when the connection remains
        // open but the gateway never answers. Late replies are discarded.
        let result = if method.starts_with("channels.arkret.") {
            match futures::future::select(rx, Box::pin(crate::utils::sleep_ms(30_000))).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right(((), _)) => {
                    self.inner.pending.borrow_mut().remove(&id);
                    return Err(format!("{method} timed out after 30 seconds"));
                }
            }
        } else {
            rx.await
        };
        let result = result.map_err(|_| "Channel closed".to_string())??;
        serde_json::from_value(result).map_err(|e| e.to_string())
    }

    /// Send a fire-and-forget notification (no id, no response expected).
    pub fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let ws_guard = self.inner.ws.borrow();
        let ws = ws_guard.as_ref().ok_or("WebSocket not connected")?;
        if ws.ready_state() != WebSocket::OPEN {
            return Err("WebSocket not connected".into());
        }

        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        ws.send_with_str(&serde_json::to_string(&notification).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{e:?}"))
    }

    /// Remove a notification handler for a method.
    pub fn off_notification(&self, method: &str) {
        self.inner.notification_handlers.borrow_mut().remove(method);
    }

    pub fn unsubscribe(&self, method: &str, id: u64) {
        let mut handlers = self.inner.notification_handlers.borrow_mut();
        if let Some(list) = handlers.get_mut(method) {
            list.retain(|(subscription, _)| *subscription != id);
            if list.is_empty() {
                handlers.remove(method);
            }
        }
    }
}

fn challenge_signature(token: &str, nonce: &str) -> Result<String, String> {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes()).map_err(|e| e.to_string())?;
    mac.update(nonce.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

// Move large results and stream payloads out of the parsed envelope.
fn response(frame: Value) -> Option<(u64, Result<Value, String>)> {
    let Value::Object(mut fields) = frame else {
        return None;
    };
    let id = fields.get("id")?.as_u64()?;
    let result = match fields.remove("error") {
        None | Some(Value::Null) => Ok(fields.remove("result").unwrap_or(Value::Null)),
        Some(error) => Err(serde_json::from_value::<JsonRpcError>(error).ok()?.message),
    };
    Some((id, result))
}

fn notification(frame: Value) -> Option<(String, Value)> {
    let Value::Object(mut fields) = frame else {
        return None;
    };
    if fields.contains_key("id") {
        return None;
    }
    let Value::String(method) = fields.remove("method").or_else(|| fields.remove("event"))? else {
        return None;
    };
    let params = fields
        .remove("params")
        .or_else(|| fields.remove("payload"))
        .unwrap_or(Value::Null);
    Some((method, params))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn gateway_events_and_jsonrpc_notifications_share_dispatch() {
        assert_eq!(
            super::notification(
                json!({"type":"event","event":"agent.stream","payload":{"delta":"hello"}})
            ),
            Some(("agent.stream".into(), json!({"delta":"hello"})))
        );
        assert_eq!(
            super::notification(json!({"method":"agent.stream","params":{"delta":"hello"}})),
            Some(("agent.stream".into(), json!({"delta":"hello"})))
        );
        assert!(super::notification(json!({"id":1,"method":"request"})).is_none());
    }

    #[test]
    fn rpc_responses_preserve_results_errors_and_numeric_id_rules() {
        use super::response;
        assert_eq!(
            response(json!({"id": 4, "result": [1,2]})),
            Some((4, Ok(json!([1, 2]))))
        );
        assert_eq!(
            response(json!({"id": 0, "error": null})),
            Some((0, Ok(json!(null))))
        );
        assert_eq!(
            response(json!({"id": 7, "error":{"code":-1, "message":"failed"}})),
            Some((7, Err("failed".into())))
        );
        assert!(response(json!({"id":"1","result":true})).is_none());
        assert!(response(json!({"id":2,"error":{}})).is_none());
        assert!(super::notification(json!({"id": null,"event":"ignored"})).is_none());
    }

    #[test]
    fn authentication_wakes_all_live_waiters_and_disconnect_cancels_them() {
        let rpc = super::WsRpc::new();
        drop(rpc.connection_waiter());
        let mut first = rpc.connection_waiter();
        let mut second = rpc.connection_waiter();
        assert_eq!(rpc.inner.connect_waiters.borrow().len(), 2);
        rpc.inner.mark_connected();
        assert_eq!(first.try_recv(), Ok(Some(())));
        assert_eq!(second.try_recv(), Ok(Some(())));
        assert!(rpc.inner.connect_waiters.borrow().is_empty());
        let mut next = rpc.connection_waiter();
        rpc.disconnect();
        assert!(next.try_recv().is_err());
    }

    #[test]
    fn cancelled_calls_and_manual_disconnect_retire_pending_requests() {
        let rpc = super::WsRpc::new();
        let (sender, _receiver) = futures::channel::oneshot::channel();
        rpc.inner.pending.borrow_mut().insert(1, sender);
        drop(super::PendingRequest {
            inner: std::rc::Rc::downgrade(&rpc.inner),
            id: 1,
        });
        assert!(rpc.inner.pending.borrow().is_empty());
        let (sender, mut receiver) = futures::channel::oneshot::channel();
        rpc.inner.pending.borrow_mut().insert(2, sender);
        rpc.disconnect();
        assert_eq!(
            receiver.try_recv().unwrap(),
            Some(Err("Connection closed".into()))
        );
        assert!(rpc.inner.pending.borrow().is_empty());
    }
}
