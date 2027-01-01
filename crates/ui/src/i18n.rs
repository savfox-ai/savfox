/// Supported locales.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Locale {
    #[default]
    En,
    ZhCn,
}

impl Locale {
    /// All supported locales.
    pub const ALL: &[Locale] = &[Locale::En, Locale::ZhCn];

    /// BCP 47 language tag.
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    /// Human-readable label in the locale's own language.
    pub fn label(self) -> &'static str {
        match self {
            Self::En => "EN",
            Self::ZhCn => "中文",
        }
    }

    /// Parse a BCP 47 tag (or prefix) into a [`Locale`].
    pub fn from_code(code: &str) -> Self {
        let lower = code.to_lowercase();
        if lower.starts_with("zh") {
            Self::ZhCn
        } else {
            Self::En
        }
    }
}

// ── Translation storage ─────────────────────────────────────────────────

include!(concat!(env!("OUT_DIR"), "/translations.rs"));

/// The build script emits tables sorted by the flattened translation key.
pub fn t(locale: Locale, key: &str) -> String {
    let entries = match locale {
        Locale::En => EN,
        Locale::ZhCn => ZH_CN,
    };
    match entries.binary_search_by_key(&key, |&(name, _)| name) {
        Ok(index) => entries[index].1.to_owned(),
        Err(_) => key.to_owned(),
    }
}

/// Look up a translation key and replace `{name}` placeholders.
pub fn t_args(locale: Locale, key: &str, args: &[(&str, &str)]) -> String {
    let mut result = t(locale, key);
    for (name, value) in args {
        result = result.replace(&format!("{{{name}}}"), value);
    }
    result
}

// ── Locale persistence (localStorage) ───────────────────────────────────

#[cfg(target_arch = "wasm32")]
const STORAGE_KEY: &str = "savfox_locale";

/// Detect the initial locale: localStorage → browser language → English.
pub fn detect_locale() -> Locale {
    if let Some(saved) = read_saved_locale() {
        return Locale::from_code(&saved);
    }
    if let Some(lang) = browser_language() {
        return Locale::from_code(&lang);
    }
    Locale::default()
}

/// Persist the locale choice to localStorage.
pub fn save_locale(locale: Locale) {
    #[cfg(not(target_arch = "wasm32"))]
    let _ = locale;
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(storage) = web_sys::window()
            .and_then(|w| w.local_storage().ok())
            .flatten()
        {
            let _ = storage.set_item(STORAGE_KEY, locale.code());
        }
    }
}

fn read_saved_locale() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|w| w.local_storage().ok())
            .flatten()
            .and_then(|s| s.get_item(STORAGE_KEY).ok())
            .flatten()
            .filter(|v| !v.is_empty())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

fn browser_language() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window().and_then(|w| w.navigator().language())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_translations_preserve_labels_placeholders_and_missing_keys() {
        assert_eq!(t(Locale::En, "auth.connect"), "Connect");
        assert_eq!(t(Locale::ZhCn, "auth.connect"), "连接");
        assert_eq!(
            t_args(Locale::ZhCn, "time.minutes_ago", &[("count", "5")]),
            "5 分钟前"
        );
        assert_eq!(t(Locale::En, "missing.key"), "missing.key");
        for entries in [EN, ZH_CN] {
            assert!(entries.windows(2).all(|pair| pair[0].0 < pair[1].0));
        }
    }
}
