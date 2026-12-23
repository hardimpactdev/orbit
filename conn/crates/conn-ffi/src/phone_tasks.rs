//! UniFFI surface for submitting a Backlog draft with `task:create` (`POST /api/v1/tasks`):
//! Save, and Save and start.
//!
//! This module only submits. It mirrors [`conn_orbit::TaskDraftSubmission`] and
//! [`conn_orbit::TaskSubmitError`] one for one and calls
//! [`conn_orbit::OrbitTasksClient::save_task_draft`] and
//! [`conn_orbit::OrbitTasksClient::save_and_start_task`] on the core's Gateway transport. The
//! saved task comes back as an [`FfiTaskSummary`]; the board and its rows stay where they are.
//!
//! Save and start is one request with `start: true` and a non-nil `submission_id`, never a create
//! followed by a start. Keep the same `submission_id` across retries: after
//! [`FfiTaskSubmitError::Unreachable`] the draft may be saved, and a retry with the same ID
//! answers that task, even when it switches between Save and Save and start.

use std::collections::HashMap;

use conn_orbit::{TaskDraftSubmission, TaskRunner, TaskSubmitError};

use crate::orbit::{FfiTaskSummary, OrbitCore};

/// The macOS runner of an interactive task (mirrors [`TaskRunner`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTaskRunner {
    pub node: String,
    pub vm_template: String,
}

/// One Backlog draft (mirrors [`TaskDraftSubmission`]). Optional members are left out of the
/// request when `None`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTaskDraftSubmission {
    /// The Project, from 1.
    pub project_id: i64,
    /// 1 to 160 characters.
    pub title: String,
    /// 1 to 8000 characters.
    pub brief: String,
    /// Left out, or `"backlog"`. A draft is never submitted in `todo`.
    pub status: Option<String>,
    pub issue: Option<u32>,
    /// `"automated"` or `"interactive"`.
    pub mode: Option<String>,
    pub runner: Option<FfiTaskRunner>,
    /// A non-nil UUID picked once per draft and kept across retries. Save and start requires one.
    pub submission_id: Option<String>,
    /// The Project's GitHub repository, `owner/name`.
    pub repo: Option<String>,
    /// Sent together with `base_commit`.
    pub base_ref: Option<String>,
    /// The full lower-case commit `base_ref` pointed to.
    pub base_commit: Option<String>,
    pub excluded_changes: Option<Vec<String>>,
    /// A private opaque reference to where the brief came from. Needs Gateway access.
    pub source_link: Option<String>,
}

/// Why a draft was not saved, or why Conn cannot tell whether it was (mirrors
/// [`TaskSubmitError`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiTaskSubmitError {
    /// `409 tasks.submission_conflict`: this `submission_id` already saved a different request.
    /// `task_id` is the task it saved (`error.details.task_id`).
    #[error("{message}")]
    SubmissionConflict {
        task_id: Option<i64>,
        message: String,
    },
    /// `422 validation_failed`: one message per refused member, such as
    /// `submission_id: "must be a non-nil UUID"`. Conn also answers this before sending a draft
    /// the Hub would refuse.
    #[error("{message}")]
    Validation {
        fields: HashMap<String, String>,
        message: String,
    },
    /// `422 tasks.repository_mismatch`: `repo` is not the Project's repository.
    #[error("{message}")]
    RepositoryMismatch { message: String },
    /// `403` with the Hub's code, such as `node_access.required` for a source link without
    /// Gateway access.
    #[error("{message}")]
    Forbidden { code: String, message: String },
    /// Any other refusal. `status` is `0` when Conn refused the request before sending it.
    #[error("{message}")]
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// No answer. The draft may be saved: retry with the same `submission_id`.
    #[error("{message}")]
    Unreachable { message: String },
}

