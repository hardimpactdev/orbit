//! Authenticated, read-only Station insight snapshots for a selected Orbit environment.
//!
//! Reads only the three exact Station snapshot endpoints on a Node or Instance `conn-server`:
//! - `GET /api/v1/status`
//! - `GET /api/v1/activity`
//! - `GET /api/v1/providers`
//!
//! Session resolution follows [`OrbitFleetClient::instance_work`](crate::OrbitFleetClient::instance_work)
//! and [`crate::held_session`]:
//! - The caller identifies only the selected environment (`environment_id`, optionally with a
//!   known `instance_id` and shorter `limit` via [`HeldSessionRequest`]). No caller URL or
//!   credential is accepted, and no separate bearer cache is maintained here.
//! - Sessions are read through the Gateway's held-session flow (`GET /api/v1/conn/environments/{id}/session`
//!   and `GET /api/v1/operations/{uuid}`). An asleep Instance is never woken.
//! - Direct Station requests use fixed paths, `GET` with `Authorization: Bearer <token>`,
//!   `Accept: application/json`, no `Origin`, `reqwest::redirect::Policy::none()`, bounded
//!   timeouts, bounded response size, and at most one held-session refresh on Station HTTP `401`.
//! - Responses decode into strict typed structs containing only the documented public fields;
//!   unknown wire metadata is never retained or forwarded, and `GET /api/v1/status` must match the
//!   selected `environment_id`.
//! - Errors never carry raw response bodies, redirect `Location` targets, bearer tokens,
//!   caller/session URLs, raw `reqwest`/`serde` error text, or Gateway error prose, and nothing
//!   in this module logs.

use std::fmt;
use std::time::Duration;

use conn_gateway_api::held_session::HoldError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::time::Instant;
use url::Url;

use super::fleet::server_url;
use super::gateway::{GatewayError, GatewayTransport, http_tls_config, is_key};
use super::held_session::{
    HeldSessionError, HeldSessionRequest, MAX_DEADLINE, parse_rfc3339, read_held_session,
};

/// Bounded per-request timeout for direct Station insight reads, matching
/// [`OrbitFleetClient::instance_work`](crate::OrbitFleetClient::instance_work).
pub const STATION_INSIGHT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum response body accepted from a Station insight endpoint.
const MAX_STATION_RESPONSE_BYTES: usize = 256 * 1024;

/// The three exact authenticated Station insight endpoints supported by this reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StationInsightEndpoint {
    /// `GET /api/v1/status`
    Status,
    /// `GET /api/v1/activity`
    Activity,
    /// `GET /api/v1/providers`
    Providers,
}

impl StationInsightEndpoint {
    /// Fixed Station HTTP path for this insight endpoint.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Status => "/api/v1/status",
            Self::Activity => "/api/v1/activity",
            Self::Providers => "/api/v1/providers",
        }
    }
}

impl fmt::Display for StationInsightEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.path())
    }
}

/// Process status reported by `GET /api/v1/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StationHealthStatus {
    Ok,
}

/// Typed response of `GET /api/v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StationStatus {
    pub status: StationHealthStatus,
    pub version: String,
    pub uptime_seconds: u64,
    pub started_at: String,
    pub environment_id: String,
}

/// Typed response of `GET /api/v1/activity`.
///
/// All counters are required on the wire so missing fields or failing endpoints are never coerced
/// into zero activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StationActivity {
    pub active_threads: u64,
    pub running_turns: u64,
    pub queued_work: u64,
    pub active_sessions: u64,
}

impl StationActivity {
    /// True when the Station explicitly reported zero active threads, running turns, queued work,
    /// and active sessions.
    #[must_use]
    pub const fn is_idle(self) -> bool {
        self.active_threads == 0
            && self.running_turns == 0
            && self.queued_work == 0
            && self.active_sessions == 0
    }
}

/// Cached availability of one provider entry from `GET /api/v1/providers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StationProviderAvailability {
    Available,
    Unavailable,
    Unknown,
}

