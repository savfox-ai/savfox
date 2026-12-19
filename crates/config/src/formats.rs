//! Decode configuration files without running the engine or loading provider state.
use std::io;
use std::path::Path;

use toml::Value as TomlValue;

/// Decode JSON, YAML or TOML according to the filename. Callers supply the
/// TOML error adapter so they can preserve source spans in diagnostics.
pub fn parse_config_file_content(
    config_file: &Path,
    contents: &str,
    toml_error: impl FnOnce(toml::de::Error) -> io::Error,
) -> io::Result<TomlValue> {
    match config_file.extension().and_then(|ext| ext.to_str()) {
        Some("json") => {
            let json_value: serde_json::Value = serde_json::from_str(contents).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Error parsing JSON config file {}: {err}",
                        config_file.display()
                    ),
                )
            })?;
            Ok(json_to_toml_value(&json_value))
        }
        Some("yaml" | "yml") => {
            let yaml_value: serde_json::Value =
                serde_saphyr::from_str(contents).map_err(|err| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "Error parsing YAML config file {}: {err}",
                            config_file.display()
                        ),
                    )
                })?;
            Ok(json_to_toml_value(&yaml_value))
        }
        _ => toml::from_str(contents).map_err(toml_error),
    }
}

fn json_to_toml_value(value: &serde_json::Value) -> TomlValue {
    match value {
        serde_json::Value::Null => TomlValue::String(String::new()),
        serde_json::Value::Bool(value) => TomlValue::Boolean(*value),
        serde_json::Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                TomlValue::Integer(value)
            } else if let Some(value) = number.as_u64() {
                if value > i64::MAX as u64 {
                    TomlValue::String(value.to_string())
                } else {
                    TomlValue::Integer(value as i64)
                }
            } else if let Some(value) = number.as_f64() {
                TomlValue::Float(value)
            } else {
                TomlValue::String(number.to_string())
            }
        }
        serde_json::Value::String(value) => TomlValue::String(value.clone()),
        serde_json::Value::Array(values) => {
            TomlValue::Array(values.iter().map(json_to_toml_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut table = toml::map::Map::new();
            for (key, value) in map {
                table.insert(key.clone(), json_to_toml_value(value));
            }
            TomlValue::Table(table)
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn parse(path: &str, input: &str) -> io::Result<TomlValue> {
        parse_config_file_content(Path::new(path), input, |err| {
            io::Error::new(io::ErrorKind::InvalidData, err)
        })
    }

    #[test]
    fn formats_agree_on_nested_settings() -> io::Result<()> {
        let expected = parse("config.toml", "[agent]\nenabled = true\nports = [1, 2]")?;
        assert_eq!(
            parse("config.json", r#"{"agent":{"enabled":true,"ports":[1,2]}}"#)?,
            expected
        );
        for name in ["config.yaml", "config.yml"] {
            assert_eq!(
                parse(name, "agent:\n  enabled: true\n  ports: [1, 2]")?,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn preserves_unsigned_overflow_and_null_conventions() -> io::Result<()> {
        let value = parse("config.json", r#"{"id":18446744073709551615,"empty":null}"#)?;
        assert_eq!(value["id"].as_str(), Some("18446744073709551615"));
        assert_eq!(value["empty"].as_str(), Some(""));
        Ok(())
    }

    #[test]
    fn reports_the_source_path_on_invalid_json() {
        let err = parse("bad.json", "{").expect_err("incomplete JSON");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("bad.json"));
    }
}
