//! The native transport for the shared held-session read.
//!
//! `conn_gateway_api::held_session::HeldSessionFlow` decides every step: which request, which
//! wait, and when the read ends. This module only carries those steps out over a
//! [`GatewayTransport`] on Tokio's monotonic clock, then applies the native checks to the held
//! session it returns:
//!
//! - Each request goes through the transport's allowlist, as `GET /environments/{id}/session`
//!   below `/api/v1/conn` or `GET /operations/{uuid}` below `/api/v1`. Nothing else is sent.
//! - One deadline covers the whole read, requests and waits included: 60 s or the caller's
//!   shorter limit. Each request is cut at the time left and each wait is the machine's. Nothing
//!   starts a new timer, so a `202` or a `409 conn.session_pending` never extends the read.
//! - A cancel future, or dropping the read, ends it at once.
//! - The held session's URL must be an `http`/`https` origin without credentials, query or
//!   fragment, and a known expiry must be a valid RFC 3339 time that is still in the future.
//!
//! Errors hold statuses, validated codes, Operation UUIDs and our own words. A response body, an
//! error `message` and an Operation's `error` text never reach them, and nothing here logs.

use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use conn_gateway_api::held_session::{
    GatewayRequest as FlowRequest, HeldSession, HeldSessionFlow, HoldError, HoldTarget, Step,
};
use conn_gateway_api::{AuthKind, Method};
use tokio::time::Instant;

use super::fleet::OrbitHeldSession;
use super::gateway::{
    GatewayError, GatewayRequest, GatewayTransport, has_unsafe_segment, is_allowed_conn_method,
};
use super::profile::ProfileError;

pub use conn_gateway_api::held_session::{
    ErrorCode, MAX_DEADLINE, Malformed, Mismatch, OperationId, PENDING_INTERVAL, Stage,
};

/// The shortest timeout the native transport accepts on a request. A request sent with less time
/// left than this still ends at the read's deadline: the adapter cuts it there.
const MIN_TRANSPORT_TIMEOUT: Duration = Duration::from_secs(1);
/// The status [`ProfileError`] carries for a read that ran out of time (unchanged from before).
const TIMED_OUT_STATUS: u16 = 504;
/// The status [`ProfileError`] carries for a read the caller cancelled.
const CANCELLED_STATUS: u16 = 499;

/// What a held-session read targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSessionRequest {
    /// The Gateway's environment id (`server_id`).
    pub environment_id: String,
    /// The Instance that serves the environment, when the caller knows it. A hold Operation must
    /// then name this Instance.
    pub instance_id: Option<i64>,
    /// A limit shorter than 60 s for the whole read. A longer one is capped at 60 s.
    pub limit: Option<Duration>,
}

impl HeldSessionRequest {
    /// A read of `environment_id`'s held session, within the default 60 s.
    pub fn new(environment_id: impl Into<String>) -> Self {
        Self {
            environment_id: environment_id.into(),
            instance_id: None,
            limit: None,
        }
    }

    /// The same read, checking that a hold Operation names `instance_id`.
    #[must_use]
    pub fn with_instance_id(mut self, instance_id: Option<i64>) -> Self {
        self.instance_id = instance_id;
        self
    }

    /// The same read, ending by `limit` when that is shorter than 60 s.
    #[must_use]
    pub fn with_limit(mut self, limit: Duration) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// Why a held-session read ended without a usable session.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeldSessionError {
    /// The shared machine ended the read. `status` is the HTTP status of the last answer the
    /// Gateway gave in this read, if any.
    #[error("{error}")]
    Hold {
        error: HoldError,
        status: Option<u16>,
    },
    /// The request never got an answer: the allowlist refused it, or the network failed.
    #[error("{0}")]
    Transport(GatewayError),
    /// The held session's URL is not a usable Conn Server origin.
    #[error("The held session names an unusable Conn Server URL.")]
    Destination { status: u16 },
    /// The held session's `expires_at` is not a valid RFC 3339 time.
    #[error("The held session has an unreadable expiry.")]
    InvalidExpiry { status: u16 },
    /// The held session has already expired.
    #[error("The held session has already expired.")]
    Expired { status: u16 },
    /// The caller cancelled the read.
    #[error("The held session read was cancelled.")]
    Cancelled,
}