impl From<TaskSubmitError> for FfiTaskSubmitError {
    fn from(error: TaskSubmitError) -> Self {
        match error {
            TaskSubmitError::SubmissionConflict { task_id, message } => Self::SubmissionConflict {
                task_id: task_id.and_then(|id| i64::try_from(id).ok()),
                message,
            },
            TaskSubmitError::Validation { fields, message } => Self::Validation {
                fields: fields.into_iter().collect(),
                message,
            },
            TaskSubmitError::RepositoryMismatch { message } => Self::RepositoryMismatch { message },
            TaskSubmitError::Forbidden { code, message } => Self::Forbidden { code, message },
            TaskSubmitError::Rejected {
                status,
                code,
                message,
            } => Self::Rejected {
                status,
                code,
                message,
            },
            TaskSubmitError::Unreachable { message } => Self::Unreachable { message },
        }
    }
}

/// The shared draft. A negative `project_id` becomes `0`, which the shared check refuses with
/// its own `project_id` message.
fn shared_draft(draft: FfiTaskDraftSubmission) -> TaskDraftSubmission {
    TaskDraftSubmission {
        project_id: u64::try_from(draft.project_id).unwrap_or(0),
        // This text-only draft has no structured commands. Review the submitted brief.
        objectives: vec![conn_orbit::ProposalObjective {
            id: "outcome".into(),
            position: 1,
            title: draft.title.clone(),
            area: None,
            verify_command: None,
            directory: None,
            verify_note: Some(draft.brief.clone()),
        }],
        title: draft.title,
        brief: draft.brief,
        status: draft.status,
        issue: draft.issue,
        mode: draft.mode,
        runner: draft.runner.map(|runner| TaskRunner {
            node: runner.node,
            vm_template: runner.vm_template,
        }),
        submission_id: draft.submission_id,
        repo: draft.repo,
        base_ref: draft.base_ref,
        base_commit: draft.base_commit,
        excluded_changes: draft.excluded_changes,
        source_link: draft.source_link,
    }
}

impl OrbitCore {
    async fn submit_task_draft(
        &self,
        draft: FfiTaskDraftSubmission,
        start: bool,
    ) -> Result<FfiTaskSummary, FfiTaskSubmitError> {
        let draft = shared_draft(draft);
        let client = self.tasks_client();
        let answer = self
            .spawn_cancellable_on_rt(async move {
                Ok(if start {
                    client.save_and_start_task(&draft).await
                } else {
                    client.save_task_draft(&draft).await
                })
            })
            .await
            .map_err(|_| FfiTaskSubmitError::Unreachable {
                message: "Conn is shutting down, so the draft may not be saved. Retry with the \
                          same submission ID."
                    .to_owned(),
            })?;
        answer
            .map(|task| FfiTaskSummary::from(&task))
            .map_err(Into::into)
    }
}

#[uniffi::export]
impl OrbitCore {
    /// Saves a Backlog draft with one `POST /api/v1/tasks` and answers the saved task. A retry
    /// with the same `submission_id` answers the task the first request saved.
    ///
    /// # Errors
    ///
    /// [`FfiTaskSubmitError`]. Only [`FfiTaskSubmitError::Unreachable`] is retryable, with the
    /// same `submission_id`.
    pub async fn save_task_draft(
        &self,
        draft: FfiTaskDraftSubmission,
    ) -> Result<FfiTaskSummary, FfiTaskSubmitError> {
        self.submit_task_draft(draft, false).await
    }

