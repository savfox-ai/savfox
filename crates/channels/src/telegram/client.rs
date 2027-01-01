use std::path::PathBuf;

use serde_json::Value;
use tracing::{debug, warn};

use super::config::resolve_telegram_outbound_token;

// ---------------------------------------------------------------------------
// HTML escaping
// ---------------------------------------------------------------------------

/// Escape text for Telegram HTML parse mode.
///
/// Replaces `&`, `<`, and `>` with their HTML entity equivalents.
#[must_use]
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ---------------------------------------------------------------------------
// Log preview helper
// ---------------------------------------------------------------------------

/// Truncate a string for log preview purposes.
#[must_use]
pub fn truncate_log_preview(text: &str, max_chars: usize) -> String {
    let mut preview: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        preview.push_str("...");
    }
    preview
}

// ---------------------------------------------------------------------------
// Webhook verification
// ---------------------------------------------------------------------------

/// Verify Telegram webhook secret token equality in constant time.
///
/// Telegram delivers the configured secret in the `X-Telegram-Bot-Api-Secret-Token`
/// header on every webhook update. Comparing it with `==` would leak length /
/// matching-prefix information; this helper uses [`subtle::ConstantTimeEq`].
#[must_use]
pub fn verify_webhook_secret(expected_secret: &str, received_secret: &str) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(expected_secret.as_bytes().ct_eq(received_secret.as_bytes()))
}

// ---------------------------------------------------------------------------
// Bot token resolution
// ---------------------------------------------------------------------------

/// Resolve the Telegram bot token by chaining: saved channel config -> `TELEGRAM_BOT_TOKEN` env
/// var.
///
/// This calls [`resolve_telegram_outbound_token`] for the saved-config lookup and
/// falls back to the `TELEGRAM_BOT_TOKEN` environment variable.
pub async fn resolve_bot_token(savfox_home: &PathBuf) -> Option<String> {
    if let Ok(Some(t)) = resolve_telegram_outbound_token(savfox_home).await {
        return Some(t);
    }
    std::env::var("TELEGRAM_BOT_TOKEN").ok()
}

// ---------------------------------------------------------------------------
// Sending messages
// ---------------------------------------------------------------------------

/// Send a Telegram message and return the resulting `message_id`.
///
/// `parse_mode` is typically `Some("HTML")` or `None`.  When HTML parse mode
/// is active the text is automatically escaped via [`escape_html`].
pub async fn send_message(
    client: &reqwest::Client,
    bot_token: &str,
    chat_id: &str,
    text: &str,
    parse_mode: Option<&str>,
    reply_to_message_id: Option<&str>,
) -> anyhow::Result<Option<i64>> {
    send_message_with_inline_keyboard(
        client,
        bot_token,
        chat_id,
        text,
        parse_mode,
        reply_to_message_id,
        &[],
    )
    .await
}