/// Cached authentication status of one provider entry from `GET /api/v1/providers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StationProviderAuthStatus {
    Authenticated,
    Unauthenticated,
    Unknown,
}

/// One public provider inventory row from `GET /api/v1/providers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StationProvider {
    pub driver: String,
    pub instance_id: String,
    pub availability: StationProviderAvailability,
    pub installed_version: Option<String>,
    pub auth_status: StationProviderAuthStatus,
}

/// Typed response of `GET /api/v1/providers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StationProviders {
    pub providers: Vec<StationProvider>,
}

/// Why a Station insight read did not return a typed snapshot.
///
/// Contains only fixed endpoint identifiers, numeric HTTP statuses, validated Gateway error codes,
/// and static descriptions. Never retains raw response bodies, redirect targets, credentials,
/// URLs, raw `reqwest`/`serde` messages, or Gateway prose.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StationInsightError {
    /// The selected `environment_id` is empty or outside the Gateway's safe key format.
    #[error("The selected environment id is not valid for {endpoint}.")]
    InvalidTarget { endpoint: StationInsightEndpoint },

    /// Authorization was denied or the session was revoked (Gateway 401/403, Station 401
    /// persisting after bounded refresh, or Station 403 missing `orchestration:read`).
    #[error("Access to Station {endpoint} was denied (HTTP {status}).")]
    AuthDenied {
        endpoint: StationInsightEndpoint,
        status: u16,
        code: Option<String>,
    },

    /// The held session returned by the Gateway is already expired according to its `expires_at`
    /// timestamp (local expiry validation, not an HTTP denial status).
    #[error("The held session for Station {endpoint} has already expired.")]
    SessionExpired { endpoint: StationInsightEndpoint },

    /// The target Station does not support this endpoint (older Station version answering HTTP
    /// 404, 405, or 501). Never coerced to zero activity or an empty provider list.
    #[error("The target Station does not support {endpoint} (HTTP {status}).")]
    Unsupported {
        endpoint: StationInsightEndpoint,
        status: u16,
    },

    /// The environment or Station is currently unavailable (asleep without waking, environment not
    /// found on Gateway, engine unavailable 503, 5xx, network failure, or Gateway session failure).
    /// Never coerced to zero activity.
    #[error("Station {endpoint} is currently unavailable.")]
    Unavailable {
        endpoint: StationInsightEndpoint,
        status: Option<u16>,
        code: Option<String>,
    },

    /// Resolving the held session or reading the Station endpoint exceeded its bounded timeout.
    #[error("Reading Station {endpoint} timed out.")]
    TimedOut { endpoint: StationInsightEndpoint },

    /// The Station answered with an HTTP redirect (`3xx`). Redirects are never followed.
    #[error("Station {endpoint} answered with a disallowed redirect (HTTP {status}).")]
    Redirected {
        endpoint: StationInsightEndpoint,
        status: u16,
    },

    /// The Gateway or Station answered for a different environment than the one requested.
    #[error("Station {endpoint} answered for a different environment than requested.")]
    WrongEnvironment { endpoint: StationInsightEndpoint },

    /// The Station or Gateway returned malformed, oversized, or contract-violating data.
    #[error("Station {endpoint} returned an invalid response.")]
    InvalidResponse {
        endpoint: StationInsightEndpoint,
        status: Option<u16>,
    },
}

/// Result alias for Station insight reads.
pub type StationInsightResult<T> = Result<T, StationInsightError>;

impl StationInsightError {
    /// Which fixed Station insight endpoint failed.
    #[must_use]
    pub const fn endpoint(&self) -> StationInsightEndpoint {
        match self {
            Self::InvalidTarget { endpoint }
            | Self::AuthDenied { endpoint, .. }
            | Self::SessionExpired { endpoint }
            | Self::Unsupported { endpoint, .. }
            | Self::Unavailable { endpoint, .. }
            | Self::TimedOut { endpoint }
            | Self::Redirected { endpoint, .. }
            | Self::WrongEnvironment { endpoint }
            | Self::InvalidResponse { endpoint, .. } => *endpoint,
        }
    }