    /// Save and start: the same single `POST /api/v1/tasks` with `start: true`, so the Hub saves
    /// the draft and records the requested start together. Requires a non-nil `submission_id`.
    /// After a Save of the same `submission_id` went through, this answers that task rather than
    /// making a second one.
    ///
    /// # Errors
    ///
    /// [`FfiTaskSubmitError`]. Only [`FfiTaskSubmitError::Unreachable`] is retryable, with the
    /// same `submission_id`.
    pub async fn save_and_start_task(
        &self,
        draft: FfiTaskDraftSubmission,
    ) -> Result<FfiTaskSummary, FfiTaskSubmitError> {
        self.submit_task_draft(draft, true).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use conn_orbit::gateway::{GatewayError, GatewayMethod, GatewayRequest, GatewayResponse};
    use serde_json::{Value, json};

    use super::*;
    use crate::orbit::tests::MockGateway;
    use crate::orbit::{FfiTaskLane, FfiTaskStatus};

    const SUBMISSION: &str = "0b6f6c4e-3f1a-4a5e-9d63-2f4b1c0d9e7a";
    const REQUESTED: &str = "2026-12-19T12:00:00Z";

    /// A Hub answering each request with the next scripted reply and recording the request.
    struct Hub {
        orbit: Arc<OrbitCore>,
        seen: Arc<Mutex<Vec<GatewayRequest>>>,
    }

    impl Hub {
        fn new(replies: Vec<Result<(u16, Value), GatewayError>>) -> Self {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&seen);
            let mut replies = VecDeque::from(replies);
            let gateway = MockGateway::new(move |request: GatewayRequest| {
                log.lock().expect("log").push(request);
                replies
                    .pop_front()
                    .expect("a scripted reply")
                    .map(|(status, body)| GatewayResponse {
                        status,
                        body: body.to_string(),
                    })
            });
            Self {
                orbit: OrbitCore::with_transport(gateway).expect("OrbitCore"),
                seen,
            }
        }

        fn save(
            &self,
            draft: FfiTaskDraftSubmission,
        ) -> Result<FfiTaskSummary, FfiTaskSubmitError> {
            futures::executor::block_on(self.orbit.save_task_draft(draft))
        }

        fn start(
            &self,
            draft: FfiTaskDraftSubmission,
        ) -> Result<FfiTaskSummary, FfiTaskSubmitError> {
            futures::executor::block_on(self.orbit.save_and_start_task(draft))
        }

        fn bodies(&self) -> Vec<Value> {
            self.seen
                .lock()
                .expect("log")
                .iter()
                .map(|request| {
                    assert_eq!(request.method, GatewayMethod::Post);
                    assert_eq!(request.path, "/tasks");
                    assert!(request.root, "task:create is a root call");
                    serde_json::from_str(request.body.as_deref().expect("a body")).expect("JSON")
                })
                .collect()
        }
    }

    fn draft() -> FfiTaskDraftSubmission {
        FfiTaskDraftSubmission {
            project_id: 7,
            title: "Add a Save and start button".to_owned(),
            brief: "Let the Backlog start a draft in one step.".to_owned(),
            status: None,
            issue: None,
            mode: None,
            runner: None,
            submission_id: Some(SUBMISSION.to_owned()),
            repo: None,
            base_ref: None,
            base_commit: None,
            excluded_changes: None,
            source_link: None,
        }
    }

    fn saved(start_requested_at: Option<&str>) -> Value {
        json!({
            "data": {
                "id": 91,
                "project": { "id": 7, "slug": "conn", "name": "Conn", "code": "CON" },
                "title": "Add a Save and start button",
                "status": "backlog",
                "start_requested_at": start_requested_at,
                "created_at": "2026-12-19T12:00:00Z",
                "updated_at": "2026-12-19T12:00:00Z"
            }
        })
    }

    fn refusal(status: u16, code: &str, message: &str, details: Value) -> (u16, Value) {
        (
            status,
            json!({ "error": { "code": code, "message": message, "details": details } }),
        )
    }

    #[test]
    fn save_draft_sends_one_create_without_start_and_answers_the_backlog_task() {
        let hub = Hub::new(vec![Ok((201, saved(None)))]);
        let task = hub.save(draft()).expect("saved");
        assert_eq!(task.id, 91);
        assert_eq!(task.status, FfiTaskStatus::Backlog);
        assert_eq!(task.lane, FfiTaskLane::Backlog);
        assert_eq!(task.start_requested_at, None);
        assert_eq!(
            hub.bodies(),
            vec![json!({
                "project_id": 7,
                "title": "Add a Save and start button",
                "brief": "Let the Backlog start a draft in one step.",
                "objectives":[{"id":"outcome","position":1,"title":"Add a Save and start button","verify_note":"Let the Backlog start a draft in one step."}],
                "submission_id": SUBMISSION,
            })]
        );
    }

