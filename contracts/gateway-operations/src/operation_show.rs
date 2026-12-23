//! `GET /api/v1/operations/{id}` (`operation:show`).
//!
//! One Operation by UUID with its compact, redacted public `input`, `progress` phases and
//! `poll_after_seconds`. The consumer that started a `conn.session_hold` reads it while it has
//! access to the serving node.

use crate::{
    Access, Auth, Body, DecodeError, Example, FORBIDDEN, Method, NOT_FOUND_RESPONSE, Operation,
    OperationRecord, Parameter, Reply, Response, Scalar, Schema,
};

/// The fixture the documented examples come from.
const FIXTURE: &str = "conn-session.json";

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "operation:show",
    operation_id: "operation-show",
    method: Method::Get,
    path: "/api/v1/operations/{id}",
    summary: "Show an Operation",
    description: "Returns one Operation by UUID with its redacted compact public `input`, status, `progress` phases, result, error, and `poll_after_seconds` backoff. Resumed Operations keep the same UUID and stay `running` until done; interrupted Operations end `failed` with `error` starting with `interrupted:`. The consumer that started a Conn session hold can read that Operation while it has access to the serving node.",
    tags: &["Operations"],
    auth: Auth {
        access: Access::WireGuardPeer,
        http_only: false,
    },
    parameters: &[Parameter::Path {
        name: "id",
        description: "Operation UUID.",
        schema: Scalar {
            ty: "string",
            format: Some("uuid"),
        },
        example: "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81",
    }],
    request_schema: None,
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The Operation record.",
                schema: Schema::Component("OperationEnvelope"),
                examples: &[
                    Example {
                        name: "conn_session_hold_succeeded",
                        summary: "A finished conn.session_hold",
                        file: FIXTURE,
                        key: "succeeded",
                    },
                    Example {
                        name: "conn_session_hold_failed",
                        summary: "A failed conn.session_hold with its error_code",
                        file: FIXTURE,
                        key: "failed",
                    },
                ],
            },
            codes: &[],
            headers: &[],
        },
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
    ],
};

/// The `200` answer: the Operation with its compact input and `progress`.
pub type Answer = OperationRecord;

/// Reads the Operation or a documented refusal from a status and body.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    crate::wire::decode(&OPERATION, status, body, |status, body| match status {
        200 => crate::wire::data_of(status, body),
        _ => Err(DecodeError::UndocumentedStatus(status)),
    })
}
