use std::io;
use std::time::Duration;

use reqwest::StatusCode;
use serde::de::{
    Deserializer, {self},
};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::pkce::PkceCodes;
use crate::server::ServerOptions;

const MAX_DEVICE_CODE_SECS: u64 = 15 * 60;
const ANSI_BLUE: &str = "\x1b[94m";
const ANSI_GRAY: &str = "\x1b[90m";
const ANSI_RESET: &str = "\x1b[0m";

#[derive(Debug, Clone)]
pub struct DeviceCode {
    pub verification_url: String,
    pub user_code: String,
    device_auth_id: String,
    interval: u64,
    deadline: Instant,
}

#[derive(Deserialize)]
struct UserCodeResp {
    device_auth_id: String,
    #[serde(alias = "user_code", alias = "usercode")]
    user_code: String,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    interval: u64,
    #[serde(default = "default_validity", deserialize_with = "deserialize_seconds")]
    expires_in: u64,
}

#[derive(Serialize)]
struct UserCodeReq {
    client_id: String,
}

#[derive(Serialize)]
struct TokenPollReq {
    device_auth_id: String,
    user_code: String,
}

fn default_validity() -> u64 {
    MAX_DEVICE_CODE_SECS
}

fn deserialize_seconds<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Seconds {
        Number(u64),
        Text(String),
    }
    match Seconds::deserialize(deserializer)? {
        Seconds::Number(seconds) => Ok(seconds),
        Seconds::Text(value) => value.trim().parse().map_err(de::Error::custom),
    }
}

#[derive(Deserialize)]
struct CodeSuccessResp {
    authorization_code: String,
    code_challenge: String,
    code_verifier: String,
}

/// Request the user code and polling interval.
async fn request_user_code(
    client: &reqwest::Client,
    auth_base_url: &str,
    client_id: &str,
) -> std::io::Result<UserCodeResp> {
    let url = format!("{auth_base_url}/deviceauth/usercode");
    let body = serde_json::to_string(&UserCodeReq {
        client_id: client_id.to_owned(),
    })
    .map_err(std::io::Error::other)?;
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(std::io::Error::other)?;

    if !resp.status().is_success() {
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "device code login is not enabled for this Savfox server. Use the browser login or verify the server URL.",
            ));
        }

        return Err(std::io::Error::other(format!(
            "device code request failed with status {status}"
        )));
    }

    let body = resp.text().await.map_err(std::io::Error::other)?;
    serde_json::from_str(&body).map_err(std::io::Error::other)
}

/// Poll token endpoint until a code is issued or timeout occurs.
async fn poll_for_token(
    client: &reqwest::Client,
    auth_base_url: &str,
    code: &DeviceCode,
) -> std::io::Result<CodeSuccessResp> {
    let url = format!("{auth_base_url}/deviceauth/token");
    let body = serde_json::to_string(&TokenPollReq {
        device_auth_id: code.device_auth_id.clone(),
        user_code: code.user_code.clone(),
    })
    .map_err(io::Error::other)?;
    poll_until(code.deadline, code.interval, || async {
        let resp = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(body.clone())
            .send()
            .await
            .map_err(io::Error::other)?;
        match resp.status() {
            status if status.is_success() => resp.json().await.map(Some).map_err(io::Error::other),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Ok(None),
            status => Err(io::Error::other(format!(
                "device auth failed with status {status}"
            ))),
        }
    })
    .await
}

// The request future includes reading the body. Check the boundary explicitly:
// an immediately ready future may win a race with an expired Tokio timeout.
async fn poll_until<F: Future<Output = io::Result<Option<CodeSuccessResp>>>>(
    deadline: Instant,
    interval: u64,
    mut request: impl FnMut() -> F,
) -> io::Result<CodeSuccessResp> {
    let interval = Duration::from_secs(interval.clamp(1, 60));
    while Instant::now() < deadline {
        let Ok(result) = timeout_at(deadline, request()).await else {
            break;
        };
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if let Some(code) = result? {
            return Ok(code);
        }
        sleep_until(deadline.min(now + interval)).await;
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "device code expired before authorization completed",
    ))
}

impl DeviceCode {
    /// The remaining polling budget is shared by all copies of this code.
    #[must_use]
    pub fn remaining_seconds(&self) -> u64 {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
    }
}

fn print_device_code_prompt(verification_url: &str, code: &str, seconds: u64) {
    let version = env!("CARGO_PKG_VERSION");
    println!(
        "\nWelcome to Savfox [v{ANSI_GRAY}{version}{ANSI_RESET}]\n{ANSI_GRAY} command-line coding agent{ANSI_RESET}\n\
\nFollow these steps to sign in with ChatGPT using device code authorization:\n\
\n1. Open this link in your browser and sign in to your account\n   {ANSI_BLUE}{verification_url}{ANSI_RESET}\n\
\n2. Enter this one-time code {ANSI_GRAY}(expires in {seconds}s){ANSI_RESET}\n   {ANSI_BLUE}{code}{ANSI_RESET}\n\
\n{ANSI_GRAY}Device codes are a common phishing target. Never share this code.{ANSI_RESET}\n",
    );
}

