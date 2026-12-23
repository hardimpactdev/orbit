//! HTTP-only Remote Control grants for an opted-in macOS host.
use orbit_gateway_operations::{
    Body, DecodeError, FORBIDDEN, Location, Method, NOT_FOUND_RESPONSE, Operation, Parameter,
    Reply, Response, Schema, wire,
};

use crate::remote_control_token::{self as instance, Answer, UNAVAILABLE, UNSUPPORTED_PLATFORM};

/// The node token operation.
pub const OPERATION: Operation = Operation {
    name: "remote-control:node-token",
    operation_id: "remote-control-node-token",
    method: Method::Post,
    path: "/api/v1/nodes/{node}/remote-control/token",
    summary: "Issue a Remote Control connect token for a Mac",
    description: "Requires a grant to the node or Gateway authority. The Hub signs single-use Ed25519 claims with `v` 2, `target_node`, viewer `node` and `wireguard_ip`, `scope` control, `iat`, `exp` 60 seconds later and a random `jti`. Connect at `http://<node wireguard_ip>:3780`. The Hub checks the setting independently of the last readiness report. No request body or node contact.",
    tags: &["Nodes"],
    auth: instance::OPERATION.auth,
    parameters: &[Parameter::Component {
        name: "node",
        location: Location::Path,
        component: "NodeName",
    }],
    request_schema: None,
    responses: &[
        instance::SUCCESS,
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
        Response {
            status: 409,
            body: Body::Json {
                description: "The node does not run macOS (`node.unsupported_platform`), has Remote Control off or lacks a WireGuard address (`remote_control.unavailable`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[UNSUPPORTED_PLATFORM, UNAVAILABLE],
            headers: &[],
        },
    ],
};

/// Reads the token or a documented node refusal.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, wire::data_of)
}