impl HeldSessionError {
    /// The HTTP status of the last Gateway answer this read got, if any.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Hold { status, .. } => *status,
            Self::Destination { status }
            | Self::InvalidExpiry { status }
            | Self::Expired { status } => Some(*status),
            Self::Transport(_) | Self::Cancelled => None,
        }
    }

    /// A stable code: the Gateway's own code for a refusal, else one of ours.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Hold { error, .. } => match error {
                HoldError::Denied { code, .. }
                | HoldError::NotFound { code, .. }
                | HoldError::Conflict { code }
                | HoldError::UpstreamFailed { code }
                | HoldError::Refused { code, .. } => code.as_str(),
                HoldError::OperationFailed { .. } => "conn.session_hold_failed",
                HoldError::OperationCancelled { .. } => "conn.session_hold_cancelled",
                HoldError::TimedOut { .. } => "conn.session_timeout",
                HoldError::Mismatch { .. } => "conn.session_mismatch",
                HoldError::Malformed { .. } => "conn.session_malformed",
                HoldError::UnexpectedStatus { .. } => "conn.session_unexpected_status",
                HoldError::OutOfOrder => "conn.session_internal",
            },
            Self::Transport(_) => "conn.session_unreachable",
            Self::Destination { .. } => "conn.session_destination_invalid",
            Self::InvalidExpiry { .. } => "conn.session_expiry_invalid",
            Self::Expired { .. } => "conn.session_expired",
            Self::Cancelled => "conn.session_cancelled",
        }
    }
}

impl From<HeldSessionError> for ProfileError {
    /// Keeps the old shapes: a transport failure is `Unreachable`, a refusal keeps the Gateway's
    /// status and code, and a timeout is `conn.session_timeout` with status 504. Every other end
    /// keeps the status of the answer that caused it, with its own code.
    fn from(error: HeldSessionError) -> Self {
        let message = error.to_string();
        let code = error.code().to_owned();
        let status = match &error {
            HeldSessionError::Transport(transport) => {
                return ProfileError::Unreachable(transport.to_string());
            }
            HeldSessionError::Hold {
                error: HoldError::TimedOut { .. },
                ..
            } => TIMED_OUT_STATUS,
            HeldSessionError::Hold {
                error: HoldError::UnexpectedStatus { status, .. },
                ..
            } => *status,
            HeldSessionError::Cancelled => CANCELLED_STATUS,
            other => other.status().unwrap_or(0),
        };
        ProfileError::Gateway {
            code,
            message,
            status,
        }
    }
}

/// Reads `request`'s held session through `transport`, until it ends or `cancel` completes.
pub async fn read_held_session<C>(
    transport: &(impl GatewayTransport + ?Sized),
    request: &HeldSessionRequest,
    cancel: C,
) -> Result<OrbitHeldSession, HeldSessionError>
where
    C: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = cancel => Err(HeldSessionError::Cancelled),
        result = drive(transport, request) => result,
    }
}