    /// HTTP status associated with this failure, if any.
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::AuthDenied { status, .. }
            | Self::Unsupported { status, .. }
            | Self::Redirected { status, .. } => Some(*status),
            Self::Unavailable { status, .. } | Self::InvalidResponse { status, .. } => *status,
            Self::InvalidTarget { .. }
            | Self::SessionExpired { .. }
            | Self::TimedOut { .. }
            | Self::WrongEnvironment { .. } => None,
        }
    }

    /// True when the read was rejected for missing/revoked credentials or missing permissions.
    #[must_use]
    pub const fn is_auth_denied(&self) -> bool {
        matches!(self, Self::AuthDenied { .. })
    }

    /// True when local validation rejected an already-expired held session.
    #[must_use]
    pub const fn is_session_expired(&self) -> bool {
        matches!(self, Self::SessionExpired { .. })
    }

    /// True when the target Station does not expose this insight endpoint (e.g. older 404).
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }

    /// True when the target Station or environment is currently unavailable.
    #[must_use]
    pub const fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    fn from_held_session(endpoint: StationInsightEndpoint, error: HeldSessionError) -> Self {
        match error {
            HeldSessionError::Hold { error, status } => match error {
                HoldError::Denied { code, .. } => Self::AuthDenied {
                    endpoint,
                    status: status.filter(|s| matches!(s, 401 | 403)).unwrap_or(403),
                    code: Some(code.as_str().to_owned()),
                },
                HoldError::Refused {
                    status: refused_status,
                    code,
                    ..
                } if refused_status == 401 || refused_status == 403 => Self::AuthDenied {
                    endpoint,
                    status: refused_status,
                    code: Some(code.as_str().to_owned()),
                },
                HoldError::Refused {
                    status: refused_status,
                    code,
                    ..
                } => Self::Unavailable {
                    endpoint,
                    status: Some(refused_status),
                    code: Some(code.as_str().to_owned()),
                },
                HoldError::NotFound { code, .. } => Self::Unavailable {
                    endpoint,
                    status: status.or(Some(404)),
                    code: Some(code.as_str().to_owned()),
                },
                HoldError::Conflict { code } => Self::Unavailable {
                    endpoint,
                    status: status.or(Some(409)),
                    code: Some(code.as_str().to_owned()),
                },
                HoldError::UpstreamFailed { code } => Self::Unavailable {
                    endpoint,
                    status: status.or(Some(502)),
                    code: Some(code.as_str().to_owned()),
                },
                HoldError::OperationFailed { code, .. } => Self::Unavailable {
                    endpoint,
                    status: None,
                    code: code.map(|c| c.as_str().to_owned()),
                },
                HoldError::OperationCancelled { .. } => Self::Unavailable {
                    endpoint,
                    status: None,
                    code: Some("conn.session_hold_cancelled".to_owned()),
                },
                HoldError::TimedOut { .. } => Self::TimedOut { endpoint },
                HoldError::Mismatch { .. } => Self::WrongEnvironment { endpoint },
                HoldError::Malformed { status, .. } => Self::InvalidResponse {
                    endpoint,
                    status: Some(status),
                },
                HoldError::UnexpectedStatus { status, .. } => match status {
                    401 | 403 => Self::AuthDenied {
                        endpoint,
                        status,
                        code: None,
                    },
                    408 => Self::TimedOut { endpoint },
                    429 | 500..=599 => Self::Unavailable {
                        endpoint,
                        status: Some(status),
                        code: None,
                    },
                    _ => Self::InvalidResponse {
                        endpoint,
                        status: Some(status),
                    },
                },
                HoldError::OutOfOrder => Self::InvalidResponse {
                    endpoint,
                    status: None,
                },
            },
            HeldSessionError::Transport(GatewayError::PathNotAllowed) => {
                Self::InvalidTarget { endpoint }
            }
            HeldSessionError::Transport(GatewayError::Timeout) => Self::TimedOut { endpoint },
            HeldSessionError::Transport(_) => Self::Unavailable {
                endpoint,
                status: None,
                code: Some("conn.session_unreachable".to_owned()),
            },
            HeldSessionError::Destination { status }
            | HeldSessionError::InvalidExpiry { status } => Self::InvalidResponse {
                endpoint,
                status: Some(status),
            },
            HeldSessionError::Expired { .. } => Self::SessionExpired { endpoint },
            HeldSessionError::Cancelled => Self::Unavailable {
                endpoint,
                status: None,
                code: Some("conn.session_cancelled".to_owned()),
            },
        }
    }
}

