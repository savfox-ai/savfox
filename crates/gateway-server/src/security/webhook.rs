//! Inbound webhook signature and timestamp checks.
/// Verify a Slack request signature using HMAC-SHA256.
pub(crate) fn verify_slack_signature(
    signing_secret: &str,
    timestamp: &str,
    signature: &str,
    body: &[u8],
) -> bool {
    savfox_channels::slack::client::verify_signature(signing_secret, timestamp, body, signature)
}

/// Check if Slack timestamp is within an allowed replay window.
pub(crate) fn is_slack_timestamp_fresh(
    timestamp: &str,
    max_age_secs: u64,
    now_epoch_secs: u64,
) -> bool {
    let Ok(ts) = timestamp.parse::<u64>() else {
        return false;
    };
    if ts > now_epoch_secs {
        return false;
    }
    now_epoch_secs.saturating_sub(ts) <= max_age_secs
}

/// Verify a Discord interaction signature using Ed25519.
#[cfg(feature = "external-channels")]
pub(crate) fn verify_discord_signature(
    public_key: &str,
    signature: &str,
    timestamp: &str,
    body: &[u8],
) -> bool {
    savfox_channels::discord::client::verify_signature(public_key, timestamp, body, signature)
}

/// Verify a generic webhook HMAC-SHA256 signature.
pub(crate) fn verify_webhook_hmac(secret: &str, signature: &str, body: &[u8]) -> bool {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let mut mac = match Hmac::<Sha256>::new_from_slice(secret.as_bytes()) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(body);
    // Support both raw hex and "sha256=" prefix
    let expected = signature.strip_prefix("sha256=").unwrap_or(signature);
    let Ok(expected) = hex::decode(expected) else {
        return false;
    };
    mac.verify_slice(&expected).is_ok()
}

/// Verify Telegram webhook secret token equality.
#[cfg(feature = "external-channels")]
pub(crate) fn verify_telegram_webhook_secret(expected_secret: &str, received_secret: &str) -> bool {
    savfox_channels::telegram::verify_webhook_secret(expected_secret, received_secret)
}

#[cfg(test)]
#[cfg(feature = "external-channels")]
pub(crate) fn escape_telegram_html_text(text: &str) -> String {
    savfox_channels::telegram::escape_html(text)
}
