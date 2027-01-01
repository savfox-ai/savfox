use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::PathBuf;

use base64::Engine;

#[allow(dead_code)]
#[path = "src/utils/icons.rs"]
mod icons;

fn flatten(prefix: &str, table: toml::Table, entries: &mut BTreeMap<String, String>) {
    for (name, value) in table {
        let key = format!("{prefix}{name}");
        match value {
            toml::Value::String(text) => {
                assert!(
                    entries.insert(key.clone(), text).is_none(),
                    "duplicate translation {key}"
                );
            }
            toml::Value::Table(nested) => flatten(&format!("{key}."), nested, entries),
            _ => panic!("expected a string or table for translation {key}"),
        }
    }
}

fn main() {
    let mut generated = String::new();
    for (name, locale) in [("EN", "en"), ("ZH_CN", "zh-CN")] {
        let path = format!("locales/{locale}.toml");
        println!("cargo::rerun-if-changed={path}");
        let source = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut entries = BTreeMap::new();
        flatten(
            "",
            source.parse().unwrap_or_else(|e| panic!("{path}: {e}")),
            &mut entries,
        );
        writeln!(generated, "static {name}: &[(&str, &str)] = &[").unwrap();
        for (key, text) in entries {
            writeln!(generated, "    ({key:?}, {text:?}),").unwrap();
        }
        generated.push_str("];\n");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("translations.rs"), generated).unwrap();

    println!("cargo::rerun-if-changed=src/utils/icons.rs");
    let mut uris = String::new();
    for name in [
        "plus",
        "refresh-cw",
        "search",
        "x",
        "message-square",
        "menu",
        "settings",
    ] {
        let svg = icons::get_icon(name).unwrap_or_else(|| panic!("unknown icon {name}"));
        let encoded = base64::engine::general_purpose::STANDARD.encode(svg);
        let ident = name.replace('-', "_").to_ascii_uppercase();
        writeln!(
            uris,
            "pub(super) const {ident}: &str = \"data:image/svg+xml;base64,{encoded}\";"
        )
        .unwrap();
    }
    std::fs::write(out.join("session_icons.rs"), uris).unwrap();
}
