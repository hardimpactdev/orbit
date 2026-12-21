//! Hub annotation writes a client makes itself: `annotation:reassign`
//! (`POST /api/v1/annotations/{annotation}/reassign`), the Mac's Move to… of a pin.
//!
//! Station keeps an Orbit-managed project's annotations in the Hub (8D-1a). A pin moves from one
//! thread to another authorized thread of the same Orbit Project, on the same environment or on
//! another one that serves the Project. The Gateway authenticates the call by the caller's
//! WireGuard address, and refuses it unless the caller reaches both environments.
//!
//! Hub's route (`crates/gateway/src/api/annotations.rs`, `REASSIGN_FIELDS`) takes exactly
//! `environment_id`, `thread_id`, `expected_revision`, `to: { environment_id, thread_id }` and
//! optionally `task_id` and `attempt_id`. Every environment id is the one that environment's own
//! Conn Server reports (`ServerConfig.environment.environmentId`), never an Orbit target id.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use super::gateway::{GatewayError, GatewayRequest, GatewayTransport, OrbitGateway, is_orbit_id};
use super::tasks::decode_error_envelope;

/// The Gateway error code of a reassign that named a stale `expected_revision`.
pub const ANNOTATION_REVISION_CONFLICT: &str = "annotation.revision_conflict";
/// The Gateway error code of a write on an annotation whose task was archived.
pub const ANNOTATIONS_TASK_ARCHIVED: &str = "annotations.task_archived";
/// The Gateway error code of a caller without access to an environment or Project.
pub const NODE_ACCESS_REQUIRED: &str = "node_access.required";

/// Hub's limit on an environment or thread id, in characters.
const OWNER_ID_MAX: usize = 256;

/// A thread on an environment, as Hub names an annotation's owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnnotationOwner {
    /// The id the environment's own Conn Server reports for itself.
    pub environment_id: String,
    pub thread_id: String,
}

impl AnnotationOwner {
    #[must_use]
    pub fn new(environment_id: impl Into<String>, thread_id: impl Into<String>) -> Self {
        Self {
            environment_id: environment_id.into(),
            thread_id: thread_id.into(),
        }
    }
}

/// One `annotation:reassign` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationReassign {
    /// The Hub annotation id, a plain positive decimal number.
    pub annotation_id: String,
    /// The thread that owns the annotation now.
    pub from: AnnotationOwner,
    /// The revision last read; Hub refuses the move when the annotation changed since.
    pub expected_revision: i64,
    /// The thread that takes it over.
    pub to: AnnotationOwner,
    /// The task the annotation is bound to, when the caller names one.
    pub task_id: Option<i64>,
    /// The task attempt; sent only with `task_id`.
    pub attempt_id: Option<i64>,
}

/// The JSON body: only the members Hub allows.
#[derive(Serialize)]
struct ReassignBody<'a> {
    environment_id: &'a str,
    thread_id: &'a str,
    expected_revision: i64,
    to: &'a AnnotationOwner,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt_id: Option<i64>,
}

/// The annotation after an accepted move, as Hub answered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationReassigned {
    pub id: i64,
    pub revision: i64,
    pub owner: AnnotationOwner,
}

