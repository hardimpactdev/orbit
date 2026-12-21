//! Hub annotation writes a Conn client makes itself: `annotation:reassign`
//! (`POST /api/v1/annotations/{id}/reassign`), the Mac popover's **Move to…** on an
//! Orbit-managed pin.
//!
//! Hub's `reassign` (`crates/gateway/src/api/annotations.rs`, `REASSIGN_FIELDS`) takes exactly
//! `environment_id`, `thread_id`, `expected_revision`, `to: { environment_id, thread_id }` and
//! optionally `task_id` and `attempt_id`. Any other member is a `422`, so [`reassign_body`]
//! sends only those. Both environment ids are the ids the Conn Servers report for themselves,
//! never an Orbit target id.
//!
//! The caller needs node access to both environments: a missing one is
//! [`AnnotationReassignError::NodeAccessRequired`]. A pin owned by another thread, an unknown
//! annotation and an unknown environment are all [`AnnotationReassignError::NotFound`].

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use super::gateway::{GatewayError, GatewayRequest, GatewayTransport, OrbitGateway, is_orbit_id};
use super::tasks::decode_error_envelope;

/// The thread an annotation belongs to: a Conn environment, by the id its server reports, and
/// one of its threads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnnotationOwner {
    pub environment_id: String,
    pub thread_id: String,
}

/// One `annotation:reassign`: the annotation's current owner, the revision the move is fenced
/// on, and the thread it moves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationReassign {
    /// The owner now. Hub answers `404` when another thread owns the annotation.
    pub from: AnnotationOwner,
    /// The revision the caller last saw, from 1. A newer one is a `409`.
    pub expected_revision: i64,
    /// The owner after the move.
    pub to: AnnotationOwner,
    /// Binds the annotation to an Orbit task, from 1.
    pub task_id: Option<i64>,
    /// Binds it to one attempt of `task_id`, from 1.
    pub attempt_id: Option<i64>,
}

/// The JSON body Hub reads: only its allowlisted members.
#[derive(Debug, Serialize)]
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

/// The annotation as Hub answered the move.
#[derive(Debug, Clone, PartialEq)]
pub struct ReassignedAnnotation {
    pub id: i64,
    /// The revision after the move.
    pub revision: i64,
    /// Hub's whole `data` object.
    pub data: Value,
}

/// Why an annotation did not move, or why Conn cannot tell whether it did.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AnnotationReassignError {
    /// `422`: one message per refused member, as Hub's `details` lists them. Conn also returns
    /// this before sending a request Hub would refuse.
    #[error("{message}")]
    Validation {
        fields: BTreeMap<String, String>,
        message: String,
    },
    /// `404`: no such annotation, one another thread owns, or an unknown environment.
    #[error("{message}")]
    NotFound { message: String },
    /// `409 annotation.revision_conflict`: the annotation changed since `expected_revision`.
    #[error("{message}")]
    RevisionConflict {
        current_revision: Option<i64>,
        message: String,
    },
    /// `409 annotations.task_archived`: its task was archived; it takes no further changes.
    #[error("{message}")]
    TaskArchived { message: String },
    /// `403 node_access.required`: this device reaches one of the two environments, or the
    /// annotation's Project, without node access.
    #[error("{message}")]
    NodeAccessRequired { message: String },
    /// Any other refusal. `status` is `0` when Conn refused the request before sending it.
    #[error("{message}")]
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// No answer: a network failure, a timeout, or a proxy's `502`/`503`/`504` without the
    /// Gateway's error body. The move may or may not have happened.
    #[error("{message}")]
    Unreachable { message: String },
}

