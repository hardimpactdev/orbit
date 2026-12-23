//! `POST /api/v1/instances/{instance}/wake` (`instance:wake`).
//!
//! An explicit wake: starts an `instance.wake` Operation and answers it (`202`). No request body;
//! an optional `Idempotency-Key` replays the first answer. A visit to a sleeping Instance never
//! comes here: the node's agent wakes it on its own. Four refusals share `409`: branch on the code.

use crate::{
    Access, Auth, Body, DecodeError, ErrorCode, FORBIDDEN, IDEMPOTENCY_CONFLICT, Location, Method,
    NOT_FOUND_RESPONSE, Operation, OperationRecord, Parameter, Reply, Response, Schema,
    VALIDATION_FAILED_RESPONSE,
};

/// `409 instance.lifecycle_busy`: another lifecycle Operation holds the Instance.
pub const LIFECYCLE_BUSY: ErrorCode = ErrorCode {
    status: 409,
    code: "instance.lifecycle_busy",
};
/// `409 instance.lifecycle_conflict`: the Instance is not active.
pub const LIFECYCLE_CONFLICT: ErrorCode = ErrorCode {
    status: 409,
    code: "instance.lifecycle_conflict",
};
/// `409 instance.release_unavailable`: a production Instance has no live release.
pub const RELEASE_UNAVAILABLE: ErrorCode = ErrorCode {
    status: 409,
    code: "instance.release_unavailable",
};

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "instance:wake",
    operation_id: "instance-wake",
    method: Method::Post,
    path: "/api/v1/instances/{instance}/wake",
    summary: "Wake a sleeping Instance",
    description: "Starts an `instance.wake` Operation. The node resumes the live release of a production Instance or resumes or boots a development container. It waits up to 30 seconds for the web port when the Instance serves web traffic.",
    tags: &["Instances"],
    auth: Auth {
        access: Access::ServingNodeGrant,
        http_only: false,
    },
    parameters: &[
        Parameter::Component {
            name: "instance",
            location: Location::Path,
            component: "InstanceId",
        },
        Parameter::Component {
            name: "Idempotency-Key",
            location: Location::Header,
            component: "IdempotencyKey",
        },
    ],
    request_schema: None,
    responses: &[
        Response {
            status: 202,
            body: Body::Json {
                description: "Accepted. Returns the running `instance.wake` Operation.",
                schema: Schema::Component("OperationEnvelope"),
                examples: &[],
            },
            codes: &[],
            headers: &[],
        },
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
        Response {
            status: 409,
            body: Body::Json {
                description: "The Instance is busy with another lifecycle Operation (`instance.lifecycle_busy`), is not active (`instance.lifecycle_conflict`), has no live release (`instance.release_unavailable`), or the `Idempotency-Key` belongs to another request (`operation.idempotency_conflict`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[
                LIFECYCLE_BUSY,
                LIFECYCLE_CONFLICT,
                RELEASE_UNAVAILABLE,
                IDEMPOTENCY_CONFLICT,
            ],
            headers: &[],
        },
        VALIDATION_FAILED_RESPONSE,
    ],
};

/// The `202` answer: the running `instance.wake` Operation, with its full public input.
pub type Answer = OperationRecord;

/// The `202` answer's body, `{"data": ...}`.
pub fn to_body(op: &Answer) -> serde_json::Value {
    crate::wire::data(op)
}

/// Reads the Operation or a documented refusal from a status and body.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    crate::wire::decode(&OPERATION, status, body, |status, body| match status {
        202 => crate::wire::data_of(status, body),
        _ => Err(DecodeError::UndocumentedStatus(status)),
    })
}