/// Why a pin did not move, or why Conn cannot tell whether it did.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AnnotationReassignError {
    /// Conn refused the request before sending it: a bad id, revision or owner.
    #[error("{0}")]
    Invalid(String),
    /// `422 validation.failed`: one message per refused member, joined with `"; "`.
    #[error("{message}")]
    Validation {
        fields: BTreeMap<String, String>,
        message: String,
    },
    /// `404`: no such annotation, the pin belongs to another thread, or Hub does not know an
    /// environment.
    #[error("{message}")]
    NotFound { message: String },
    /// `409 annotation.revision_conflict`: the annotation changed since `expected_revision`.
    /// Refresh and let the user retry; never resend with `current_revision` automatically.
    #[error("{message}")]
    RevisionConflict {
        current_revision: Option<i64>,
        message: String,
    },
    /// `409 annotations.task_archived`: the annotation's task was archived.
    #[error("{message}")]
    TaskArchived { message: String },
    /// `403 node_access.required`: this device does not reach one of the environments or the
    /// annotation's Project.
    #[error("{message}")]
    NodeAccessRequired { message: String },
    /// Any other refusal, with the Gateway's status and code.
    #[error("{message}")]
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// No answer: the move may or may not have happened.
    #[error("{message}")]
    Unreachable { message: String },
    /// A `2xx` whose body is not an annotation.
    #[error("The Orbit Gateway sent an unexpected annotation reassign response.")]
    InvalidResponse,
}

/// Hub annotation writes over the Orbit Gateway.
#[derive(Clone)]
pub struct OrbitAnnotationsClient {
    transport: Arc<dyn GatewayTransport>,
}

impl std::fmt::Debug for OrbitAnnotationsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitAnnotationsClient")
            .finish_non_exhaustive()
    }
}

impl OrbitAnnotationsClient {
    /// A client backed by the live [`OrbitGateway`].
    ///
    /// # Errors
    /// Returns [`GatewayError`] if the HTTP client cannot be built.
    pub fn live() -> Result<Self, GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// A client backed by any [`GatewayTransport`] (live or mock).
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// Moves annotation `request.annotation_id` from `request.from` to `request.to` with
    /// `annotation:reassign`, fenced on `expected_revision`.
    ///
    /// # Errors
    /// [`AnnotationReassignError::Invalid`] before any request; otherwise the Hub's refusal
    /// mapped as the variants describe, or [`AnnotationReassignError::Unreachable`].
    pub async fn reassign_annotation(
        &self,
        request: &AnnotationReassign,
    ) -> Result<AnnotationReassigned, AnnotationReassignError> {
        let gateway_request = reassign_request(request)?;
        let response = self
            .transport
            .send(gateway_request)
            .await
            .map_err(|error| AnnotationReassignError::Unreachable {
                message: format!("The Orbit Gateway did not answer: {error}"),
            })?;
        let parsed: Option<Value> = serde_json::from_str(&response.body).ok();
        if !(200..300).contains(&response.status) {
            return Err(refusal(response.status, parsed.as_ref()));
        }
        parsed
            .as_ref()
            .and_then(|json| json.get("data"))
            .and_then(decode_reassigned)
            .ok_or(AnnotationReassignError::InvalidResponse)
    }
}

/// The `POST` for `request`, or why it cannot be sent.
fn reassign_request(
    request: &AnnotationReassign,
) -> Result<GatewayRequest, AnnotationReassignError> {
    let invalid = |message: &str| Err(AnnotationReassignError::Invalid(message.to_owned()));
    if !is_orbit_id(&request.annotation_id) {
        return invalid("Only an Orbit-managed annotation can move to another thread.");
    }
    if request.expected_revision <= 0 {
        return invalid("The annotation's revision is not known yet. Refresh it and try again.");
    }
    for owner in [&request.from, &request.to] {
        if !valid_owner_id(&owner.environment_id) || !valid_owner_id(&owner.thread_id) {
            return invalid("That thread cannot be named to the Orbit Hub.");
        }
    }
    if request.from == request.to {
        return invalid("The annotation already belongs to that thread.");
    }
    let positive = |id: Option<i64>| id.filter(|id| *id > 0);
    let task_id = positive(request.task_id);
    let attempt_id = task_id.and(positive(request.attempt_id));
    let body = ReassignBody {
        environment_id: &request.from.environment_id,
        thread_id: &request.from.thread_id,
        expected_revision: request.expected_revision,
        to: &request.to,
        task_id,
        attempt_id,
    };
    let body = serde_json::to_string(&body)
        .map_err(|error| AnnotationReassignError::Invalid(error.to_string()))?;
    Ok(
        GatewayRequest::post(format!("/annotations/{}/reassign", request.annotation_id))
            .at_root()
            .with_body(body),
    )
}

