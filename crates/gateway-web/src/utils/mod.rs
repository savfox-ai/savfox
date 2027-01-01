pub mod deep_link;

/// Dropping a losing timeout race or a page task also cancels its JS timer.
pub async fn sleep_ms(ms: i32) {
    use wasm_bindgen::JsCast;

    struct Timeout(web_sys::Window, i32);
    impl Drop for Timeout {
        fn drop(&mut self) {
            self.0.clear_timeout_with_handle(self.1);
        }
    }

    let Some(window) = web_sys::window() else {
        return;
    };
    let (tx, rx) = futures::channel::oneshot::channel();
    let cb = wasm_bindgen::prelude::Closure::once(move || {
        let _ = tx.send(());
    });
    if let Ok(id) = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), ms)
    {
        // Clear the timer before dropping the callback it references.
        let _timer = Timeout(window, id);
        let _ = rx.await;
    }
}

pub mod download;
pub mod files;
pub mod icons;
pub mod model_visibility;
pub mod notifications;
pub mod provider_catalog;
pub mod provider_registry;
pub mod storage;
pub mod text;
pub mod time;