async fn drive(
    transport: &(impl GatewayTransport + ?Sized),
    request: &HeldSessionRequest,
) -> Result<OrbitHeldSession, HeldSessionError> {
    let Some(mut target) = HoldTarget::new(request.environment_id.as_str()) else {
        return Err(HeldSessionError::Transport(GatewayError::PathNotAllowed));
    };
    if let Some(instance_id) = request.instance_id {
        target = target.with_instance_id(instance_id);
    }
    let start = Instant::now();
    let mut flow = HeldSessionFlow::new(target, start.into_std(), request.limit);
    let mut last_status = None;
    let mut step = flow.start(start.into_std());
    loop {
        step = match step {
            Step::Send(sent) => {
                let native = native_request(&sent).map_err(HeldSessionError::Transport)?;
                // The request ends at the read's deadline: `sent.timeout` is the time left.
                match tokio::time::timeout(sent.timeout, transport.send(native)).await {
                    Ok(Ok(response)) => {
                        last_status = Some(response.status);
                        flow.on_response(now(), response.status, response.body.as_bytes())
                    }
                    Ok(Err(GatewayError::Timeout)) | Err(_) => flow.on_timed_out(now()),
                    Ok(Err(error)) => return Err(HeldSessionError::Transport(error)),
                }
            }
            Step::Wait(wait) => {
                tokio::time::sleep(wait).await;
                flow.on_waited(now())
            }
            Step::Done(Ok(held)) => {
                let status = last_status.unwrap_or(200);
                return checked(held, status, unix_now());
            }
            Step::Done(Err(error)) => {
                return Err(HeldSessionError::Hold {
                    error,
                    status: last_status,
                });
            }
        };
    }
}

fn now() -> std::time::Instant {
    Instant::now().into_std()
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// The native request for one of the machine's reads, still subject to the allowlist.
fn native_request(sent: &FlowRequest) -> Result<GatewayRequest, GatewayError> {
    if sent.method != Method::Get || sent.auth != AuthKind::WireGuardPeer {
        return Err(GatewayError::PathNotAllowed);
    }
    let request = if let Some(path) = sent.path_and_query.strip_prefix("/api/v1/conn/") {
        GatewayRequest::get(format!("/{path}"))
    } else if let Some(path) = sent.path_and_query.strip_prefix("/api/v1/operations/") {
        GatewayRequest::get(format!("/operations/{path}")).at_root()
    } else {
        return Err(GatewayError::PathNotAllowed);
    };
    // Refuse here what the transport would refuse, so nothing outside the allowlist is sent.
    if !is_allowed_conn_method(&request) || has_unsafe_segment(&request.path) {
        return Err(GatewayError::PathNotAllowed);
    }
    let timeout = sent.timeout.clamp(MIN_TRANSPORT_TIMEOUT, MAX_DEADLINE);
    Ok(request.with_timeout(timeout))
}

/// The native checks on a session the machine already validated.
fn checked(
    held: HeldSession,
    status: u16,
    now_unix: i64,
) -> Result<OrbitHeldSession, HeldSessionError> {
    let HeldSession {
        environment_id,
        url,
        access_token,
        expires_at,
    } = held;
    let url = super::fleet::server_url(&url).ok_or(HeldSessionError::Destination { status })?;
    if let Some(at) = &expires_at {
        let expires = parse_rfc3339(at).ok_or(HeldSessionError::InvalidExpiry { status })?;
        if expires <= now_unix {
            return Err(HeldSessionError::Expired { status });
        }
    }
    Ok(OrbitHeldSession {
        environment_id,
        url,
        access_token: access_token.into_inner(),
        expires_at,
    })
}

/// Seconds since the Unix epoch for `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)`.
pub(crate) fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |from: usize, len: usize| -> Option<i64> {
        let digits = bytes.get(from..from + len)?;
        digits
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| digits.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
    };
    let at = |index: usize, expected: &[u8]| bytes.get(index).is_some_and(|b| expected.contains(b));
    if !(at(4, b"-") && at(7, b"-") && at(10, b"Tt") && at(13, b":") && at(16, b":")) {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 2)?, number(8, 2)?);
    let (hour, minute, second) = (number(11, 2)?, number(14, 2)?, number(17, 2)?);
    let mut rest = 19;
    if at(rest, b".") {
        rest += 1;
        let digits = bytes
            .get(rest..)?
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        rest += digits;
    }
    let offset = match bytes.get(rest..)? {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (hours, minutes) = (number(rest + 1, 2)?, number(rest + 4, 2)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = hours * 3600 + minutes * 60;
            if *sign == b'-' { -offset } else { offset }
        }
        _ => return None,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > days_in_month || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests;