/// Reads `GET /api/v1/status` for the selected environment and verifies its `environmentId`.
pub(crate) async fn read_station_status(
    transport: &(impl GatewayTransport + ?Sized),
    request: &HeldSessionRequest,
) -> StationInsightResult<StationStatus> {
    let endpoint = StationInsightEndpoint::Status;
    let status: StationStatus = read_station_json(transport, request, endpoint).await?;
    validate_status(status, &request.environment_id)
}

/// Reads `GET /api/v1/activity` for the selected environment.
pub(crate) async fn read_station_activity(
    transport: &(impl GatewayTransport + ?Sized),
    request: &HeldSessionRequest,
) -> StationInsightResult<StationActivity> {
    read_station_json(transport, request, StationInsightEndpoint::Activity).await
}

/// Reads `GET /api/v1/providers` for the selected environment.
pub(crate) async fn read_station_providers(
    transport: &(impl GatewayTransport + ?Sized),
    request: &HeldSessionRequest,
) -> StationInsightResult<StationProviders> {
    let endpoint = StationInsightEndpoint::Providers;
    let providers: StationProviders = read_station_json(transport, request, endpoint).await?;
    validate_providers(providers)
}

async fn read_station_json<T: DeserializeOwned>(
    transport: &(impl GatewayTransport + ?Sized),
    request: &HeldSessionRequest,
    endpoint: StationInsightEndpoint,
) -> StationInsightResult<T> {
    if !is_key(&request.environment_id) {
        return Err(StationInsightError::InvalidTarget { endpoint });
    }

    let overall_deadline = match request.limit {
        Some(limit) => {
            let capped = limit.min(MAX_DEADLINE);
            if capped.is_zero() {
                return Err(StationInsightError::TimedOut { endpoint });
            }
            Some(Instant::now() + capped)
        }
        None => None,
    };

    let tls = http_tls_config().map_err(|_| StationInsightError::Unavailable {
        endpoint,
        status: None,
        code: None,
    })?;
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| StationInsightError::Unavailable {
            endpoint,
            status: None,
            code: None,
        })?;

    for retry in [false, true] {
        let session_request = match overall_deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(StationInsightError::TimedOut { endpoint });
                }
                HeldSessionRequest {
                    environment_id: request.environment_id.clone(),
                    instance_id: request.instance_id,
                    limit: Some(remaining),
                }
            }
            None => request.clone(),
        };

        let session = read_held_session(transport, &session_request, std::future::pending())
            .await
            .map_err(|err| StationInsightError::from_held_session(endpoint, err))?;

        if session.environment_id != request.environment_id {
            return Err(StationInsightError::WrongEnvironment { endpoint });
        }

        let url =
            station_url(&session.url, endpoint).ok_or(StationInsightError::InvalidResponse {
                endpoint,
                status: None,
            })?;

        let call_timeout = match overall_deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(StationInsightError::TimedOut { endpoint });
                }
                remaining.min(STATION_INSIGHT_TIMEOUT)
            }
            None => STATION_INSIGHT_TIMEOUT,
        };

        match fetch_once(&client, url, &session.access_token, call_timeout, endpoint).await? {
            FetchStep::RetryUnauthorized if !retry => continue,
            FetchStep::RetryUnauthorized => {
                return Err(StationInsightError::AuthDenied {
                    endpoint,
                    status: 401,
                    code: None,
                });
            }
            FetchStep::Body(bytes) => {
                return serde_json::from_slice::<T>(&bytes).map_err(|_| {
                    StationInsightError::InvalidResponse {
                        endpoint,
                        status: Some(200),
                    }
                });
            }
        }
    }

    Err(StationInsightError::AuthDenied {
        endpoint,
        status: 401,
        code: None,
    })
}

