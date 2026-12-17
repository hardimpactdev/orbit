//! What a GitHub answer means before its body is read: success, an authorization refusal, a primary or secondary
//! rate limit with the time GitHub says to retry, or a failure that may pass.

use chrono::{DateTime, TimeDelta, Utc};
use laravel::http::client::reqwest::{StatusCode, header::HeaderMap};
use serde_json::Value;

use super::{Denial, RateLimit, RateLimitKind, ReadError};

/// How long to wait after a secondary limit GitHub gave no time for; GitHub asks for at least a minute.
const SECONDARY_WAIT: TimeDelta = TimeDelta::seconds(60);

/// The refusal in an answer that is not a success, classified from its status, its rate-limit headers and, for a
/// secondary limit without headers, its message. `None` for a 2xx answer.
pub(in crate::github) fn refusal(
    status: StatusCode,
    headers: &HeaderMap,
    body: &Value,
    now: DateTime<Utc>,
) -> Option<ReadError> {
    if status.is_success() {
        return None;
    }
    if matches!(status.as_u16(), 403 | 429)
        && let Some(limit) = rate_limit(status, headers, body, now)
    {
        return Some(ReadError::RateLimited(limit));
    }
    Some(match status.as_u16() {
        401 => ReadError::NotAuthorized(Denial::Unauthenticated),
        403 => ReadError::NotAuthorized(Denial::Forbidden),
        404 => ReadError::NotAuthorized(Denial::NotFound),
        _ => ReadError::Unavailable,
    })
}

/// GitHub's documented order: `retry-after` is a secondary limit; `x-ratelimit-remaining: 0` is the primary limit
/// until `x-ratelimit-reset`; a 403 or 429 that names a secondary limit, or any 429, waits a minute.
fn rate_limit(
    status: StatusCode,
    headers: &HeaderMap,
    body: &Value,
    now: DateTime<Utc>,
) -> Option<RateLimit> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    if let Some(seconds) = header("retry-after").and_then(|v| v.parse::<i64>().ok()) {
        return Some(RateLimit {
            kind: RateLimitKind::Secondary,
            retry_at: now + TimeDelta::seconds(seconds.clamp(0, 24 * 60 * 60)),
            stated: true,
        });
    }
    if header("x-ratelimit-remaining") == Some("0") {
        let reset = header("x-ratelimit-reset")
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|epoch| DateTime::from_timestamp(epoch, 0))
            .filter(|reset| *reset > now);
        return Some(RateLimit {
            kind: RateLimitKind::Primary,
            retry_at: reset.unwrap_or(now + SECONDARY_WAIT),
            stated: reset.is_some(),
        });
    }
    let secondary = body["message"]
        .as_str()
        .is_some_and(|m| m.to_ascii_lowercase().contains("secondary rate limit"));
    (secondary || status == StatusCode::TOO_MANY_REQUESTS).then(|| RateLimit {
        kind: RateLimitKind::Secondary,
        retry_at: now + SECONDARY_WAIT,
        stated: false,
    })
}
