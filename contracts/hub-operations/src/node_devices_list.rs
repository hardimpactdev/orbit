//! The Macs whose devices an Instance's agents may use, for the host services door only.
use orbit_hub_shared_operations::{
    Access, Auth, Body, DecodeError, Method, Operation, PEER_IDENTITY_UNKNOWN,
    PEER_ORIGIN_FORBIDDEN, Reply, Response, Schema, wire,
};

use crate::{
    AgentDeviceNodes,
    node_devices_token::{AGENT_REFUSED, INSTANCE_REFUSED},
};

/// The agent device discovery operation.
pub const OPERATION: Operation = Operation {
    name: "devices:node-list",
    operation_id: "devices-node-list",
    method: Method::Get,
    path: "/api/v1/devices/nodes",
    summary: "List the Macs whose devices an Instance's agents may use",
    description: "Only for a Linux development Instance its host vouches for (`X-Orbit-Instance` with the host's node proof). Lists the Macs the host node holds a direct grant to that have a WireGuard address, `devices` and `devices_allow_agents` on, by name. Hub authority on the host adds none. An answer never names another node, an address or a token. `platforms` is the Mac's last report, or `offline` for each platform while the Mac is not online. No Operation or node contact.",
    tags: &["Nodes"],
    auth: Auth {
        access: Access::WireGuardPeer,
        http_only: true,
    },
    parameters: &[],
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The Macs, by name. Empty when the Instance's agents may use none.",
                schema: Schema::Data("AgentDeviceNodes"),
                examples: &[],
            },
            codes: &[],
            headers: &[],
        },
        Response {
            status: 403,
            body: Body::Json {
                description: "The caller is not a registered WireGuard peer (`peer.identity_unknown`), the request comes from a browser origin (`peer.origin_forbidden`), names no Instance (`devices.agent_refused`), or names one its node cannot vouch for (`instance_caller.refused`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[
                PEER_IDENTITY_UNKNOWN,
                PEER_ORIGIN_FORBIDDEN,
                AGENT_REFUSED,
                INSTANCE_REFUSED,
            ],
            headers: &[],
        },
    ],
};

/// The `200` answer.
pub type Answer = AgentDeviceNodes;

/// The `200` answer's body.
pub fn to_body(answer: &Answer) -> serde_json::Value {
    wire::data(answer)
}

/// Reads the Macs or a documented refusal.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, wire::data_of)
}