pub async fn request_device_code(opts: &ServerOptions) -> std::io::Result<DeviceCode> {
    let client = savfox_core::default_client::try_build_reqwest_client()?;
    let base_url = opts.issuer.trim_end_matches('/');
    let api_base_url = format!("{base_url}/api/accounts");
    let started = Instant::now();
    let uc = request_user_code(&client, &api_base_url, &opts.client_id).await?;
    Ok(issued_code(base_url, started, uc))
}

fn issued_code(base_url: &str, started: Instant, uc: UserCodeResp) -> DeviceCode {
    DeviceCode {
        verification_url: format!("{base_url}/codex/device"),
        user_code: uc.user_code,
        device_auth_id: uc.device_auth_id,
        interval: uc.interval,
        deadline: started + Duration::from_secs(uc.expires_in.min(MAX_DEVICE_CODE_SECS)),
    }
}

pub async fn complete_device_code_login(
    opts: ServerOptions,
    device_code: DeviceCode,
) -> std::io::Result<()> {
    let client = savfox_core::default_client::try_build_reqwest_client()?;
    let base_url = opts.issuer.trim_end_matches('/');
    let api_base_url = format!("{base_url}/api/accounts");

    let code_resp = poll_for_token(&client, &api_base_url, &device_code).await?;

    let pkce = PkceCodes {
        code_verifier: code_resp.code_verifier,
        code_challenge: code_resp.code_challenge,
    };
    let redirect_uri = format!("{base_url}/deviceauth/callback");

    let tokens = crate::server::exchange_code_for_tokens(
        base_url,
        &opts.client_id,
        &redirect_uri,
        &pkce,
        &code_resp.authorization_code,
    )
    .await
    .map_err(|err| std::io::Error::other(format!("device code exchange failed: {err}")))?;

    if let Err(message) = crate::server::ensure_workspace_allowed(
        opts.forced_chatgpt_workspace_id.as_deref(),
        &tokens.id_token,
    ) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    }

    crate::server::persist_tokens_async(
        &opts.savfox_home,
        None,
        tokens.id_token,
        tokens.access_token,
        tokens.refresh_token,
        opts.cli_auth_credentials_store_mode,
    )
    .await
}

/// Full device code login flow.
pub async fn run_device_code_login(opts: ServerOptions) -> std::io::Result<()> {
    let device_code = request_device_code(&opts).await?;
    print_device_code_prompt(
        &device_code.verification_url,
        &device_code.user_code,
        device_code.remaining_seconds(),
    );
    complete_device_code_login(opts, device_code).await
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn server_lifetime_bounds_the_original_deadline_even_if_the_body_was_delayed() {
        for (expires_in, expected) in [
            (Some(serde_json::json!("7")), 5),
            (Some(serde_json::json!(7)), 5),
            (Some(serde_json::json!(0)), 0),
            (Some(serde_json::json!(u64::MAX)), 898),
            (None, 898),
        ] {
            let mut response =
                serde_json::json!({"device_auth_id":"test", "user_code":"test", "interval":1});
            if let Some(ttl) = expires_in {
                response["expires_in"] = ttl;
            }
            let started = Instant::now();
            tokio::time::advance(Duration::from_secs(2)).await;
            let code = issued_code(
                "test",
                started,
                serde_json::from_value(response).expect("device response"),
            );
            assert_eq!(code.remaining_seconds(), expected);
            tokio::time::advance(Duration::from_secs(expected)).await;
            let result = poll_until(code.deadline, code.interval, || async {
                panic!("expired code must not be polled")
            })
            .await;
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clamps_zero_and_does_not_poll_at_expiry() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(2);
        let mut times = Vec::new();
        let result = poll_until(deadline, 0, || {
            times.push(start.elapsed());
            std::future::ready(Ok(None))
        })
        .await;
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
        assert_eq!(times, [Duration::ZERO, Duration::from_secs(1)]);
        assert_eq!(Instant::now(), deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_body_and_oversized_interval_share_one_budget() {
        for pending in [false, true] {
            let deadline = Instant::now() + Duration::from_secs(3);
            let result = poll_until(deadline, u64::MAX, || async {
                if pending {
                    std::future::pending::<()>().await;
                }
                Ok(None)
            })
            .await;
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
            assert_eq!(Instant::now(), deadline);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn caller_delay_consumes_device_code_lifetime() {
        let code = DeviceCode {
            verification_url: String::new(),
            user_code: String::new(),
            device_auth_id: String::new(),
            interval: 60,
            deadline: Instant::now() + Duration::from_secs(900),
        };
        tokio::time::advance(Duration::from_secs(600)).await;
        let mut calls = 0;
        let result = poll_until(code.deadline, code.interval, || {
            calls += 1;
            std::future::ready(Ok(None))
        })
        .await;
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
        assert_eq!(calls, 5);
        assert_eq!(Instant::now(), code.deadline);
        let result = poll_for_token(&reqwest::Client::new(), "invalid", &code).await;
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
    }
}