    #[test]
    fn save_and_start_is_one_create_with_start_and_exposes_start_requested_at() {
        let hub = Hub::new(vec![Ok((201, saved(Some(REQUESTED))))]);
        let task = hub.start(draft()).expect("saved and started");
        assert_eq!(task.start_requested_at.as_deref(), Some(REQUESTED));
        let bodies = hub.bodies();
        assert_eq!(bodies.len(), 1, "never a create followed by a start");
        assert_eq!(bodies[0]["start"], json!(true));
        assert_eq!(bodies[0]["submission_id"], json!(SUBMISSION));
    }

    #[test]
    fn provenance_and_runner_members_reach_the_request() {
        let hub = Hub::new(vec![Ok((201, saved(None)))]);
        let commit = "a03df2450f0170f2b9b9814dd66bbd9192949e86";
        hub.save(FfiTaskDraftSubmission {
            status: Some("backlog".to_owned()),
            issue: Some(42),
            mode: Some("interactive".to_owned()),
            runner: Some(FfiTaskRunner {
                node: "nick".to_owned(),
                vm_template: "nick-vm".to_owned(),
            }),
            repo: Some("hardimpactdev/orbit".to_owned()),
            base_ref: Some("main".to_owned()),
            base_commit: Some(commit.to_owned()),
            excluded_changes: Some(vec!["notes.md".to_owned()]),
            source_link: Some("conn://thread/env-1/thread-1".to_owned()),
            ..draft()
        })
        .expect("saved");
        let body = &hub.bodies()[0];
        assert_eq!(body["status"], json!("backlog"));
        assert_eq!(body["issue"], json!(42));
        assert_eq!(body["mode"], json!("interactive"));
        assert_eq!(
            body["runner"],
            json!({ "node": "nick", "vm_template": "nick-vm" })
        );
        assert_eq!(body["repo"], json!("hardimpactdev/orbit"));
        assert_eq!(body["base_ref"], json!("main"));
        assert_eq!(body["base_commit"], json!(commit));
        assert_eq!(body["excluded_changes"], json!(["notes.md"]));
        assert_eq!(body["source_link"], json!("conn://thread/env-1/thread-1"));
        assert!(body.get("start").is_none());
    }

    #[test]
    fn an_invalid_or_missing_submission_id_is_refused_before_sending() {
        let hub = Hub::new(vec![]);
        let nil = hub
            .save(FfiTaskDraftSubmission {
                submission_id: Some("00000000-0000-0000-0000-000000000000".to_owned()),
                ..draft()
            })
            .expect_err("nil UUID");
        let FfiTaskSubmitError::Validation { fields, .. } = nil else {
            panic!("expected a validation error, got {nil:?}");
        };
        assert_eq!(
            fields.get("submission_id").map(String::as_str),
            Some("must be a non-nil UUID")
        );

        let missing = hub
            .start(FfiTaskDraftSubmission {
                submission_id: None,
                ..draft()
            })
            .expect_err("Save and start needs an ID");
        assert!(
            matches!(&missing, FfiTaskSubmitError::Validation { fields, .. } if fields.contains_key("start")),
            "{missing:?}"
        );

        let negative = hub
            .save(FfiTaskDraftSubmission {
                project_id: -3,
                ..draft()
            })
            .expect_err("negative project");
        assert!(
            matches!(&negative, FfiTaskSubmitError::Validation { fields, .. } if fields.contains_key("project_id")),
            "{negative:?}"
        );
        assert!(hub.seen.lock().expect("log").is_empty(), "nothing was sent");
    }

