use std::future::Future;
use std::time::Duration;

use jiff::Timestamp;
use jiff::fmt::strtime;
use jiff::tz::Offset;
use rand::RngExt;
use tokio::time::sleep;

use crate::error::TransportError;
use crate::request::Request;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u64,
    pub base_delay: Duration,
    pub retry_on: RetryOn,
}

#[derive(Debug, Clone)]
pub struct RetryOn {
    pub retry_429: bool,
    pub retry_5xx: bool,
    pub retry_transport: bool,
}

impl RetryOn {
    #[must_use]
    pub fn should_retry(&self, err: &TransportError, attempt: u64, max_attempts: u64) -> bool {
        if attempt >= max_attempts {
            return false;
        }
        match err {
            TransportError::Http { status, .. } => {
                (self.retry_429 && status.as_u16() == 429)
                    || (self.retry_5xx && status.is_server_error())
            }
            TransportError::Timeout | TransportError::Network(_) => self.retry_transport,
            _ => false,
        }
    }
}

#[must_use]
pub fn backoff(base: Duration, attempt: u64) -> Duration {
    if attempt == 0 {
        return base;
    }
    let exp = 2u64.saturating_pow(attempt as u32 - 1);
    let millis = base.as_millis() as u64;
    let raw = millis.saturating_mul(exp);
    let jitter: f64 = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((raw as f64 * jitter) as u64)
}

/// Total scheduled sleep per retry loop, including provider hints and local backoff.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

fn parse_http_date(value: &str) -> Option<Timestamp> {
    // HTTP recipients must also accept the obsolete RFC 850 and asctime forms.
    let format = match value.find(',') {
        Some(3) => "%a, %d %b %Y %T GMT",
        Some(_) => "%A, %d-%b-%y %T GMT",
        None => "%a %b %e %T %Y",
    };
    let mut parsed = strtime::parse(format, value).ok()?;
    // Preserve the previous parser's 1970-2069 window for two-digit years.
    if format.contains("%y") && parsed.year() == Some(1969) {
        parsed.set_year(Some(2069)).ok()?;
    }
    let date = parsed.to_datetime().ok()?;
    if date.year() < 1970 || strtime::format(format, date).ok()? != value {
        return None;
    }
    Offset::UTC.to_timestamp(date).ok()
}

fn rate_limit_retry_after(err: &TransportError, now: Timestamp) -> Option<Duration> {
    let TransportError::Http {
        status: http::StatusCode::TOO_MANY_REQUESTS,
        headers: Some(headers),
        ..
    } = err
    else {
        return None;
    };
    retry_after_at(headers, now)
}

/// Parse a server retry hint expressed in seconds or as an HTTP date.
#[must_use]
pub fn retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    retry_after_at(headers, Timestamp::now())
}

fn retry_after_at(headers: &http::HeaderMap, now: Timestamp) -> Option<Duration> {
    let value = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // A decimal value that overflows is still a request to wait longer than our budget.
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let deadline = parse_http_date(value)?;
    Some(deadline.duration_since(now).try_into().unwrap_or_default())
}