/// Hub's owner id rule: 1 to 256 characters without control characters.
fn valid_owner_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= OWNER_ID_MAX
        && !value.chars().any(char::is_control)
}

/// A non-`2xx` answer as the error a caller shows.
fn refusal(status: u16, parsed: Option<&Value>) -> AnnotationReassignError {
    let (code, message) = parsed
        .and_then(decode_error_envelope)
        .map_or((None, None), |(code, message)| (Some(code), Some(message)));
    let message = message.unwrap_or_else(|| format!("The Orbit Gateway answered {status}."));
    match (status, code.as_deref()) {
        (422, _) => {
            let fields = parsed
                .and_then(|json| json.pointer("/error/details"))
                .map(validation_fields)
                .unwrap_or_default();
            let message = if fields.is_empty() {
                message
            } else {
                fields
                    .iter()
                    .map(|(field, text)| format!("{field}: {text}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            AnnotationReassignError::Validation { fields, message }
        }
        (404, _) => AnnotationReassignError::NotFound { message },
        (409, Some(ANNOTATION_REVISION_CONFLICT)) => AnnotationReassignError::RevisionConflict {
            current_revision: parsed
                .and_then(|json| json.pointer("/error/details/current_revision"))
                .and_then(Value::as_i64)
                .filter(|revision| *revision > 0),
            message,
        },
        (409, Some(ANNOTATIONS_TASK_ARCHIVED)) => AnnotationReassignError::TaskArchived { message },
        (_, Some(NODE_ACCESS_REQUIRED)) => AnnotationReassignError::NodeAccessRequired { message },
        _ => AnnotationReassignError::Rejected {
            status,
            code,
            message,
        },
    }
}

/// `validation.failed` details: each member's messages, joined with `"; "`.
fn validation_fields(details: &Value) -> BTreeMap<String, String> {
    details
        .as_object()
        .map(|members| {
            members
                .iter()
                .filter_map(|(field, messages)| {
                    let text = match messages {
                        Value::String(text) => text.clone(),
                        Value::Array(list) => list
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; "),
                        _ => return None,
                    };
                    (!text.is_empty()).then(|| (field.clone(), text))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn decode_reassigned(data: &Value) -> Option<AnnotationReassigned> {
    let owner = data.get("owner")?;
    Some(AnnotationReassigned {
        id: data.get("id")?.as_i64().filter(|id| *id > 0)?,
        revision: data.get("revision")?.as_i64().filter(|r| *r > 0)?,
        owner: AnnotationOwner::new(
            owner.get("environment_id")?.as_str()?,
            owner.get("thread_id")?.as_str()?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::gateway::{BoxFuture, GatewayMethod, GatewayResponse, checked_url};

    type Handler = Box<dyn FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send>;

    struct MockGateway {
        handler: Mutex<Handler>,
        sent: Mutex<Vec<GatewayRequest>>,
    }

    impl MockGateway {
        fn new(
            f: impl FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Mutex::new(Box::new(f)),
                sent: Mutex::new(Vec::new()),
            })
        }

        fn answering(status: u16, body: Value) -> Arc<Self> {
            let body = body.to_string();
            Self::new(move |_| {
                Ok(GatewayResponse {
                    status,
                    body: body.clone(),
                })
            })
        }

        fn sent(&self) -> Vec<GatewayRequest> {
            self.sent.lock().expect("sent lock").clone()
        }
    }

    impl GatewayTransport for MockGateway {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            self.sent.lock().expect("sent lock").push(request.clone());
            let result = (self.handler.lock().expect("handler lock"))(request);
            Box::pin(async move { result })
        }
    }

    fn request() -> AnnotationReassign {
        AnnotationReassign {
            annotation_id: "42".to_owned(),
            from: AnnotationOwner::new("env-a", "thread-1"),
            expected_revision: 3,
            to: AnnotationOwner::new("env-b", "thread-2"),
            task_id: None,
            attempt_id: None,
        }
    }

    fn moved() -> Value {
        json!({ "data": {
            "id": 42, "project_id": 7, "number": 5, "revision": 4, "status": "open",
            "comment": "Fix", "owner": { "environment_id": "env-b", "thread_id": "thread-2" }
        }})
    }

    fn error(status: u16, code: &str, details: Option<Value>) -> Arc<MockGateway> {
        let mut error = json!({ "code": code, "message": format!("Hub said {code}") });
        if let Some(details) = details {
            error["details"] = details;
        }
        MockGateway::answering(status, json!({ "error": error }))
    }

    async fn reassign(
        gateway: &Arc<MockGateway>,
        request: &AnnotationReassign,
    ) -> Result<AnnotationReassigned, AnnotationReassignError> {
        OrbitAnnotationsClient::new(gateway.clone())
            .reassign_annotation(request)
            .await
    }

    #[tokio::test]
    async fn sends_only_the_allowlisted_fields_and_decodes_the_moved_annotation() {
        let gateway = MockGateway::answering(200, moved());
        let reassigned = reassign(&gateway, &request()).await.expect("moved");
        assert_eq!(
            reassigned,
            AnnotationReassigned {
                id: 42,
                revision: 4,
                owner: AnnotationOwner::new("env-b", "thread-2"),
            }
        );
        let sent = gateway.sent();
        assert_eq!(sent.len(), 1);
        let call = &sent[0];
        assert_eq!(call.method, GatewayMethod::Post);
        assert!(call.root);
        assert_eq!(call.path, "/annotations/42/reassign");
        assert!(call.query.is_empty());
        assert_eq!(
            checked_url(call).expect("allowed").as_str(),
            "https://gateway.orbit/api/v1/annotations/42/reassign"
        );
        let body: Value = serde_json::from_str(call.body.as_deref().expect("body")).expect("json");
        assert_eq!(
            body,
            json!({
                "environment_id": "env-a",
                "thread_id": "thread-1",
                "expected_revision": 3,
                "to": { "environment_id": "env-b", "thread_id": "thread-2" }
            })
        );
    }

    #[tokio::test]
    async fn sends_the_task_binding_only_when_named() {
        let gateway = MockGateway::answering(200, moved());
        let bound = AnnotationReassign {
            task_id: Some(9),
            attempt_id: Some(11),
            ..request()
        };
        reassign(&gateway, &bound).await.expect("moved");
        let orphan_attempt = AnnotationReassign {
            attempt_id: Some(11),
            ..request()
        };
        reassign(&gateway, &orphan_attempt).await.expect("moved");
        let bodies: Vec<Value> = gateway
            .sent()
            .iter()
            .map(|call| serde_json::from_str(call.body.as_deref().expect("body")).expect("json"))
            .collect();
        assert_eq!(bodies[0]["task_id"], 9);
        assert_eq!(bodies[0]["attempt_id"], 11);
        let mut keys: Vec<&String> = bodies[1].as_object().expect("object").keys().collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["environment_id", "expected_revision", "thread_id", "to"]
        );
    }

    #[tokio::test]
    async fn refuses_a_bad_request_before_sending_it() {
        let gateway = MockGateway::answering(200, moved());
        for bad in [
            AnnotationReassign {
                annotation_id: "browser-ann-1".to_owned(),
                ..request()
            },
            AnnotationReassign {
                annotation_id: "0".to_owned(),
                ..request()
            },
            AnnotationReassign {
                annotation_id: "42/../1".to_owned(),
                ..request()
            },
            AnnotationReassign {
                expected_revision: 0,
                ..request()
            },
            AnnotationReassign {
                expected_revision: -2,
                ..request()
            },
            AnnotationReassign {
                to: AnnotationOwner::new("", "thread-2"),
                ..request()
            },
            AnnotationReassign {
                from: AnnotationOwner::new("env-a", "thread\n1"),
                ..request()
            },
            AnnotationReassign {
                to: AnnotationOwner::new("env-a", "thread-1"),
                ..request()
            },
        ] {
            assert!(
                matches!(
                    reassign(&gateway, &bad).await,
                    Err(AnnotationReassignError::Invalid(_))
                ),
                "{bad:?}"
            );
        }
        assert!(gateway.sent().is_empty());
    }

    #[tokio::test]
    async fn maps_each_hub_refusal() {
        let validation = error(
            422,
            "validation.failed",
            Some(json!({
                "expected_revision": ["expected_revision must be a positive integer"],
                "to.thread_id": ["must be 1 to 256 characters without control characters"]
            })),
        );
        match reassign(&validation, &request()).await {
            Err(AnnotationReassignError::Validation { fields, message }) => {
                assert_eq!(fields.len(), 2);
                assert_eq!(
                    fields["expected_revision"],
                    "expected_revision must be a positive integer"
                );
                assert!(message.contains("to.thread_id: must be 1 to 256"));
            }
            other => panic!("{other:?}"),
        }

        for code in ["not_found", "gateway.request_failed"] {
            assert_eq!(
                reassign(&error(404, code, None), &request()).await,
                Err(AnnotationReassignError::NotFound {
                    message: format!("Hub said {code}")
                })
            );
        }

        assert_eq!(
            reassign(
                &error(
                    409,
                    ANNOTATION_REVISION_CONFLICT,
                    Some(json!({ "current_revision": 6 }))
                ),
                &request()
            )
            .await,
            Err(AnnotationReassignError::RevisionConflict {
                current_revision: Some(6),
                message: format!("Hub said {ANNOTATION_REVISION_CONFLICT}"),
            })
        );
        assert!(matches!(
            reassign(&error(409, ANNOTATION_REVISION_CONFLICT, None), &request()).await,
            Err(AnnotationReassignError::RevisionConflict {
                current_revision: None,
                ..
            })
        ));
        assert_eq!(
            reassign(&error(409, ANNOTATIONS_TASK_ARCHIVED, None), &request()).await,
            Err(AnnotationReassignError::TaskArchived {
                message: format!("Hub said {ANNOTATIONS_TASK_ARCHIVED}")
            })
        );
        assert_eq!(
            reassign(
                &error(
                    403,
                    NODE_ACCESS_REQUIRED,
                    Some(json!({ "consumer_node": { "name": "mac" } }))
                ),
                &request()
            )
            .await,
            Err(AnnotationReassignError::NodeAccessRequired {
                message: format!("Hub said {NODE_ACCESS_REQUIRED}")
            })
        );
        assert_eq!(
            reassign(&error(409, "annotation.done", None), &request()).await,
            Err(AnnotationReassignError::Rejected {
                status: 409,
                code: Some("annotation.done".to_owned()),
                message: "Hub said annotation.done".to_owned(),
            })
        );
        assert_eq!(
            reassign(
                &MockGateway::answering(502, json!("bad gateway")),
                &request()
            )
            .await,
            Err(AnnotationReassignError::Rejected {
                status: 502,
                code: None,
                message: "The Orbit Gateway answered 502.".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn reports_no_answer_and_an_unexpected_success() {
        let offline = MockGateway::new(|_| Err(GatewayError::Timeout));
        assert!(matches!(
            reassign(&offline, &request()).await,
            Err(AnnotationReassignError::Unreachable { .. })
        ));
        let odd = MockGateway::answering(200, json!({ "data": { "id": 42 } }));
        assert_eq!(
            reassign(&odd, &request()).await,
            Err(AnnotationReassignError::InvalidResponse)
        );
    }
}
