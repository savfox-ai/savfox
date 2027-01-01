use std::collections::HashMap;
use std::env;
use std::time::Duration;

use anyhow::{Result, anyhow};
use reqwest::ClientBuilder;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::time;

/// All phases of an MCP operation draw from one monotonic deadline.
pub(crate) struct RequestDeadline<'a> {
    label: &'a str,
    started: time::Instant,
    timeout: Option<Duration>,
}

impl<'a> RequestDeadline<'a> {
    pub(crate) fn new(label: &'a str, timeout: Option<Duration>) -> Self {
        Self {
            label,
            started: time::Instant::now(),
            timeout,
        }
    }

    pub(crate) async fn wait<T>(&self, phase: &str, work: impl Future<Output = T>) -> Result<T> {
        let started = time::Instant::now();
        let result = if let Some(timeout) = self.timeout {
            let remaining = timeout.saturating_sub(self.started.elapsed());
            if remaining.is_zero() {
                Err(anyhow!(
                    "timed out awaiting {} after {timeout:?} during {phase}",
                    self.label
                ))
            } else {
                time::timeout(remaining, work).await.map_err(|_| {
                    anyhow!(
                        "timed out awaiting {} after {timeout:?} during {phase}",
                        self.label
                    )
                })
            }
        } else {
            Ok(work.await)
        };
        tracing::debug!(method = self.label, phase, elapsed = ?started.elapsed(), "MCP request phase ended");
        result
    }
}

pub(crate) fn create_env_for_mcp_server(
    extra_env: Option<HashMap<String, String>>,
    env_vars: &[String],
) -> HashMap<String, String> {
    DEFAULT_ENV_VARS
        .iter()
        .copied()
        .chain(env_vars.iter().map(String::as_str))
        .filter_map(|var| env::var(var).ok().map(|value| (var.to_owned(), value)))
        .chain(extra_env.unwrap_or_default())
        .collect()
}

pub(crate) fn build_default_headers(
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();

    if let Some(static_headers) = http_headers {
        for (name, value) in static_headers {
            let header_name = match HeaderName::from_bytes(name.as_bytes()) {
                Ok(name) => name,
                Err(err) => {
                    tracing::warn!("invalid HTTP header name `{name}`: {err}");
                    continue;
                }
            };
            let header_value = match HeaderValue::from_str(value.as_str()) {
                Ok(value) => value,
                Err(err) => {
                    tracing::warn!("invalid HTTP header value for `{name}`: {err}");
                    continue;
                }
            };
            headers.insert(header_name, header_value);
        }
    }

    if let Some(env_headers) = env_http_headers {
        for (name, env_var) in env_headers {
            if let Ok(value) = env::var(&env_var) {
                if value.trim().is_empty() {
                    continue;
                }

                let header_name = match HeaderName::from_bytes(name.as_bytes()) {
                    Ok(name) => name,
                    Err(err) => {
                        tracing::warn!("invalid HTTP header name `{name}`: {err}");
                        continue;
                    }
                };

                let header_value = match HeaderValue::from_str(value.as_str()) {
                    Ok(value) => value,
                    Err(err) => {
                        tracing::warn!(
                            "invalid HTTP header value read from {env_var} for `{name}`: {err}"
                        );
                        continue;
                    }
                };
                headers.insert(header_name, header_value);
            }
        }
    }

    Ok(headers)
}

pub(crate) fn apply_default_headers(
    builder: ClientBuilder,
    default_headers: &HeaderMap,
) -> ClientBuilder {
    if default_headers.is_empty() {
        builder
    } else {
        builder.default_headers(default_headers.clone())
    }
}

#[cfg(unix)]
pub(crate) const DEFAULT_ENV_VARS: &[&str] = &[
    "HOME",
    "LOGNAME",
    "PATH",
    "SHELL",
    "USER",
    "__CF_USER_TEXT_ENCODING",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "TZ",
];

#[cfg(windows)]
pub(crate) const DEFAULT_ENV_VARS: &[&str] = &[
    // Core path resolution
    "PATH",
    "PATHEXT",
    // Shell and system roots
    "COMSPEC",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    // User context and profiles
    "USERNAME",
    "USERDOMAIN",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    // Program locations
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PROGRAMDATA",
    // App data and caches
    "LOCALAPPDATA",
    "APPDATA",
    // Temp locations
    "TEMP",
    "TMP",
    // Common shells/pwsh hints
    "POWERSHELL",
    "PWSH",
];

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[tokio::test]
    async fn create_env_honors_overrides() {
        let value = "custom".to_owned();
        let env =
            create_env_for_mcp_server(Some(HashMap::from([("TZ".into(), value.clone())])), &[]);
        assert_eq!(env.get("TZ"), Some(&value));
    }

    #[test]
    fn create_env_includes_additional_whitelisted_variables() {
        let (custom_var, value) = std::env::vars()
            .find(|(key, _)| !DEFAULT_ENV_VARS.contains(&key.as_str()))
            .expect("expected at least one non-default env var");
        let env = create_env_for_mcp_server(None, std::slice::from_ref(&custom_var));
        assert_eq!(env.get(&custom_var), Some(&value));
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[tokio::test]
    async fn one_deadline_covers_each_stage() {
        for phase in ["OAuth refresh", "RPC", "OAuth persistence"] {
            let deadline = RequestDeadline::new("tools/list", Some(Duration::from_millis(10)));
            let error = deadline
                .wait(phase, std::future::pending::<()>())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(phase));
            // Even a ready operation cannot start another full timeout window.
            assert!(deadline.wait("next", async {}).await.is_err());
        }
    }

    #[tokio::test]
    async fn expired_wait_does_not_abort_started_credential_write() {
        let deadline = RequestDeadline::new("tools/list", Some(Duration::from_millis(10)));
        let (finish, blocked) = tokio::sync::oneshot::channel();
        let (written, saved) = tokio::sync::oneshot::channel();
        let write = tokio::spawn(async move {
            let _ = blocked.await;
            let _ = written.send(());
        });
        assert!(deadline.wait("OAuth persistence", write).await.is_err());
        finish.send(()).unwrap();
        time::timeout(Duration::from_secs(1), saved)
            .await
            .unwrap()
            .unwrap();
    }
}