    #[test]
    fn an_unreachable_save_is_retried_with_the_same_submission_id_and_replays() {
        let hub = Hub::new(vec![
            Err(GatewayError::Timeout),
            Ok((200, saved(None))),
            Ok((200, saved(Some(REQUESTED)))),
        ]);
        let lost = hub.save(draft()).expect_err("no answer");
        assert!(matches!(lost, FfiTaskSubmitError::Unreachable { .. }));
        assert_eq!(hub.save(draft()).expect("replayed").id, 91);
        let started = hub
            .start(draft())
            .expect("Save then Save and start replays");
        assert_eq!(started.id, 91);
        assert_eq!(started.start_requested_at.as_deref(), Some(REQUESTED));
        let ids: Vec<Value> = hub
            .bodies()
            .iter()
            .map(|b| b["submission_id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(SUBMISSION); 3]);
    }

    #[test]
    fn hub_refusals_map_to_structured_errors() {
        let hub = Hub::new(vec![
            Ok(refusal(
                409,
                "tasks.submission_conflict",
                "This submission already saved another task.",
                json!({ "task_id": 88 }),
            )),
            Ok(refusal(
                422,
                "validation_failed",
                "The task is invalid.",
                json!({ "fields": { "title": ["is required"], "submission_id": "must be a non-nil UUID" } }),
            )),
            Ok(refusal(
                422,
                "tasks.repository_mismatch",
                "The repository is not the Project's.",
                Value::Null,
            )),
            Ok(refusal(
                403,
                "node_access.required",
                "A source link needs Gateway access.",
                Value::Null,
            )),
            Ok(refusal(
                409,
                "extension.disabled",
                "Tasks is off.",
                Value::Null,
            )),
            Ok((503, json!("upstream down"))),
        ]);

        assert_eq!(
            hub.save(draft()).expect_err("conflict"),
            FfiTaskSubmitError::SubmissionConflict {
                task_id: Some(88),
                message: "This submission already saved another task.".to_owned(),
            }
        );
        assert_eq!(
            hub.save(draft()).expect_err("validation"),
            FfiTaskSubmitError::Validation {
                fields: HashMap::from([
                    ("title".to_owned(), "is required".to_owned()),
                    (
                        "submission_id".to_owned(),
                        "must be a non-nil UUID".to_owned()
                    ),
                ]),
                message: "The task is invalid.".to_owned(),
            }
        );
        assert_eq!(
            hub.save(draft()).expect_err("mismatch"),
            FfiTaskSubmitError::RepositoryMismatch {
                message: "The repository is not the Project's.".to_owned(),
            }
        );
        assert_eq!(
            hub.save(draft()).expect_err("forbidden"),
            FfiTaskSubmitError::Forbidden {
                code: "node_access.required".to_owned(),
                message: "A source link needs Gateway access.".to_owned(),
            }
        );
        assert_eq!(
            hub.save(draft()).expect_err("rejected"),
            FfiTaskSubmitError::Rejected {
                status: 409,
                code: Some("extension.disabled".to_owned()),
                message: "Tasks is off.".to_owned(),
            }
        );
        assert!(matches!(
            hub.save(draft()).expect_err("proxy"),
            FfiTaskSubmitError::Unreachable { .. }
        ));
    }

    #[test]
    fn every_shared_error_maps_one_for_one() {
        assert_eq!(
            FfiTaskSubmitError::from(TaskSubmitError::SubmissionConflict {
                task_id: None,
                message: "m".to_owned(),
            }),
            FfiTaskSubmitError::SubmissionConflict {
                task_id: None,
                message: "m".to_owned(),
            }
        );
        assert_eq!(
            FfiTaskSubmitError::from(TaskSubmitError::Rejected {
                status: 0,
                code: None,
                message: "m".to_owned(),
            }),
            FfiTaskSubmitError::Rejected {
                status: 0,
                code: None,
                message: "m".to_owned(),
            }
        );
        assert_eq!(
            FfiTaskSubmitError::from(TaskSubmitError::Unreachable {
                message: "m".to_owned(),
            }),
            FfiTaskSubmitError::Unreachable {
                message: "m".to_owned(),
            }
        );
    }
}
