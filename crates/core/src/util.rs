use std::path::{Path, PathBuf};
use std::time::Duration;

use rand::RngExt;
use savfox_protocol::SessionId;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use crate::parse_command::shlex_join;

const INITIAL_DELAY_MS: u64 = 200;
const BACKOFF_FACTOR: f64 = 2.0;

/// Emit structured feedback metadata as key/value pairs.
///
/// This logs a tracing event with `target: "feedback_tags"`. If
/// `savfox_feedback::SavfoxFeedback::metadata_layer()` is installed, these fields are captured and
/// later attached as tags when feedback is uploaded.
///
/// Values are wrapped with [`tracing::field::DebugValue`], so the expression only needs to
/// implement [`std::fmt::Debug`].
///
/// Example:
///
/// ```rust
/// savfox_core::feedback_tags!(model = "gpt-5", cached = true);
/// let provider_id = "openai";
/// let request_id = "request-123";
/// savfox_core::feedback_tags!(provider = provider_id, request_id = request_id);
/// ```
#[macro_export]
macro_rules! feedback_tags {
    ($( $key:ident = $value:expr ),+ $(,)?) => {
        ::tracing::info!(
            target: "feedback_tags",
            $( $key = ::tracing::field::debug(&$value) ),+
        );
    };
}

pub(crate) fn backoff(attempt: u64) -> Duration {
    let exp = BACKOFF_FACTOR.powi(attempt.saturating_sub(1) as i32);
    let base = (INITIAL_DELAY_MS as f64 * exp) as u64;
    let jitter = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((base as f64 * jitter) as u64)
}

/// Return the delay for the next retry, or stop if this request has no retry left.
pub(crate) fn stream_retry_delay(
    error: &crate::error::SavfoxError,
    retries: u64,
    limit: u64,
    remaining: &mut Duration,
) -> Option<Duration> {
    if retries >= limit || !error.is_retryable() {
        return None;
    }
    reserve_stream_wait(error, remaining, || backoff(retries + 1))
}

/// A WebSocket stream can request a delay on its last attempt. Switching
/// transports must respect the same hint and remaining wait budget.
pub(crate) fn stream_fallback_delay(
    error: &crate::error::SavfoxError,
    remaining: &mut Duration,
) -> Option<Duration> {
    reserve_stream_wait(error, remaining, || Duration::ZERO)
}

fn reserve_stream_wait(
    error: &crate::error::SavfoxError,
    remaining: &mut Duration,
    default_delay: impl FnOnce() -> Duration,
) -> Option<Duration> {
    let delay = match error {
        crate::error::SavfoxError::Stream(_, Some(delay)) => *delay,
        _ => default_delay(),
    };
    *remaining = remaining.checked_sub(delay)?;
    Some(delay)
}

/// Prioritize cancellation even when the delay has already elapsed.
pub(crate) async fn wait_for_stream_retry(
    delay: Duration,
    cancellation: &CancellationToken,
) -> crate::error::Result<()> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(crate::error::SavfoxError::TurnAborted),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

pub(crate) fn error_or_panic(message: impl std::string::ToString) {
    if cfg!(debug_assertions) {
        panic!("{}", message.to_string());
    } else {
        error!("{}", message.to_string());
    }
}

pub(crate) fn try_parse_error_message(text: &str) -> String {
    debug!("Parsing server error response: {}", text);
    let json = serde_json::from_str::<serde_json::Value>(text).unwrap_or_default();
    if let Some(error) = json.get("error")
        && let Some(message) = error.get("message")
        && let Some(message_str) = message.as_str()
    {
        return message_str.to_owned();
    }
    if text.is_empty() {
        return "Unknown error".to_owned();
    }
    text.to_owned()
}

#[must_use]
pub fn resolve_path(base: &Path, path: &PathBuf) -> PathBuf {
    if path.is_absolute() {
        path.clone()
    } else {
        base.join(path)
    }
}

