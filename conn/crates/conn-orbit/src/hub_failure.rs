//! Why a Hub read for a connection ended without a confirmed session, in words a client can
//! show, and whether a session the device saved may stand in for the Hub's confirmation.
//!
//! [`OrbitFleetClient::resolve_environment_connect_for`](crate::OrbitFleetClient::resolve_environment_connect_for)
//! returns a [`ProfileError`]. Clients used to fold every such error into "the Gateway is
//! unreachable", so a Hub that answered a TLS error, a `5xx`, a hold that ran out of time or an
//! explicit refusal all read the same. [`HubFailure::of`] keeps them apart:
//!
//! - **Passing troubles** ([`HubFailure::Unreachable`], [`HubFailure::Certificate`],
//!   [`HubFailure::Held`], [`HubFailure::Server`], [`HubFailure::InvalidResponse`]): the Hub could
//!   not confirm now. A saved session for the same environment may reconnect over WireGuard on
//!   its own bearer, which the Conn Server still checks.
//! - **Refusals** ([`HubFailure::NotANode`], [`HubFailure::AccessDenied`],
//!   [`HubFailure::NotFound`], [`HubFailure::Refused`]): the Hub answered and said no. A saved
//!   bearer never stands in for these, so revoking access on the Hub still closes the device out.

use crate::profile::ProfileError;

/// What kind of end a Hub read for a connection had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HubFailure {
    /// No answer: no route, a refused connection, a name that did not resolve, or a timeout.
    Unreachable,
    /// The TLS handshake with the Gateway failed, or the platform did not trust its certificate.
    Certificate,
    /// The Hub is still holding or preparing the session: a hold that ran out of time, a pending
    /// or unavailable session, a failed or cancelled hold Operation.
    Held,
    /// The Gateway answered with a server error (`5xx`).
    Server {
        /// The HTTP status.
        status: u16,
    },
    /// The Gateway answered something this contract does not describe, or a held session that
    /// is not usable (bad URL, expiry, shape).
    InvalidResponse,
    /// `403 peer.identity_unknown`: this device is not an active Orbit Node.
    NotANode,
    /// `401`, or a `403` other than `peer.identity_unknown`: no access, or it was revoked.
    AccessDenied,
    /// `404`: the Hub does not know the environment.
    NotFound,
    /// Another refusal: a `4xx`, a disabled extension, an unsupported Gateway, or a session the
    /// Hub confirmed for another environment.
    Refused {
        /// The HTTP status, `0` when there was none.
        status: u16,
    },
}

impl HubFailure {
    /// Classifies a Hub connection error.
    #[must_use]
    pub fn of(error: &ProfileError) -> Self {
        match error {
            ProfileError::Unreachable(message) => {
                if is_certificate_error(message) {
                    Self::Certificate
                } else {
                    Self::Unreachable
                }
            }
            ProfileError::InvalidResponse { .. } => Self::InvalidResponse,
            ProfileError::VersionConflict
            | ProfileError::PreviewOnlyRoute
            | ProfileError::Unsupported => Self::Refused { status: 0 },
            ProfileError::Gateway { code, status, .. } => classify_gateway(*status, code),
        }
    }

    /// The Hub could not confirm now, for a reason that may pass; it did not refuse. Only then
    /// may a saved session for the same environment reconnect on its own bearer.
    #[must_use]
    pub fn saved_session_may_stand_in(self) -> bool {
        matches!(
            self,
            Self::Unreachable
                | Self::Certificate
                | Self::Held
                | Self::Server { .. }
                | Self::InvalidResponse
        )
    }

    /// Trying again later may succeed without anything changing on the Hub.
    #[must_use]
    pub fn is_transient(self) -> bool {
        self.saved_session_may_stand_in()
    }
}

