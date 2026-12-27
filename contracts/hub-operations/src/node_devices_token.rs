//! HTTP-only device tokens for a macOS host with Simulators on.
use orbit_hub_shared_operations::{
    Body, DecodeError, ErrorCode, Location, Method, NODE_ACCESS_REQUIRED, NOT_FOUND_RESPONSE,
    Operation, PEER_IDENTITY_UNKNOWN, PEER_ORIGIN_FORBIDDEN, Parameter, Reply, Response, Scalar,
    Schema, VALIDATION_FAILED_RESPONSE, wire,
};

use crate::{
    DeviceToken,
    remote_control_token::{self as screen, UNSUPPORTED_PLATFORM},
};

/// `403 devices.agent_refused`: the caller is no authenticated Instance, the only caller an `agent` token is for.
pub const AGENT_REFUSED: ErrorCode = ErrorCode {
    status: 403,
    code: "devices.agent_refused",
};
/// `403 devices.agents_not_allowed`: `devices_allow_agents` is off on the Mac.
pub const AGENTS_NOT_ALLOWED: ErrorCode = ErrorCode {
    status: 403,
    code: "devices.agents_not_allowed",
};
/// `403 instance_caller.refused`: the call names an Instance its node cannot vouch for, or an Instance asks for a
/// scope other than `agent`.
pub const INSTANCE_REFUSED: ErrorCode = ErrorCode {
    status: 403,
    code: "instance_caller.refused",
};
/// `409 devices.unavailable`: Simulators are off on the Mac, or it has no WireGuard address.
pub const UNAVAILABLE: ErrorCode = ErrorCode {
    status: 409,
    code: "devices.unavailable",
};
/// `409 node.offline`: the Mac is not online.
pub const OFFLINE: ErrorCode = ErrorCode {
    status: 409,
    code: "node.offline",
};

/// The device token operation.
pub const OPERATION: Operation = Operation {
    name: "devices:node-token",
    operation_id: "devices-node-token",
    method: Method::Post,
    path: "/api/v1/nodes/{node}/devices/token",
    summary: "Issue a device token for a Mac",
    description: "Requires a grant to the node or Hub authority. The Hub signs single-use Ed25519 claims with `v` 2, `target_node`, viewer `node` and `wireguard_ip`, the requested `scope`, `iat`, `exp` 60 seconds later and a random `jti`. A Remote Control token does not work for devices, nor a device token for Remote Control. Connect at `http://<node wireguard_ip>:3790`. The Hub checks the `devices` setting and that the Mac is online, not the last platform report. `agent` is only for a Linux development Instance its host vouches for (`X-Orbit-Instance` with the host's node proof), which gets no other scope. It also needs `devices_allow_agents` on the Mac and a direct grant from the host to it: Hub authority does not stand in. The claims name the host and its address, never the Instance. No request body, Operation or node contact.",
    tags: &["Nodes"],
    auth: screen::OPERATION.auth,
    parameters: &[
        Parameter::Component {
            name: "node",
            location: Location::Path,
            component: "NodeName",
        },
        Parameter::Query {
            name: "scope",
            description: "`read` lists and watches running devices, `operate` also starts and controls them, `agent` does the same for a vouched Instance and is the only scope one gets.",
            schema: Scalar {
                ty: "string",
                format: None,
            },
            example: "operate",
        },
    ],
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The device token, its expiry and where to connect (`Cache-Control: no-store`).",
                schema: Schema::Data("DeviceToken"),
                examples: &[],
            },
            codes: &[],
            headers: &[screen::NO_STORE],
        },
        Response {
            status: 403,
            body: Body::Json {
                description: "The caller is not a registered WireGuard peer (`peer.identity_unknown`), the request comes from a browser origin (`peer.origin_forbidden`), the caller has no grant to the node (`node_access.required`), a caller that is no Instance asked for an `agent` token (`devices.agent_refused`), the Mac does not allow agents (`devices.agents_not_allowed`), or the call names an Instance its node cannot vouch for or asks for another scope for one (`instance_caller.refused`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[
                PEER_IDENTITY_UNKNOWN,
                PEER_ORIGIN_FORBIDDEN,
                NODE_ACCESS_REQUIRED,
                AGENT_REFUSED,
                AGENTS_NOT_ALLOWED,
                INSTANCE_REFUSED,
            ],
            headers: &[],
        },
        NOT_FOUND_RESPONSE,
        Response {
            status: 409,
            body: Body::Json {
                description: "The node does not run macOS (`node.unsupported_platform`), has Simulators off or lacks a WireGuard address (`devices.unavailable`), or is not online (`node.offline`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[UNSUPPORTED_PLATFORM, UNAVAILABLE, OFFLINE],
            headers: &[],
        },
        VALIDATION_FAILED_RESPONSE,
    ],
};

/// The `200` answer.
pub type Answer = DeviceToken;

/// The `200` answer's body, sent with `Cache-Control: no-store`.
pub fn to_body(answer: &Answer) -> serde_json::Value {
    wire::data(answer)
}

/// Reads the token or a documented refusal.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, wire::data_of)
}