/// Hub's rule for an owner id: 1 to 128 visible characters.
fn is_owner_id(value: &str) -> bool {
    (1..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

/// Checks what Conn can check without the Hub, with the Hub's field names.
fn validate(
    annotation_id: i64,
    request: &AnnotationReassign,
) -> Result<(), AnnotationReassignError> {
    let mut fields = BTreeMap::new();
    let mut check = |field: &str, ok: bool, message: &str| {
        if !ok {
            fields.insert(field.to_owned(), message.to_owned());
        }
    };
    check("id", annotation_id > 0, "must be an annotation id, from 1");
    check(
        "environment_id",
        is_owner_id(&request.from.environment_id),
        "must be 1 to 128 visible characters",
    );
    check(
        "thread_id",
        is_owner_id(&request.from.thread_id),
        "must be 1 to 128 visible characters",
    );
    check(
        "expected_revision",
        request.expected_revision > 0,
        "expected_revision must be a positive integer",
    );
    check(
        "to.environment_id",
        is_owner_id(&request.to.environment_id),
        "must be 1 to 128 visible characters",
    );
    check(
        "to.thread_id",
        is_owner_id(&request.to.thread_id),
        "must be 1 to 128 visible characters",
    );
    check(
        "to",
        request.to != request.from,
        "must name another thread than the annotation's owner",
    );
    check(
        "task_id",
        request.task_id.is_none_or(|id| id > 0),
        "must be a positive integer",
    );
    check(
        "attempt_id",
        request.attempt_id.is_none_or(|id| id > 0),
        "must be a positive integer",
    );
    check(
        "attempt_id",
        request.attempt_id.is_none() || request.task_id.is_some(),
        "needs task_id",
    );
    if fields.is_empty() {
        return Ok(());
    }
    let message = fields
        .iter()
        .map(|(field, message)| format!("{field}: {message}"))
        .collect::<Vec<_>>()
        .join("; ");
    Err(AnnotationReassignError::Validation { fields, message })
}

/// The request for one `annotation:reassign`, after the local checks.
pub(crate) fn reassign_request(
    annotation_id: i64,
    request: &AnnotationReassign,
) -> Result<GatewayRequest, AnnotationReassignError> {
    validate(annotation_id, request)?;
    let id = annotation_id.to_string();
    debug_assert!(is_orbit_id(&id), "a positive id is an Orbit id");
    let body = ReassignBody {
        environment_id: &request.from.environment_id,
        thread_id: &request.from.thread_id,
        expected_revision: request.expected_revision,
        to: &request.to,
        task_id: request.task_id,
        attempt_id: request.attempt_id,
    };
    let body = serde_json::to_string(&body).map_err(|error| AnnotationReassignError::Rejected {
        status: 0,
        code: None,
        message: format!("The move could not be encoded: {error}"),
    })?;
    Ok(GatewayRequest::post(format!("/annotations/{id}/reassign"))
        .at_root()
        .with_body(body))
}

/// A transport failure: no answer is [`AnnotationReassignError::Unreachable`]; a request the
/// client refused to send never left, so it is a local [`AnnotationReassignError::Rejected`].
fn transport_error(error: GatewayError) -> AnnotationReassignError {
    match error {
        GatewayError::Timeout | GatewayError::Network(_) => AnnotationReassignError::Unreachable {
            message: format!("The Orbit Gateway did not answer: {error}"),
        },
        GatewayError::PathNotAllowed
        | GatewayError::QueryNotAllowed
        | GatewayError::InvalidRequest(_) => AnnotationReassignError::Rejected {
            status: 0,
            code: None,
            message: error.to_string(),
        },
    }
}

/// Hub's validation `details`: each member's message, or its list joined. Hub keys them in
/// `details` itself; `details.fields` is read too.
fn field_messages(details: Option<&Value>) -> BTreeMap<String, String> {
    let Some(details) = details.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let fields = details
        .get("fields")
        .and_then(Value::as_object)
        .unwrap_or(details);
    fields
        .iter()
        .filter_map(|(field, value)| {
            let message = match value {
                Value::String(text) => text.clone(),
                Value::Array(list) => list
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; "),
                _ => return None,
            };
            (!message.is_empty()).then(|| (field.clone(), message))
        })
        .collect()
}

/// The Gateway's answer to one `annotation:reassign`.
pub(crate) fn decode_reassign_answer(
    status: u16,
    body: &str,
) -> Result<ReassignedAnnotation, AnnotationReassignError> {
    let json = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    if status == 200 {
        let data = json.get("data").cloned().unwrap_or(Value::Null);
        let id = data.get("id").and_then(Value::as_i64).filter(|id| *id > 0);
        let revision = data
            .get("revision")
            .and_then(Value::as_i64)
            .filter(|r| *r > 0);
        return match (id, revision) {
            (Some(id), Some(revision)) => Ok(ReassignedAnnotation { id, revision, data }),
            _ => Err(AnnotationReassignError::Rejected {
                status,
                code: None,
                message: "The Orbit Gateway sent an unexpected annotation-reassign response."
                    .to_owned(),
            }),
        };
    }
    let Some((code, message)) = decode_error_envelope(&json) else {
        let message = format!("The Orbit Gateway answered {status}.");
        return Err(if matches!(status, 502..=504) {
            AnnotationReassignError::Unreachable { message }
        } else {
            AnnotationReassignError::Rejected {
                status,
                code: None,
                message,
            }
        });
    };
    let details = json.get("error").and_then(|e| e.get("details"));
    Err(match (status, code.as_str()) {
        (409, "annotation.revision_conflict") => AnnotationReassignError::RevisionConflict {
            current_revision: details
                .and_then(|d| d.get("current_revision"))
                .and_then(Value::as_i64),
            message,
        },
        (409, "annotations.task_archived") => AnnotationReassignError::TaskArchived { message },
        (403, "node_access.required") => AnnotationReassignError::NodeAccessRequired { message },
        (404, _) => AnnotationReassignError::NotFound { message },
        (422, _) => AnnotationReassignError::Validation {
            fields: field_messages(details),
            message,
        },
        _ => AnnotationReassignError::Rejected {
            status,
            code: Some(code),
            message,
        },
    })
}

/// Hub annotation writes over the WireGuard-authenticated Gateway.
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
    /// A client over the live [`OrbitGateway`].
    ///
    /// # Errors
    /// Returns [`GatewayError`] if the underlying HTTP client cannot be constructed.
    pub fn live() -> Result<Self, GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// A client over any [`GatewayTransport`] (live or scripted).
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// Moves annotation `annotation_id` to another thread (`annotation:reassign`). Sent once:
    /// a revision conflict is the caller's to resolve, never retried here.
    ///
    /// # Errors
    /// [`AnnotationReassignError`] for a request Conn refuses to send, Hub's refusal, or no
    /// answer.
    pub async fn reassign_annotation(
        &self,
        annotation_id: i64,
        request: &AnnotationReassign,
    ) -> Result<ReassignedAnnotation, AnnotationReassignError> {
        let request = reassign_request(annotation_id, request)?;
        let response = self
            .transport
            .send(request)
            .await
            .map_err(transport_error)?;
        decode_reassign_answer(response.status, &response.body)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::gateway::{BoxFuture, GatewayResponse, checked_url_with_base};

    struct Canned {
        status: u16,
        body: String,
        seen: Mutex<Vec<GatewayRequest>>,
    }

    impl Canned {
        fn new(status: u16, body: &Value) -> Arc<Self> {
            Arc::new(Self {
                status,
                body: body.to_string(),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    impl GatewayTransport for Canned {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            // Every request this client builds passes the allowlist the live transport applies.
            let base = url::Url::parse("https://gateway.orbit").expect("url");
            assert!(
                checked_url_with_base(&base, &request).is_ok(),
                "{request:?}"
            );
            self.seen.lock().expect("log").push(request);
            let response = GatewayResponse {
                status: self.status,
                body: self.body.clone(),
            };
            Box::pin(async move { Ok(response) })
        }
    }

    struct Down;

    impl GatewayTransport for Down {
        fn send(&self, _: GatewayRequest) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            Box::pin(async { Err(GatewayError::Network("ECONNREFUSED".to_owned())) })
        }
    }

    fn owner(environment: &str, thread: &str) -> AnnotationOwner {
        AnnotationOwner {
            environment_id: environment.to_owned(),
            thread_id: thread.to_owned(),
        }
    }

    fn move_request() -> AnnotationReassign {
        AnnotationReassign {
            from: owner("env-a", "thread-1"),
            expected_revision: 3,
            to: owner("env-b", "thread-2"),
            task_id: None,
            attempt_id: None,
        }
    }

    fn error(status: u16, code: &str, details: Value) -> Arc<Canned> {
        Canned::new(
            status,
            &json!({"error": {"code": code, "message": format!("{code} said no"), "details": details}}),
        )
    }

    async fn reassign(
        transport: Arc<Canned>,
    ) -> Result<ReassignedAnnotation, AnnotationReassignError> {
        OrbitAnnotationsClient::new(transport)
            .reassign_annotation(42, &move_request())
            .await
    }

    #[tokio::test]
    async fn sends_only_the_allowlisted_members_to_the_root_reassign_path() {
        let transport = Canned::new(
            200,
            &json!({"data": {"id": 42, "revision": 4, "status": "todo"}}),
        );
        let moved = reassign(Arc::clone(&transport)).await.expect("moved");
        assert_eq!((moved.id, moved.revision), (42, 4));
        assert_eq!(moved.data["status"], "todo");

        let seen = transport.seen.lock().expect("log");
        assert_eq!(seen.len(), 1);
        let request = &seen[0];
        assert!(request.root);
        assert_eq!(request.method, crate::gateway::GatewayMethod::Post);
        assert_eq!(request.path, "/annotations/42/reassign");
        assert!(request.query.is_empty());
        let body: Value =
            serde_json::from_str(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(
            body,
            json!({
                "environment_id": "env-a",
                "thread_id": "thread-1",
                "expected_revision": 3,
                "to": {"environment_id": "env-b", "thread_id": "thread-2"},
            })
        );
    }

    #[tokio::test]
    async fn sends_a_task_binding_only_when_given() {
        let transport = Canned::new(200, &json!({"data": {"id": 42, "revision": 4}}));
        let request = AnnotationReassign {
            task_id: Some(9),
            attempt_id: Some(11),
            ..move_request()
        };
        OrbitAnnotationsClient::new(Arc::clone(&transport) as Arc<dyn GatewayTransport>)
            .reassign_annotation(42, &request)
            .await
            .expect("moved");
        let seen = transport.seen.lock().expect("log");
        let body: Value =
            serde_json::from_str(seen[0].body.as_deref().expect("body")).expect("json");
        let keys: Vec<&str> = body
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "environment_id",
                "thread_id",
                "expected_revision",
                "to",
                "task_id",
                "attempt_id"
            ]
        );
        assert_eq!(
            (body["task_id"].clone(), body["attempt_id"].clone()),
            (json!(9), json!(11))
        );
    }

    #[tokio::test]
    async fn maps_each_hub_refusal() {
        assert!(matches!(
            reassign(error(422, "validation.failed", json!({"to.thread_id": ["is required"]}))).await,
            Err(AnnotationReassignError::Validation { ref fields, .. })
                if fields.get("to.thread_id").map(String::as_str) == Some("is required")
        ));
        assert!(matches!(
            reassign(error(404, "not_found", json!(null))).await,
            Err(AnnotationReassignError::NotFound { .. })
        ));
        assert_eq!(
            reassign(error(
                409,
                "annotation.revision_conflict",
                json!({"current_revision": 7})
            ))
            .await,
            Err(AnnotationReassignError::RevisionConflict {
                current_revision: Some(7),
                message: "annotation.revision_conflict said no".to_owned(),
            })
        );
        assert!(matches!(
            reassign(error(409, "annotations.task_archived", json!(null))).await,
            Err(AnnotationReassignError::TaskArchived { .. })
        ));
        assert!(matches!(
            reassign(error(
                403,
                "node_access.required",
                json!({"serving_node": {"name": "beast"}})
            ))
            .await,
            Err(AnnotationReassignError::NodeAccessRequired { .. })
        ));
        assert!(matches!(
            reassign(error(403, "peer.identity_unknown", json!(null))).await,
            Err(AnnotationReassignError::Rejected { status: 403, code: Some(ref c), .. })
                if c == "peer.identity_unknown"
        ));
        assert!(matches!(
            reassign(Canned::new(502, &json!("bad gateway"))).await,
            Err(AnnotationReassignError::Unreachable { .. })
        ));
        assert!(matches!(
            reassign(Canned::new(200, &json!({"data": {}}))).await,
            Err(AnnotationReassignError::Rejected { status: 200, .. })
        ));
        assert!(matches!(
            OrbitAnnotationsClient::new(Arc::new(Down))
                .reassign_annotation(42, &move_request())
                .await,
            Err(AnnotationReassignError::Unreachable { .. })
        ));
    }

    #[tokio::test]
    async fn refuses_before_sending_what_hub_would_refuse() {
        let transport = Canned::new(200, &json!({"data": {"id": 42, "revision": 4}}));
        let client =
            OrbitAnnotationsClient::new(Arc::clone(&transport) as Arc<dyn GatewayTransport>);
        for (id, request, field) in [
            (0, move_request(), "id"),
            (
                42,
                AnnotationReassign {
                    expected_revision: 0,
                    ..move_request()
                },
                "expected_revision",
            ),
            (
                42,
                AnnotationReassign {
                    to: owner("env-a", "thread-1"),
                    ..move_request()
                },
                "to",
            ),
            (
                42,
                AnnotationReassign {
                    to: owner("", "thread-2"),
                    ..move_request()
                },
                "to.environment_id",
            ),
            (
                42,
                AnnotationReassign {
                    attempt_id: Some(3),
                    ..move_request()
                },
                "attempt_id",
            ),
        ] {
            match client.reassign_annotation(id, &request).await {
                Err(AnnotationReassignError::Validation { fields, .. }) => {
                    assert!(fields.contains_key(field), "{field}: {fields:?}");
                }
                other => panic!("{field}: {other:?}"),
            }
        }
        assert!(transport.seen.lock().expect("log").is_empty());
    }
}
