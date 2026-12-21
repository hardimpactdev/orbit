//! Orbit Gateway HTTP operations, each defined once.
//!
//! An [`Operation`] is the whole public contract of one route: its Gateway name and OpenAPI
//! `operationId`, method and path, parameters, who may call it, and every answer by status with
//! its stable error codes and fixed headers. The Gateway registers and answers the route from it,
//! Conn's clients read the answers with the wire types beside it, and `orbit-gateway-openapi`
//! derives the route's OpenAPI 3.1 operation from the same value.
//!
//! Only the routes migrated so far are here ([`conn_environment_session`], [`operation_show`],
//! [`instance_wake`], [`conn_me`], [`instance_resolve`], [`project_destination_resolve`],
//! [`remote_control_token`]);
//! every other route is still written by hand in `docs/openapi.json`. The body schemas these
//! routes name are derived from the wire types ([`schema`], with the `schema` feature) and
//! published as that document's components, which the remaining routes share. Shared parameters
//! and answers (`ConnEnvironmentId`, `InstanceId`, `IdempotencyKey`, `Forbidden`, `NotFound`,
//! `ValidationFailed`) stay in the document and are named, never copied.
//!
//! No transport, retries or business rules: a definition says what the wire carries, not how to
//! send it or when to read again.

pub mod conn_environment_session;
pub mod conn_me;
pub mod instance_resolve;
pub mod instance_wake;
mod kernel;
mod network;
pub mod operation_show;
pub mod project_destination_resolve;
pub mod remote_control_token;
#[cfg(feature = "schema")]
pub mod schema;
pub mod task;
mod time;
mod wire;

pub use kernel::KernelObservation;
pub use network::{
    BrokerConnectionState, BrokerHealth, BrokerObservation, DnsProbeHealth, DnsProbeObservation,
    DnsProbeOutcome, DnsResolutionHealth, DnsResolutionObservation, DnsResolverSource,
    HealthReason, HealthStatus, PrivateRouteHealth, WireGuardHealth, WireGuardInterfaceState,
    WireGuardObservation, WireGuardPeerHealth, WireGuardPeerObservation, WireGuardPeerPath,
};
pub use time::{
    DnsObservation, MAX_HEALTHY_OFFSET_MICROS, ObservedUdpEndpoint, TimeObservation, TimeSourceKind,
};
pub use wire::{
    BoundProfile, ConnMe, DecodeError, ErrorBody, ErrorDetail, HeldSession, InstanceResolution,
    OperationRecord, OperationStatus, ProgressPhase, ProjectDestination, RemoteControlToken, Reply,
    TokenType,
};

/// The prefix the Gateway mounts every API route under.
pub const API_PREFIX: &str = "/api/v1";

/// Every operation defined here, in the order the exporter places them.
pub const OPERATIONS: &[&Operation] = &[
    &conn_environment_session::OPERATION,
    &operation_show::OPERATION,
    &instance_wake::OPERATION,
    &conn_me::OPERATION,
    &instance_resolve::OPERATION,
    &project_destination_resolve::OPERATION,
    &remote_control_token::OPERATION,
];

/// An HTTP method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// `GET`
    Get,
    /// `POST`
    Post,
    /// `PUT`
    Put,
    /// `PATCH`
    Patch,
    /// `DELETE`
    Delete,
}

impl Method {
    /// The method as HTTP writes it (`GET`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }

    /// The method as an OpenAPI path item key (`get`).
    pub const fn openapi_key(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Post => "post",
            Self::Put => "put",
            Self::Patch => "patch",
            Self::Delete => "delete",
        }
    }
}

/// One Gateway API operation.
#[derive(Debug)]
pub struct Operation {
    /// The Gateway's operation name (`conn:environment:session`): its route, MCP tool and Activity name.
    pub name: &'static str,
    /// The OpenAPI `operationId` (`conn-environment-session`).
    pub operation_id: &'static str,
    /// The HTTP method.
    pub method: Method,
    /// The full path template, with [`API_PREFIX`] (`/api/v1/operations/{id}`).
    pub path: &'static str,
    /// One-line summary.
    pub summary: &'static str,
    /// The operation's description, Markdown.
    pub description: &'static str,
    /// OpenAPI tags.
    pub tags: &'static [&'static str],
    /// Who may call the operation.
    pub auth: Auth,
    /// Path, query and header parameters, in order.
    pub parameters: &'static [Parameter],
    /// Every documented answer, by ascending status.
    pub responses: &'static [Response],
}

impl Operation {
    /// The path template under [`API_PREFIX`], as the Gateway registers it (`/operations/{id}`).
    pub fn route(&self) -> &'static str {
        self.path.strip_prefix(API_PREFIX).unwrap_or(self.path)
    }

    /// The documented answer with this status.
    pub fn response(&self, status: u16) -> Option<&'static Response> {
        let responses: &'static [Response] = self.responses;
        responses.iter().find(|r| r.status == status)
    }

    /// The documented refusal with this status and code. Several codes may share a status (`409`).
    pub fn refusal(&self, status: u16, code: &str) -> Option<&'static ErrorCode> {
        self.response(status)?.codes.iter().find(|c| c.code == code)
    }

    /// Every stable error code the operation documents, by status then declaration order.
    pub fn error_codes(&self) -> impl Iterator<Item = &'static ErrorCode> {
        let responses: &'static [Response] = self.responses;
        responses.iter().flat_map(|r| r.codes.iter())
    }
}