/// Trim a session name and return `None` if it is empty after trimming.
#[must_use]
pub fn normalize_session_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub fn resume_command(session_name: Option<&str>, session_id: Option<SessionId>) -> Option<String> {
    let resume_target = session_name
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| session_id.map(|session_id| session_id.to_string()));
    resume_target.map(|target| {
        let needs_double_dash = target.starts_with('-');
        let escaped = shlex_join(&[target]);
        if needs_double_dash {
            format!("savfox resume -- {escaped}")
        } else {
            format!("savfox resume {escaped}")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_retry_delay_honors_hints_and_provider_limit() {
        use pretty_assertions::assert_eq;

        use crate::error::SavfoxError;
        let mut remaining = savfox_http_client::MAX_RETRY_WAIT;
        let delay = Duration::from_secs(12);
        let stream = SavfoxError::Stream("retry".into(), Some(delay));
        assert_eq!(
            stream_retry_delay(&stream, 0, 1, &mut remaining),
            Some(delay)
        );
        assert_eq!(stream_retry_delay(&stream, 1, 1, &mut remaining), None);
        assert_eq!(stream_retry_delay(&stream, 0, 0, &mut remaining), None);
        assert_eq!(
            stream_retry_delay(&SavfoxError::QuotaExceeded, 0, 3, &mut remaining),
            None
        );
        assert!(stream_retry_delay(&SavfoxError::Timeout, 0, 1, &mut remaining).is_some());
    }

    #[test]
    fn stream_retries_share_a_bounded_sleep_budget() {
        use crate::error::SavfoxError;
        let mut remaining = savfox_http_client::MAX_RETRY_WAIT;
        for (seconds, allowed) in [(3600, false), (0, true), (60, true), (1, false)] {
            let delay = Duration::from_secs(seconds);
            let error = SavfoxError::Stream("retry".into(), Some(delay));
            assert_eq!(
                stream_retry_delay(&error, 0, 3, &mut remaining),
                allowed.then_some(delay)
            );
        }
        assert_eq!(remaining, Duration::ZERO);
    }

    #[test]
    fn http_fallback_honors_the_last_stream_hint_and_budget() {
        use crate::error::SavfoxError;
        let mut remaining = Duration::from_secs(10);
        let hinted =
            |seconds| SavfoxError::Stream("busy".into(), Some(Duration::from_secs(seconds)));
        assert_eq!(stream_fallback_delay(&hinted(3600), &mut remaining), None);
        assert_eq!(
            stream_fallback_delay(&hinted(8), &mut remaining),
            Some(Duration::from_secs(8))
        );
        assert_eq!(stream_retry_delay(&hinted(3), 0, 1, &mut remaining), None);
        assert_eq!(
            stream_fallback_delay(&SavfoxError::Timeout, &mut remaining),
            Some(Duration::ZERO)
        );
        assert_eq!(remaining, Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_interrupts_stream_wait_and_wins_at_zero_delay() {
        let token = CancellationToken::new();
        let start = tokio::time::Instant::now();
        let cancel = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            token.cancel();
        };
        let (result, ()) = tokio::join!(
            wait_for_stream_retry(Duration::from_secs(60), &token),
            cancel
        );
        assert!(matches!(
            result,
            Err(crate::error::SavfoxError::TurnAborted)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        assert!(matches!(
            wait_for_stream_retry(Duration::ZERO, &token).await,
            Err(crate::error::SavfoxError::TurnAborted)
        ));
    }

    #[test]
    fn test_try_parse_error_message() {
        let text = r#"{
  "error": {
    "message": "Your refresh token has already been used to generate a new access token. Please try signing in again.",
    "type": "invalid_request_error",
    "param": null,
    "code": "refresh_token_reused"
  }
}"#;
        let message = try_parse_error_message(text);
        assert_eq!(
            message,
            "Your refresh token has already been used to generate a new access token. Please try signing in again."
        );
    }

    #[test]
    fn test_try_parse_error_message_no_error() {
        let text = r#"{"message": "test"}"#;
        let message = try_parse_error_message(text);
        assert_eq!(message, r#"{"message": "test"}"#);
    }

    #[test]
    fn feedback_tags_macro_compiles() {
        #[derive(Debug)]
        struct OnlyDebug;

        feedback_tags!(model = "gpt-5", cached = true, debug_only = OnlyDebug);
    }

    #[test]
    fn normalize_session_name_trims_and_rejects_empty() {
        assert_eq!(normalize_session_name("   "), None);
        assert_eq!(
            normalize_session_name("  my session  "),
            Some("my session".to_owned())
        );
    }

    #[test]
    fn resume_command_prefers_name_over_id() {
        let session_id = SessionId::from_string("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let command = resume_command(Some("my-session"), Some(session_id));
        assert_eq!(command, Some("savfox resume my-session".to_owned()));
    }

    #[test]
    fn resume_command_with_only_id() {
        let session_id = SessionId::from_string("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let command = resume_command(None, Some(session_id));
        assert_eq!(
            command,
            Some("savfox resume 123e4567-e89b-12d3-a456-426614174000".to_owned())
        );
    }

    #[test]
    fn resume_command_with_no_name_or_id() {
        let command = resume_command(None, None);
        assert_eq!(command, None);
    }

    #[test]
    fn resume_command_quotes_session_name_when_needed() {
        let command = resume_command(Some("-starts-with-dash"), None);
        assert_eq!(
            command,
            Some("savfox resume -- -starts-with-dash".to_owned())
        );

        let command = resume_command(Some("two words"), None);
        assert_eq!(command, Some("savfox resume 'two words'".to_owned()));

        let command = resume_command(Some("quote'case"), None);
        assert_eq!(command, Some("savfox resume \"quote'case\"".to_owned()));
    }
}
