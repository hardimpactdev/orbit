//! `GET /api/v1/conn/me` (`conn:me`), a route of the `conn` extension.
//!
//! The calling node and the Conn profile it is bound to, or `null` before it binds. While the
//! extension is off the Gateway refuses it with `409 extension.disabled`.

use crate::{
    Access, Auth, Body, ConnMe, DecodeError, EXTENSION_DISABLED, FORBIDDEN, Method, Operation,
    Reply, Response, Schema,
};

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "conn:me",
    operation_id: "conn-me",
    method: Method::Get,
    path: "/api/v1/conn/me",
    summary: "Show the calling node and its Conn profile",
    description: "Returns the calling node and the Conn profile it is bound to, or null before it binds.",
    tags: &["Conn"],
    auth: Auth {
        access: Access::AnyNodeGrant,
        http_only: false,
    },
    parameters: &[],
    request_schema: None,
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The calling node.",
                schema: Schema::Data("ConnMe"),
                examples: &[],
            },
            codes: &[],
            headers: &[],
        },
        FORBIDDEN,
        Response {
            status: 409,
            body: Body::Json {
                description: "The conn extension is off (`extension.disabled`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[EXTENSION_DISABLED],
            headers: &[],
        },
    ],
};

/// The `200` answer.
pub type Answer = ConnMe;

/// The `200` answer's body, `{"data": ...}`.
pub fn to_body(me: &Answer) -> serde_json::Value {
    crate::wire::data(me)
}

/// Reads the calling node or a documented refusal from a status and body.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    crate::wire::decode(&OPERATION, status, body, |status, body| match status {
        200 => crate::wire::data_of(status, body),
        _ => Err(DecodeError::UndocumentedStatus(status)),
    })
}