/// Who may call an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Auth {
    /// How the Gateway admits the caller.
    pub access: Access,
    /// The operation is HTTP only, never an MCP tool: its answer carries a secret no transcript may hold.
    pub http_only: bool,
}

/// How the Gateway admits a caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// No identity (OpenAPI `security: []`).
    Public,
    /// A registered WireGuard peer (`403 peer.identity_unknown` otherwise).
    WireGuardPeer,
    /// A registered WireGuard peer with a direct access grant to the node that serves the resource, or that
    /// node itself (`403 node_access.required` otherwise).
    ServingNodeGrant,
    /// A registered WireGuard peer with Gateway authority or a direct access grant to any node
    /// (`403 node_access.required` otherwise): the Gateway's collection scope.
    AnyNodeGrant,
}

impl Access {
    /// The `403` codes the Gateway's admission middleware answers before the handler runs, so every
    /// operation behind it documents them. Public routes are not behind it.
    pub const fn refusals(self) -> &'static [ErrorCode] {
        match self {
            Self::Public => &[],
            Self::WireGuardPeer => &[PEER_IDENTITY_UNKNOWN, PEER_ORIGIN_FORBIDDEN],
            Self::ServingNodeGrant | Self::AnyNodeGrant => &[
                PEER_IDENTITY_UNKNOWN,
                PEER_ORIGIN_FORBIDDEN,
                NODE_ACCESS_REQUIRED,
            ],
        }
    }
}

/// One parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parameter {
    /// A shared parameter in the document's `components/parameters`, named by its component key. The
    /// component owns its description and example.
    Component {
        /// The parameter's name on the wire (`environment`).
        name: &'static str,
        /// Where it is sent.
        location: Location,
        /// The component key (`ConnEnvironmentId`).
        component: &'static str,
    },
    /// A required path parameter this operation owns.
    Path {
        /// The parameter's name (`id`).
        name: &'static str,
        /// Its description.
        description: &'static str,
        /// Its scalar schema.
        schema: Scalar,
        /// An example value.
        example: &'static str,
    },
    /// A required query parameter this operation owns, sent once.
    Query {
        /// The parameter's name (`domain`).
        name: &'static str,
        /// Its description.
        description: &'static str,
        /// Its scalar schema.
        schema: Scalar,
        /// An example value.
        example: &'static str,
    },
}

impl Parameter {
    /// The parameter's name on the wire.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Component { name, .. } | Self::Path { name, .. } | Self::Query { name, .. } => {
                name
            }
        }
    }

    /// Where the parameter is sent.
    pub const fn location(&self) -> Location {
        match self {
            Self::Component { location, .. } => *location,
            Self::Path { .. } => Location::Path,
            Self::Query { .. } => Location::Query,
        }
    }
}

/// Where a parameter is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// In the path template.
    Path,
    /// In the query string.
    Query,
    /// In a request header.
    Header,
}

impl Location {
    /// The OpenAPI `in` value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Query => "query",
            Self::Header => "header",
        }
    }
}

/// A scalar schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scalar {
    /// The JSON Schema type (`string`).
    pub ty: &'static str,
    /// The JSON Schema format (`uuid`).
    pub format: Option<&'static str>,
}

/// One documented answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    /// The HTTP status.
    pub status: u16,
    /// The answer's description and body.
    pub body: Body,
    /// The stable error codes this status carries; empty for a success. A client branches on the code.
    pub codes: &'static [ErrorCode],
    /// Headers the answer always carries with a fixed value.
    pub headers: &'static [Header],
}

impl Response {
    /// Whether the status is a success (2xx).
    pub const fn is_success(&self) -> bool {
        self.status >= 200 && self.status < 300
    }
}

/// An answer's description and body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    /// A shared answer in the document's `components/responses`, which owns its description and body.
    Component(&'static str),
    /// A JSON body this operation describes.
    Json {
        /// The answer's description. It names each of the response's codes in backticks.
        description: &'static str,
        /// The body's schema.
        schema: Schema,
        /// Named examples, each one answer of a shared contract fixture.
        examples: &'static [Example],
    },
}

/// A body schema: a component schema a wire type derives (`ConnHeldSession`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schema {
    /// The component schema itself (`OperationEnvelope`).
    Component(&'static str),
    /// `{ "data": <component> }`, with `data` required.
    Data(&'static str),
}

/// A named example: one answer of a fixture under `contracts/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Example {
    /// The example's name in the document.
    pub name: &'static str,
    /// Its one-line summary.
    pub summary: &'static str,
    /// The fixture file under `contracts/` (`conn-session.json`).
    pub file: &'static str,
    /// The fixture's key; its `answer` is the example's value.
    pub key: &'static str,
}

