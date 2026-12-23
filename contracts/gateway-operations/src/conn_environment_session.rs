//! `GET /api/v1/conn/environments/{environment}/session` (`conn:environment:session`).
//!
//! Reads the calling node's held bearer session for a host Node's or an Instance's Conn Server
//! (`200`, `Cache-Control: no-store`), or starts `conn.session_hold` and answers its Operation
//! (`202`). Three refusals share `409`: branch on the code.

use crate::{
    Access, Auth, Body, DecodeError, ErrorCode, Example, FORBIDDEN, Header, HeldSession, Location,
    Method, NOT_FOUND_RESPONSE, Operation, OperationRecord, Parameter, Reply, Response, Schema,
};

/// The fixture the documented examples come from.
const FIXTURE: &str = "conn-session.json";

/// `409 conn.session_pending`: node access is changing; read again.
pub const SESSION_PENDING: ErrorCode = ErrorCode {
    status: 409,
    code: "conn.session_pending",
};
/// `409 conn.environment_unavailable`: the Instance is not active, or the host server, its node's Technician, or a
/// Conn Server on that node serving the environment cannot be reached.
pub const ENVIRONMENT_UNAVAILABLE: ErrorCode = ErrorCode {
    status: 409,
    code: "conn.environment_unavailable",
};
/// `409 conn.admin_session_expired`: the host server refused the Gateway's admin session, which revokes the held
/// session, so none is issued.
pub const ADMIN_SESSION_EXPIRED: ErrorCode = ErrorCode {
    status: 409,
    code: "conn.admin_session_expired",
};
/// `502 conn.session_failed`: the host node's Technician failed to issue the session.
pub const SESSION_FAILED: ErrorCode = ErrorCode {
    status: 502,
    code: "conn.session_failed",
};

/// The held session's `Cache-Control`: the answer carries a bearer token.
pub const NO_STORE: Header = Header {
    name: "Cache-Control",
    value: "no-store",
    description: "Always `no-store`: the answer carries a bearer token.",
};

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "conn:environment:session",
    operation_id: "conn-environment-session",
    method: Method::Get,
    path: "/api/v1/conn/environments/{environment}/session",
    summary: "Read a held Conn Server session",
    description: "Returns the calling node's held bearer session for a host Node's or development Instance's Conn Server (`200 OK` with `Cache-Control: no-store`), or starts `conn.session_hold` (`202 Accepted`) to mint an Instance session. A host Node's session is issued during the request by that node's Technician, through its installed Conn Server's CLI, never through a pairing link: `409 conn.admin_session_expired` when that server refuses the Gateway's admin session that would revoke it, `409 conn.environment_unavailable` when the server or the node's Technician cannot be reached or no Conn Server on the node serves the environment, and `502 conn.session_failed` when the Technician fails to issue.",
    tags: &["Conn"],
    auth: Auth {
        access: Access::ServingNodeGrant,
        http_only: true,
    },
    parameters: &[Parameter::Component {
        name: "environment",
        location: Location::Path,
        component: "ConnEnvironmentId",
    }],
    request_schema: None,
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The calling node's held bearer session (`Cache-Control: no-store`).",
                schema: Schema::Data("ConnHeldSession"),
                examples: &[Example {
                    name: "held",
                    summary: "A held session that lasts until revoked",
                    file: FIXTURE,
                    key: "held",
                }],
            },
            codes: &[],
            headers: &[NO_STORE],
        },
        Response {
            status: 202,
            body: Body::Json {
                description: "Accepted. Returns the running `conn.session_hold` Operation. Its consumer can poll it with `operation:show` while it has access to the serving node.",
                schema: Schema::Component("OperationEnvelope"),
                examples: &[Example {
                    name: "pending",
                    summary: "A running conn.session_hold",
                    file: FIXTURE,
                    key: "pending",
                }],
            },
            codes: &[],
            headers: &[],
        },
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
        Response {
            status: 409,
            body: Body::Json {
                description: "Conflict (`conn.admin_session_expired`, `conn.environment_unavailable`, `conn.session_pending`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[
                    Example {
                        name: "session_pending",
                        summary: "Node access is changing; read again",
                        file: FIXTURE,
                        key: "session_pending",
                    },
                    Example {
                        name: "environment_unavailable",
                        summary: "The Instance is not active, or the host server or its Technician cannot be reached",
                        file: FIXTURE,
                        key: "environment_unavailable",
                    },
                    Example {
                        name: "admin_session_expired",
                        summary: "The host server refused the admin session that would revoke the session",
                        file: FIXTURE,
                        key: "admin_session_expired",
                    },
                ],
            },
            codes: &[
                ADMIN_SESSION_EXPIRED,
                ENVIRONMENT_UNAVAILABLE,
                SESSION_PENDING,
            ],
            headers: &[],
        },
        Response {
            status: 502,
            body: Body::Json {
                description: "The host node's Technician failed to issue the session (`conn.session_failed`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[Example {
                    name: "session_failed",
                    summary: "The host node's Technician failed to issue",
                    file: FIXTURE,
                    key: "session_failed",
                }],
            },
            codes: &[SESSION_FAILED],
            headers: &[],
        },
    ],
};

/// A success answer, by status.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// `200`: the held session. Sent with [`NO_STORE`].
    Held(HeldSession),
    /// `202`: the running `conn.session_hold` Operation, with its full public input.
    Pending(Box<OperationRecord>),
}

impl Answer {
    /// The answer's status.
    pub const fn status(&self) -> u16 {
        match self {
            Self::Held(_) => 200,
            Self::Pending(_) => 202,
        }
    }

    /// The fixed headers the answer carries.
    pub fn headers(&self) -> &'static [Header] {
        OPERATION.response(self.status()).map_or(&[], |r| r.headers)
    }

    /// The answer's body, `{"data": ...}`.
    pub fn to_body(&self) -> serde_json::Value {
        match self {
            Self::Held(session) => crate::wire::data(session),
            Self::Pending(op) => crate::wire::data(op),
        }
    }

    /// Reads an answer or a documented refusal from a status and body.
    pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Self>, DecodeError> {
        crate::wire::decode(&OPERATION, status, body, |status, body| match status {
            200 => crate::wire::data_of(status, body).map(Self::Held),
            202 => crate::wire::data_of(status, body).map(|op| Self::Pending(Box::new(op))),
            _ => Err(DecodeError::UndocumentedStatus(status)),
        })
    }
}