fn classify_gateway(status: u16, code: &str) -> HubFailure {
    match (status, code) {
        (403, "peer.identity_unknown") => HubFailure::NotANode,
        (401 | 403, _) => HubFailure::AccessDenied,
        (404, _) => HubFailure::NotFound,
        (409, "extension.disabled") => HubFailure::Refused { status },
        // The Hub confirmed another environment's session: never a passing trouble.
        (_, "conn.session_mismatch") => HubFailure::Refused { status },
        (
            _,
            "conn.session_timeout"
            | "conn.session_pending"
            | "conn.session_hold_failed"
            | "conn.session_hold_cancelled"
            | "conn.session_cancelled"
            | "conn.environment_unavailable",
        )
        | (409, _) => HubFailure::Held,
        (
            _,
            "conn.session_malformed"
            | "conn.session_unexpected_status"
            | "conn.session_destination_invalid"
            | "conn.session_expiry_invalid"
            | "conn.session_expired"
            | "conn.session_internal",
        ) => HubFailure::InvalidResponse,
        (500..=599, _) => HubFailure::Server { status },
        _ => HubFailure::Refused { status },
    }
}

/// A network error that came from the TLS handshake or certificate verification.
fn is_certificate_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "certificate",
        "tls",
        "handshake",
        "unknownissuer",
        "x509",
        "ssl",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway(status: u16, code: &str) -> ProfileError {
        ProfileError::Gateway {
            code: code.to_owned(),
            message: "message".to_owned(),
            status,
        }
    }

    #[test]
    fn passing_troubles_let_a_saved_session_stand_in() {
        for (error, expected) in [
            (
                ProfileError::Unreachable("error sending request: connection refused".to_owned()),
                HubFailure::Unreachable,
            ),
            (
                ProfileError::Unreachable(
                    "error sending request: invalid peer certificate: UnknownIssuer".to_owned(),
                ),
                HubFailure::Certificate,
            ),
            (gateway(504, "conn.session_timeout"), HubFailure::Held),
            (gateway(409, "conn.session_pending"), HubFailure::Held),
            (
                gateway(409, "conn.environment_unavailable"),
                HubFailure::Held,
            ),
            (gateway(0, "conn.session_hold_failed"), HubFailure::Held),
            (
                gateway(502, "conn.session_failed"),
                HubFailure::Server { status: 502 },
            ),
            (gateway(503, "http.503"), HubFailure::Server { status: 503 }),
            (
                gateway(200, "conn.session_malformed"),
                HubFailure::InvalidResponse,
            ),
            (
                gateway(200, "conn.session_expired"),
                HubFailure::InvalidResponse,
            ),
            (
                ProfileError::InvalidResponse {
                    path: "/environments/x/session".to_owned(),
                },
                HubFailure::InvalidResponse,
            ),
        ] {
            let failure = HubFailure::of(&error);
            assert_eq!(failure, expected, "{error:?}");
            assert!(failure.saved_session_may_stand_in(), "{error:?}");
            assert!(failure.is_transient(), "{error:?}");
        }
    }

    #[test]
    fn refusals_never_let_a_saved_session_stand_in() {
        for (error, expected) in [
            (gateway(403, "peer.identity_unknown"), HubFailure::NotANode),
            (
                gateway(403, "node_access.required"),
                HubFailure::AccessDenied,
            ),
            (gateway(401, "auth.required"), HubFailure::AccessDenied),
            // A denial whose body never arrived keeps its status (`gateway::read_answer`).
            (
                gateway(403, "gateway.request_failed"),
                HubFailure::AccessDenied,
            ),
            (gateway(404, "gateway.request_failed"), HubFailure::NotFound),
            (
                gateway(403, "conn.session_malformed"),
                HubFailure::AccessDenied,
            ),
            (
                gateway(404, "conn.environment_not_found"),
                HubFailure::NotFound,
            ),
            (
                gateway(409, "extension.disabled"),
                HubFailure::Refused { status: 409 },
            ),
            (
                gateway(200, "conn.session_mismatch"),
                HubFailure::Refused { status: 200 },
            ),
            (
                gateway(422, "http.422"),
                HubFailure::Refused { status: 422 },
            ),
            (ProfileError::Unsupported, HubFailure::Refused { status: 0 }),
        ] {
            let failure = HubFailure::of(&error);
            assert_eq!(failure, expected, "{error:?}");
            assert!(!failure.saved_session_may_stand_in(), "{error:?}");
        }
    }
}