/// A header an answer always carries with one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The header name (`Cache-Control`).
    pub name: &'static str,
    /// Its fixed value (`no-store`).
    pub value: &'static str,
    /// Why the answer carries it.
    pub description: &'static str,
}

/// A stable error code and the status it is sent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorCode {
    /// The HTTP status.
    pub status: u16,
    /// The code in the error body's `error.code` (`conn.session_pending`).
    pub code: &'static str,
}

/// `404 not_found`, the shared `NotFound` answer.
pub const NOT_FOUND: ErrorCode = ErrorCode {
    status: 404,
    code: "not_found",
};
/// `403 peer.identity_unknown`: the caller is not a registered WireGuard peer.
pub const PEER_IDENTITY_UNKNOWN: ErrorCode = ErrorCode {
    status: 403,
    code: "peer.identity_unknown",
};
/// `403 peer.origin_forbidden`: a cross-origin browser request.
pub const PEER_ORIGIN_FORBIDDEN: ErrorCode = ErrorCode {
    status: 403,
    code: "peer.origin_forbidden",
};
/// `403 node_access.required`: the caller has no access grant to the serving node.
pub const NODE_ACCESS_REQUIRED: ErrorCode = ErrorCode {
    status: 403,
    code: "node_access.required",
};

/// `409 extension.disabled`: the extension that owns the route is switched off.
pub const EXTENSION_DISABLED: ErrorCode = ErrorCode {
    status: 409,
    code: "extension.disabled",
};
/// `409 operation.idempotency_conflict`: the `Idempotency-Key` belongs to another request.
pub const IDEMPOTENCY_CONFLICT: ErrorCode = ErrorCode {
    status: 409,
    code: "operation.idempotency_conflict",
};
/// `422 validation.failed`, the shared `ValidationFailed` answer.
pub const VALIDATION_FAILED: ErrorCode = ErrorCode {
    status: 422,
    code: "validation.failed",
};

/// The shared `Forbidden` answer and its codes.
pub(crate) const FORBIDDEN: Response = Response {
    status: 403,
    body: Body::Component("Forbidden"),
    codes: &[
        PEER_IDENTITY_UNKNOWN,
        PEER_ORIGIN_FORBIDDEN,
        NODE_ACCESS_REQUIRED,
    ],
    headers: &[],
};

/// The shared `NotFound` answer.
pub(crate) const NOT_FOUND_RESPONSE: Response = Response {
    status: 404,
    body: Body::Component("NotFound"),
    codes: &[NOT_FOUND],
    headers: &[],
};

/// The shared `ValidationFailed` answer.
pub(crate) const VALIDATION_FAILED_RESPONSE: Response = Response {
    status: 422,
    body: Body::Component("ValidationFailed"),
    codes: &[VALIDATION_FAILED],
    headers: &[],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_operation_is_well_formed() {
        for op in OPERATIONS {
            assert!(op.path.starts_with(API_PREFIX), "{}", op.name);
            assert_eq!(op.route(), &op.path[API_PREFIX.len()..], "{}", op.name);
            let statuses: Vec<u16> = op.responses.iter().map(|r| r.status).collect();
            let mut sorted = statuses.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(statuses, sorted, "{}: ascending, unique statuses", op.name);
            for r in op.responses {
                assert_eq!(
                    r.is_success(),
                    r.codes.is_empty(),
                    "{} {}",
                    op.name,
                    r.status
                );
                for c in r.codes {
                    assert_eq!(c.status, r.status, "{} {}", op.name, c.code);
                }
            }
            for p in op
                .parameters
                .iter()
                .filter(|p| p.location() == Location::Path)
            {
                assert!(
                    op.path.contains(&format!("{{{}}}", p.name())),
                    "{}: {} is in the path",
                    op.name,
                    p.name()
                );
            }
        }
    }

    #[test]
    fn admission_refusals_are_documented() {
        for op in OPERATIONS {
            for code in op.auth.access.refusals() {
                assert_eq!(
                    op.refusal(code.status, code.code),
                    Some(code),
                    "{}: the admission middleware answers {} {}",
                    op.name,
                    code.status,
                    code.code
                );
            }
        }
    }

    #[test]
    fn same_status_refusals_stay_apart() {
        let op = &conn_environment_session::OPERATION;
        let conflicts: Vec<&str> = op
            .response(409)
            .map_or(Vec::new(), |r| r.codes.iter().map(|c| c.code).collect());
        assert_eq!(
            conflicts,
            [
                "conn.admin_session_expired",
                "conn.environment_unavailable",
                "conn.session_pending"
            ]
        );
        assert_eq!(
            op.refusal(409, "conn.session_pending"),
            Some(&conn_environment_session::SESSION_PENDING)
        );
        assert_eq!(op.refusal(502, "conn.session_pending"), None);
        assert_eq!(op.refusal(409, "conn.session_failed"), None);
    }
}