/// Send a Telegram message with server-defined inline callback actions.
pub async fn send_message_with_inline_keyboard(
    client: &reqwest::Client,
    bot_token: &str,
    chat_id: &str,
    text: &str,
    parse_mode: Option<&str>,
    reply_to_message_id: Option<&str>,
    actions: &[(String, String)],
) -> anyhow::Result<Option<i64>> {
    debug!(
        target: "savfox::channels::telegram",
        chat_id,
        text_len = text.len(),
        ?parse_mode,
        ?reply_to_message_id,
        "send_message"
    );

    let url = format!("https://api.telegram.org/bot{bot_token}/sendMessage");

    let rendered_text = if parse_mode.is_some_and(|mode| mode.eq_ignore_ascii_case("HTML")) {
        escape_html(text)
    } else {
        text.to_owned()
    };

    let mut body = serde_json::json!({
        "chat_id": chat_id,
        "text": rendered_text,
    });

    if let Some(mode) = parse_mode {
        body["parse_mode"] = serde_json::json!(mode);
    }
    if let Some(message_id) = reply_to_message_id.and_then(|v| v.trim().parse::<i64>().ok()) {
        body["reply_to_message_id"] = serde_json::json!(message_id);
    }
    if !actions.is_empty() {
        let rows = actions
            .chunks(2)
            .map(|row| {
                row.iter()
                    .map(|(label, callback_data)| {
                        serde_json::json!({
                            "text": label,
                            "callback_data": callback_data,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        body["reply_markup"] = serde_json::json!({ "inline_keyboard": rows });
    }

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|error| -> anyhow::Error {
            if error.is_connect() || error.is_builder() {
                error.without_url().into()
            } else {
                // A broken connection may follow a successfully written POST.
                DeliveryUnknown::NoResponse.into()
            }
        })?;

    let message_id = read_receipt(response).await?;
    debug!(target: "savfox::channels::telegram", chat_id, message_id, "send_message ok");
    Ok(Some(message_id))
}

/// The send may have reached Telegram but its delivery receipt could not be
/// verified. Sending the same message again can duplicate it.
#[derive(Debug, PartialEq, Eq)]
pub enum DeliveryUnknown {
    NoResponse,
    TimedOut,
    Interrupted,
    InvalidJson,
    MissingStatus,
    MissingMessageId,
}

impl std::fmt::Display for DeliveryUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::NoResponse => "no response after sending request",
            Self::TimedOut => "send deadline exceeded",
            Self::Interrupted => "could not read response body",
            Self::InvalidJson => "invalid JSON receipt",
            Self::MissingStatus => "missing receipt status",
            Self::MissingMessageId => "missing message ID",
        };
        write!(f, "Telegram delivery unknown: {reason}")
    }
}

impl std::error::Error for DeliveryUnknown {}

async fn read_receipt(response: reqwest::Response) -> anyhow::Result<i64> {
    let status = response.status();
    if !status.is_success() {
        warn!(target: "savfox::channels::telegram", %status, "send_message failed");
        anyhow::bail!("telegram API returned HTTP {status}");
    }
    // Neither the original URL (which embeds the token) nor the returned
    // message text belongs in a diagnostic.
    let body = response
        .bytes()
        .await
        .map_err(|_| DeliveryUnknown::Interrupted)?;
    let receipt: Value = serde_json::from_slice(&body).map_err(|_| DeliveryUnknown::InvalidJson)?;
    match receipt.get("ok").and_then(Value::as_bool) {
        Some(true) => receipt
            .pointer("/result/message_id")
            .and_then(Value::as_i64)
            .ok_or_else(|| DeliveryUnknown::MissingMessageId.into()),
        Some(false) => anyhow::bail!("telegram API rejected sendMessage"),
        None => Err(DeliveryUnknown::MissingStatus.into()),
    }
}

// ---------------------------------------------------------------------------
// Editing messages
// ---------------------------------------------------------------------------

/// Edit an existing Telegram message.
///
/// When `parse_mode` is `Some("HTML")` (or not provided – defaults to `"HTML"`),
/// the text is automatically escaped via [`escape_html`].
///
/// The "message is not modified" error from Telegram (HTTP 400) is silently
/// ignored since it simply means the text has not changed.
pub async fn edit_message(
    client: &reqwest::Client,
    bot_token: &str,
    chat_id: &str,
    message_id: i64,
    text: &str,
    parse_mode: Option<&str>,
) -> anyhow::Result<()> {
    let url = format!("https://api.telegram.org/bot{bot_token}/editMessageText");

    let rendered_text = if parse_mode.is_some_and(|mode| mode.eq_ignore_ascii_case("HTML")) {
        escape_html(text)
    } else {
        text.to_owned()
    };

    let body = serde_json::json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "text": rendered_text,
        "parse_mode": parse_mode.unwrap_or("HTML"),
    });

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let resp_body = response.bytes().await.unwrap_or_default();
        let resp_str = String::from_utf8_lossy(&resp_body);
        // Telegram returns 400 "message is not modified" if text unchanged – not a real error.
        if resp_str.contains("message is not modified") {
            return Ok(());
        }
        warn!(
            target: "savfox::channels::telegram",
            message_id,
            %status,
            response = %truncate_log_preview(&resp_str, 200),
            "edit_message failed"
        );
        return Err(anyhow::anyhow!(
            "telegram editMessageText returned HTTP {status}: {resp_str}"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Deleting messages
// ---------------------------------------------------------------------------

/// Delete a Telegram message.
pub async fn delete_message(
    client: &reqwest::Client,
    bot_token: &str,
    chat_id: &str,
    message_id: i64,
) -> anyhow::Result<()> {
    let url = format!("https://api.telegram.org/bot{bot_token}/deleteMessage");
    let body = serde_json::json!({
        "chat_id": chat_id,
        "message_id": message_id,
    });
    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let resp_body = response.bytes().await.unwrap_or_default();
        warn!(
            "Telegram delete error: HTTP {status}: {}",
            String::from_utf8_lossy(&resp_body)
        );
    }
    Ok(())
}

#[cfg(test)]
mod receipt_tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    async fn receipt(status: &str, body: &str, truncated: bool) -> anyhow::Result<i64> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind receipt server");
        let url = format!(
            "http://{}/private-token",
            listener.local_addr().expect("listener address")
        );
        let length = body.len() + usize::from(truncated);
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut buf = [0; 1024];
            let _ = stream.read(&mut buf).await.expect("read request");
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("send reply");
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build test client")
            .get(url)
            .send()
            .await
            .expect("fetch receipt");
        let result = read_receipt(response).await;
        server.await.expect("server joined");
        result
    }

    #[tokio::test]
    async fn unknown_delivery_is_distinct_from_rejection_and_does_not_expose_content() {
        let valid = r#"{"ok":true,"result":{"message_id":42}}"#;
        assert_eq!(
            receipt("200 OK", valid, false)
                .await
                .expect("valid receipt"),
            42
        );
        for (body, truncated, expected) in [
            (valid, true, DeliveryUnknown::Interrupted),
            ("sensitive", false, DeliveryUnknown::InvalidJson),
            ("{}", false, DeliveryUnknown::MissingStatus),
            (
                r#"{"ok":true,"result":{}}"#,
                false,
                DeliveryUnknown::MissingMessageId,
            ),
        ] {
            let err = receipt("200 OK", body, truncated)
                .await
                .expect_err("invalid receipt");
            assert_eq!(err.downcast_ref::<DeliveryUnknown>(), Some(&expected));
            assert!(!err.to_string().contains("sensitive"));
            assert!(!err.to_string().contains("private-token"));
        }
        for (status, body) in [
            ("400 Bad Request", "sensitive"),
            ("200 OK", r#"{"ok":false}"#),
        ] {
            let err = receipt(status, body, false)
                .await
                .expect_err("HTTP failure");
            assert!(!err.is::<DeliveryUnknown>());
            assert!(!err.to_string().contains("sensitive"));
        }
    }
}
