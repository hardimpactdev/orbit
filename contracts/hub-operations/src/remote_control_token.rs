//! `POST /api/v1/instances/{instance}/remote-control/token` (`remote-control:token`).
//!
//! Issues a short-lived, single-use Remote Control connect token for a macOS `VMPal` Instance: the proof a guest checks
//! offline, with the Hub's public key, before it lets a viewer watch, type and share the clipboard. The caller needs a
//! grant to the Instance's node or Gateway authority. No request body, no Operation and no node contact. The answer
//! names where the viewer connects: the Instance's Remote Control private route. Three refusals share `409`: branch on
//! the code.

use orbit_gateway_operations::{
    Access, Auth, Body, DecodeError, ErrorCode, FORBIDDEN, Header, Location, Method,
    NOT_FOUND_RESPONSE, Operation, Parameter, Reply, Response, Schema, wire,
};

use crate::RemoteControlToken;

/// `409 instance.lifecycle_conflict`: the Instance is not active and awake, so no viewer can connect.
pub const LIFECYCLE_CONFLICT: ErrorCode =
    orbit_gateway_operations::instance_wake::LIFECYCLE_CONFLICT;
/// `409 node.unsupported_platform`: the Instance is not a macOS `VMPal` Instance, so it has no Remote Control.
pub const UNSUPPORTED_PLATFORM: ErrorCode = ErrorCode {
    status: 409,
    code: "node.unsupported_platform",
};

/// `409 remote_control.unavailable`: the macOS `VMPal` Instance has no Remote Control port, because it was created
/// before Remote Control had one. It has Remote Control once it is created again.
pub const UNAVAILABLE: ErrorCode = ErrorCode {
    status: 409,
    code: "remote_control.unavailable",
};

/// The token's `Cache-Control`: the answer carries a connect token.
pub const NO_STORE: Header = Header {
    name: "Cache-Control",
    value: "no-store",
    description: "Always `no-store`: the answer carries a connect token.",
};

/// The HTTP-only success response for both token targets.
pub(super) const SUCCESS: Response = Response {
    status: 200,
    body: Body::Json {
        description: "The connect token, its expiry and where to connect (`Cache-Control: no-store`).",
        schema: Schema::Data("RemoteControlToken"),
        examples: &[],
    },
    codes: &[],
    headers: &[NO_STORE],
};

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "remote-control:token",
    operation_id: "remote-control-token",
    method: Method::Post,
    path: "/api/v1/instances/{instance}/remote-control/token",
    summary: "Issue a Remote Control connect token",
    description: "Issues a connect token for a macOS `VMPal` Instance's Remote Control (`200 OK` with `Cache-Control: no-store`). A grant to the Instance's node, or Gateway authority, means full control: watch, input and clipboard. The token is `base64url(claims JSON).base64url(ed25519 signature)`, signed with the Hub's Remote Control key. Its claims are `v` (1), `instance_id`, the calling `node` and its `wireguard_ip`, `scope` (`control`), `iat`, `exp` (60 seconds after `iat`) and a random 128-bit `jti`. The guest verifies it offline and accepts each `jti` once. `url` is where the viewer connects: the Instance's Remote Control private route, `http://<node private address>:<Remote Control port>`. `409 node.unsupported_platform` when the Instance is not a macOS `VMPal` Instance, `409 remote_control.unavailable` when it was created before Remote Control had its own port (it has Remote Control once created again), `409 instance.lifecycle_conflict` when it is not active and awake. No Operation, node contact or record.",
    tags: &["Instances"],
    auth: Auth {
        access: Access::ServingNodeGrant,
        http_only: true,
    },
    parameters: &[Parameter::Component {
        name: "instance",
        location: Location::Path,
        component: "InstanceId",
    }],
    request_schema: None,
    responses: &[
        SUCCESS,
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
        Response {
            status: 409,
            body: Body::Json {
                description: "The Instance is not a macOS `VMPal` Instance (`node.unsupported_platform`), has no Remote Control port (`remote_control.unavailable`), or is not active and awake (`instance.lifecycle_conflict`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[UNSUPPORTED_PLATFORM, UNAVAILABLE, LIFECYCLE_CONFLICT],
            headers: &[],
        },
    ],
};

/// The `200` answer.
pub type Answer = RemoteControlToken;

/// The `200` answer's body, `{"data": {"token": ..., "expires_at": ..., "url": ...}}`. Sent with [`NO_STORE`].
pub fn to_body(answer: &Answer) -> serde_json::Value {
    wire::data(answer)
}

/// Reads the token or a documented refusal from a status and body.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, |status, body| match status {
        200 => wire::data_of(status, body),
        _ => Err(DecodeError::UndocumentedStatus(status)),
    })
}
