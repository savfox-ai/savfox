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