pub async fn run_with_retry<T, F, Fut>(
    policy: RetryPolicy,
    mut make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    let mut remaining = MAX_RETRY_WAIT;
    for attempt in 0..=policy.max_attempts {
        let req = make_req();
        match op(req, attempt).await {
            Ok(resp) => return Ok(resp),
            Err(err)
                if policy
                    .retry_on
                    .should_retry(&err, attempt, policy.max_attempts) =>
            {
                let server_delay =
                    rate_limit_retry_after(&err, Timestamp::now()).unwrap_or_default();
                let delay = server_delay.max(backoff(policy.base_delay, attempt + 1));
                let Some(left) = remaining.checked_sub(delay) else {
                    return Err(err);
                };
                remaining = left;
                sleep(delay).await;
            }
            Err(err) => return Err(err),
        }
    }
    Err(TransportError::RetryLimit)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use http::{HeaderMap, HeaderValue, Method, StatusCode};
    use pretty_assertions::assert_eq;
    use tokio::time::Instant;

    use super::*;

    fn response(status: StatusCode, advice: &str) -> TransportError {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            HeaderValue::from_str(advice).expect("valid test header"),
        );
        TransportError::Http {
            status,
            headers: Some(headers),
            url: None,
            body: Some("provider error".into()),
        }
    }

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 1,
            base_delay: Duration::from_millis(100),
            retry_on: RetryOn {
                retry_429: true,
                retry_5xx: true,
                retry_transport: false,
            },
        }
    }

    #[test]
    fn accepts_legacy_http_dates() {
        let expected = "1994-11-06T08:49:37Z"
            .parse::<Timestamp>()
            .expect("valid test timestamp");
        for date in ["Sunday, 06-Nov-94 08:49:37 GMT", "Sun Nov  6 08:49:37 1994"] {
            assert_eq!(parse_http_date(date), Some(expected));
        }
        assert_eq!(
            parse_http_date("Tuesday, 01-Jan-69 00:00:00 GMT"),
            Some(
                "2069-01-01T00:00:00Z"
                    .parse()
                    .expect("valid test timestamp")
            )
        );
    }

    #[test]
    fn retry_after_parses_http_dates_and_ignores_invalid_values() {
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        let deadline = "2015-10-21T07:28:00Z"
            .parse::<Timestamp>()
            .expect("valid test timestamp");
        let err = response(StatusCode::TOO_MANY_REQUESTS, date);
        assert_eq!(
            rate_limit_retry_after(&err, deadline - Duration::from_secs(7)),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            rate_limit_retry_after(&err, deadline + Duration::from_secs(7)),
            Some(Duration::ZERO)
        );
        for bad in [
            "",
            "1.5",
            "-1",
            "+1",
            "tomorrow",
            "Thu, 21 Oct 2015 07:28:00 GMT",
            "Wed, 21 Oct 2015 07:28:00 PST",
        ] {
            assert_eq!(
                rate_limit_retry_after(&response(StatusCode::TOO_MANY_REQUESTS, bad), deadline),
                None
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_respect_server_delay_and_keep_existing_attempt_limit() {
        let status = StatusCode::TOO_MANY_REQUESTS;
        let started = Instant::now();
        let count = Cell::new(0);
        let err = run_with_retry(
            policy(),
            || Request::new(Method::GET, "http://test".into()),
            |_, attempt| {
                assert_eq!(attempt, count.get());
                count.set(attempt + 1);
                std::future::ready(Err::<(), _>(response(status, "5")))
            },
        )
        .await
        .expect_err("retries exhaust the attempt limit");
        assert_eq!(count.get(), 2);
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        assert!(matches!(err, TransportError::Http {status: s, ..} if s == status));
    }

    #[tokio::test(start_paused = true)]
    async fn zero_retry_after_keeps_local_backoff_before_recovery() {
        let start = Instant::now();
        let result = run_with_retry(
            policy(),
            || Request::new(Method::GET, "http://test".into()),
            |_, attempt| {
                std::future::ready(if attempt == 0 {
                    Err(response(StatusCode::TOO_MANY_REQUESTS, "0"))
                } else {
                    Ok(attempt)
                })
            },
        )
        .await
        .expect("the second attempt succeeds");
        assert_eq!(result, 1);
        assert!(start.elapsed() >= Duration::from_millis(90));
    }

    #[tokio::test(start_paused = true)]
    async fn server_advice_does_not_enable_disabled_429_retries() {
        let mut policy = policy();
        policy.retry_on.retry_429 = false;
        let started = Instant::now();
        let err = run_with_retry(
            policy,
            || Request::new(Method::GET, "http://test".into()),
            |_, attempt| {
                assert_eq!(attempt, 0);
                std::future::ready(Err::<(), _>(response(StatusCode::TOO_MANY_REQUESTS, "5")))
            },
        )
        .await
        .expect_err("429 retries are disabled");
        assert!(matches!(err, TransportError::Http { .. }));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn long_retry_after_returns_the_original_response_without_retrying() {
        for advice in ["61", "184467440737095516160"] {
            let started = Instant::now();
            let err = run_with_retry(
                policy(),
                || Request::new(Method::GET, "http://test".into()),
                |_, attempt| {
                    assert_eq!(attempt, 0);
                    std::future::ready(Err::<(), _>(response(
                        StatusCode::TOO_MANY_REQUESTS,
                        advice,
                    )))
                },
            )
            .await
            .expect_err("the provider cooldown exceeds the wait limit");
            assert_eq!(started.elapsed(), Duration::ZERO);
            assert!(
                matches!(err, TransportError::Http { body: Some(body), .. } if body == "provider error")
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_budget_includes_prior_sleeps_and_local_backoff() {
        for (base, expected_calls) in [(1, 2), (100, 1)] {
            let start = Instant::now();
            let calls = Cell::new(0);
            let err = run_with_retry(
                RetryPolicy {
                    max_attempts: 3,
                    base_delay: Duration::from_secs(base),
                    ..policy()
                },
                || Request::new(Method::GET, "http://test".into()),
                |_, attempt| {
                    calls.set(attempt + 1);
                    std::future::ready(Err::<(), _>(response(StatusCode::TOO_MANY_REQUESTS, "50")))
                },
            )
            .await
            .expect_err("retry would exceed the total delay budget");
            assert_eq!(calls.get(), expected_calls);
            assert_eq!(
                start.elapsed(),
                Duration::from_secs((expected_calls - 1) * 50)
            );
            assert_eq!(
                rate_limit_retry_after(&err, Timestamp::now()),
                Some(Duration::from_secs(50))
            );
        }
    }
}
