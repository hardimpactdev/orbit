//! `GET /api/v1/instances/resolve?domain=HOST` (`instance:resolve`).
//!
//! The numeric ID of the one active Instance whose published, active Route binds the exact host
//! name, for a caller who may read that Instance now. No match, an unsafe match and no access all
//! answer the same `404 not_found`, so the reply never shows another tenant's Instance. The read
//! has no side effects: a sleeping Instance stays asleep. `GET /api/v1/instances/{instance}` keeps
//! numeric IDs for `instance:show`.

use orbit_gateway_operations::{
    Access, Auth, Body, DecodeError, FORBIDDEN, Method, NOT_FOUND_RESPONSE, Operation, Parameter,
    Reply, Response, Scalar, Schema, VALIDATION_FAILED_RESPONSE, wire,
};

use crate::InstanceResolution;

/// The query parameter that carries the host name.
pub const DOMAIN: &str = "domain";

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "instance:resolve",
    operation_id: "instance-resolve",
    method: Method::Get,
    path: "/api/v1/instances/resolve",
    summary: "Resolve a host name to its Instance",
    description: "Returns only the numeric ID of the active Instance whose active, published Route binds this exact host name, when the caller may read that Instance now (grants to its node and to its worker node when it has one, or Gateway authority). The domain is trimmed and lowercased and matched exactly: no suffix, wildcard, parent-domain or Instance-name guess, and the Instance's own `domain` field never matches without its Route. A sleeping Instance answers with its ID and stays asleep. No node contact, Operation or cache. No match, an unsafe match and no access all answer the same `404`. Activity never keeps `domain`.",
    tags: &["Instances"],
    auth: Auth {
        access: Access::AnyNodeGrant,
        http_only: false,
    },
    parameters: &[Parameter::Query {
        name: DOMAIN,
        description: "The exact host name a browser shows: at least two labels of letters, digits and `-`, at most 253 characters, with no scheme, port, path or wildcard. Sent once.",
        schema: Scalar {
            ty: "string",
            format: None,
        },
        example: "ludix.test",
    }],
    request_schema: None,
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The ID of the Instance that serves the host name.",
                schema: Schema::Data("InstanceResolution"),
                examples: &[],
            },
            codes: &[],
            headers: &[],
        },
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
        VALIDATION_FAILED_RESPONSE,
    ],
};

/// The `200` answer.
pub type Answer = InstanceResolution;

/// The `200` answer's body, `{"data": {"instance_id": ...}}`.
pub fn to_body(answer: &Answer) -> serde_json::Value {
    wire::data(answer)
}

/// Reads the Instance ID or a documented refusal from a status and body.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, |status, body| match status {
        200 => wire::data_of(status, body),
        _ => Err(DecodeError::UndocumentedStatus(status)),
    })
}
