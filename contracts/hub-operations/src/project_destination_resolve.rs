//! `GET /api/v1/project-destinations/resolve?environment_id=ENV&path=PATH` (`project:destination:resolve`).
//!
//! The Project and Instance that own a path in an Orbit Instance's Conn environment, for a caller who may read that
//! Instance now. The environment names the one Instance that holds it, and every Instance keeps its checkout at
//! `/srv/workspace`. No match, an unsafe path, an unknown environment and no access all answer the same
//! `404 not_found`, so the reply never shows another tenant's environment or Project. The read has no side effects: it
//! creates no Project, and a sleeping Instance stays asleep. The route sits outside `/api/v1/projects/{project}`, so no
//! Project slug collides with it.

use orbit_gateway_operations::{
    Access, Auth, Body, DecodeError, FORBIDDEN, Method, NOT_FOUND_RESPONSE, Operation, Parameter,
    Reply, Response, Scalar, Schema, VALIDATION_FAILED_RESPONSE, wire,
};

use crate::ProjectDestination;

/// The query parameter that carries the Conn environment ID.
pub const ENVIRONMENT_ID: &str = "environment_id";

/// The query parameter that carries the absolute path in that environment.
pub const PATH: &str = "path";

/// The longest `environment_id` the Gateway reads.
pub const MAX_ENVIRONMENT_ID: usize = 255;

/// The longest `path` the Gateway reads.
pub const MAX_PATH: usize = 4096;

/// The operation.
pub const OPERATION: Operation = Operation {
    name: "project:destination:resolve",
    operation_id: "project-destination-resolve",
    method: Method::Get,
    path: "/api/v1/project-destinations/resolve",
    summary: "Resolve an environment path to its Project",
    description: "Returns the Project and Instance that own a path in an Orbit Instance's Conn environment, when the caller may read that Instance now (grants to its node and to its worker node when it has one, or Gateway authority). The Gateway reads the one Instance whose Conn environment has exactly this `environment_id`, checks access before it looks at `path`, and requires the Instance to be `active`. Repeated `/` collapse and a trailing `/` drops; `.`, `..` and symbolic links are never resolved. The path matches when it is `/srv/workspace` or lies under `/srv/workspace/`. A Conn environment on a linked Node or host checkout never matches. A sleeping Instance answers and stays asleep. No Project or record is created, and there is no node contact, Operation or cache. No match, an unsafe path, an unknown environment and no access all answer the same `404`. Activity never keeps `environment_id` or `path`.",
    tags: &["Projects"],
    auth: Auth {
        access: Access::AnyNodeGrant,
        http_only: false,
    },
    parameters: &[
        Parameter::Query {
            name: ENVIRONMENT_ID,
            description: "The Conn environment ID of an Orbit Instance, as `conn.environment_id` on `instance:show` reports it. Not empty, at most 255 characters. Sent once.",
            schema: Scalar {
                ty: "string",
                format: None,
            },
            example: "env-01HZX3",
        },
        Parameter::Query {
            name: PATH,
            description: "An absolute path in that environment, such as `/srv/workspace/app/Models`. Not empty, at most 4096 characters. Sent once. A relative path, a `.` or `..` segment, a NUL byte or a path outside `/srv/workspace` answers `404`, not `422`.",
            schema: Scalar {
                ty: "string",
                format: None,
            },
            example: "/srv/workspace/app/Models",
        },
    ],
    request_schema: None,
    responses: &[
        Response {
            status: 200,
            body: Body::Json {
                description: "The Project and Instance that own the path.",
                schema: Schema::Data("ProjectDestination"),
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
pub type Answer = ProjectDestination;

/// The `200` answer's body, `{"data": {"project_id": ..., "project_slug": ..., "instance_id": ..., "effective_root": ...}}`.
pub fn to_body(answer: &Answer) -> serde_json::Value {
    wire::data(answer)
}

/// Reads the destination or a documented refusal from a status and body.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, |status, body| match status {
        200 => wire::data_of(status, body),
        _ => Err(DecodeError::UndocumentedStatus(status)),
    })
}