enum FetchStep {
    RetryUnauthorized,
    Body(Vec<u8>),
}

async fn fetch_once(
    client: &reqwest::Client,
    url: Url,
    access_token: &str,
    timeout: Duration,
    endpoint: StationInsightEndpoint,
) -> StationInsightResult<FetchStep> {
    let request = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(access_token)
        .timeout(timeout);

    let outcome = tokio::time::timeout(timeout, async move {
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                StationInsightError::TimedOut { endpoint }
            } else {
                StationInsightError::Unavailable {
                    endpoint,
                    status: None,
                    code: None,
                }
            }
        })?;

        let status = response.status().as_u16();
        match status {
            401 => Ok(FetchStep::RetryUnauthorized),
            403 => Err(StationInsightError::AuthDenied {
                endpoint,
                status,
                code: None,
            }),
            300..=399 => Err(StationInsightError::Redirected { endpoint, status }),
            404 | 405 | 501 => Err(StationInsightError::Unsupported { endpoint, status }),
            408 => Err(StationInsightError::TimedOut { endpoint }),
            429 | 500..=599 => Err(StationInsightError::Unavailable {
                endpoint,
                status: Some(status),
                code: None,
            }),
            200 => read_bounded_body(response, endpoint)
                .await
                .map(FetchStep::Body),
            _ => Err(StationInsightError::InvalidResponse {
                endpoint,
                status: Some(status),
            }),
        }
    })
    .await;

    match outcome {
        Ok(result) => result,
        Err(_) => Err(StationInsightError::TimedOut { endpoint }),
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    endpoint: StationInsightEndpoint,
) -> StationInsightResult<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_STATION_RESPONSE_BYTES as u64)
    {
        return Err(StationInsightError::InvalidResponse {
            endpoint,
            status: Some(200),
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            StationInsightError::TimedOut { endpoint }
        } else {
            StationInsightError::Unavailable {
                endpoint,
                status: None,
                code: None,
            }
        }
    })? {
        if body.len().saturating_add(chunk.len()) > MAX_STATION_RESPONSE_BYTES {
            return Err(StationInsightError::InvalidResponse {
                endpoint,
                status: Some(200),
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn station_url(base: &Url, endpoint: StationInsightEndpoint) -> Option<Url> {
    let validated = server_url(base.as_str())?;
    let url = validated.join(endpoint.path()).ok()?;
    (url.origin() == validated.origin()
        && url.path() == endpoint.path()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn validate_status(
    status: StationStatus,
    expected_environment_id: &str,
) -> StationInsightResult<StationStatus> {
    let endpoint = StationInsightEndpoint::Status;
    if status.environment_id != expected_environment_id {
        return Err(StationInsightError::WrongEnvironment { endpoint });
    }
    if !is_safe_version(&status.version) || parse_rfc3339(&status.started_at).is_none() {
        return Err(StationInsightError::InvalidResponse {
            endpoint,
            status: Some(200),
        });
    }
    Ok(status)
}

fn validate_providers(providers: StationProviders) -> StationInsightResult<StationProviders> {
    let endpoint = StationInsightEndpoint::Providers;
    for provider in &providers.providers {
        if !is_safe_identifier(&provider.driver, 64)
            || !is_safe_identifier(&provider.instance_id, 128)
            || provider
                .installed_version
                .as_deref()
                .is_some_and(|version| !is_safe_version(version))
        {
            return Err(StationInsightError::InvalidResponse {
                endpoint,
                status: Some(200),
            });
        }
    }
    Ok(providers)
}

fn is_safe_identifier(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_safe_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

#[cfg(test)]
mod tests;
