//! A Backlog draft submitted with `task:create` (`POST /api/v1/tasks`): Save, and Save and start.
//!
//! Hub's `create_route` (`crates/ext-tasks/src/lib.rs`) and its draft members
//! (`crates/ext-tasks/src/brief/draft.rs`, `FIELDS`) define the body. A draft is saved in
//! `backlog`. Save and start sends the same body with `start: true` in the same single request,
//! so the Hub saves the draft and records the requested start in one transaction. Conn never
//! sends a create followed by a separate start.
//!
//! `submission_id` is a non-nil UUID the caller picks once per draft and keeps across retries.
//! The same caller sending the same ID with the same request gets the task the first request
//! created (`200` or `201`). That holds even when the retry switches between Save and Save and
//! start, because `start` is not part of the request's fingerprint. A lost reply
//! ([`TaskSubmitError::Unreachable`]) is therefore retried with the same ID, never a new one.

use std::collections::BTreeMap;

use conn_contract::brief_proposal::ProposalObjective;
use serde::Serialize;
use serde_json::Value;

use super::gateway::GatewayError;
use super::tasks::{TaskSummary, decode_error_envelope, decode_task_created};

/// `task:create`'s title limit, in characters.
pub const TASK_TITLE_MAX: usize = 160;
/// `task:create`'s brief limit, in characters.
pub const TASK_BRIEF_MAX: usize = 8000;

/// The macOS runner of an interactive task: `{ node, vm_template }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskRunner {
    pub node: String,
    pub vm_template: String,
}

/// One Backlog draft, as `task:create` takes it. Optional members are left out when `None`.
///
/// It carries no `parent_id`, `deliverables` or `subtasks`: a draft is a top-level task whose
/// brief is reviewed later. Whether it starts is the method's choice
/// ([`crate::OrbitTasksClient::save_task_draft`] or
/// [`crate::OrbitTasksClient::save_and_start_task`]), not a member here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskDraftSubmission {
    pub project_id: u64,
    pub title: String,
    pub brief: String,
    pub objectives: Vec<ProposalObjective>,
    /// Left out, or `"backlog"`. A draft is never submitted in `todo`.
    pub status: Option<String>,
    pub issue: Option<u32>,
    /// `"automated"` or `"interactive"`.
    pub mode: Option<String>,
    pub runner: Option<TaskRunner>,
    /// A non-nil UUID, kept across retries. Save and start requires one.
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

/// The JSON body of `POST /api/v1/tasks`.
#[derive(Debug, Serialize)]
struct TaskCreateBody<'a> {
    project_id: u64,
    title: &'a str,
    brief: &'a str,
    objectives: &'a [ProposalObjective],
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<&'a TaskRunner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submission_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_ref: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_commit: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    excluded_changes: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_link: Option<&'a str>,
}

/// Why a draft was not saved, or why Conn cannot tell whether it was.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskSubmitError {
    /// `409 tasks.submission_conflict`: this `submission_id` already saved a different request.
    /// `task_id` is the task it saved (`error.details.task_id`).
    #[error("{message}")]
    SubmissionConflict {
        task_id: Option<u64>,
        message: String,
    },
    /// `422 validation_failed`: one message per refused member, such as
    /// `submission_id: "must be a non-nil UUID"`. Several messages for one member are joined
    /// with `"; "`. Conn also returns this before sending a draft the Hub would refuse.
    #[error("{message}")]
    Validation {
        fields: BTreeMap<String, String>,
        message: String,
    },
    /// `422 tasks.repository_mismatch`: `repo` is not the Project's repository.
    #[error("{message}")]
    RepositoryMismatch { message: String },
    /// `403`: the caller may not submit this draft, with the Hub's code, such as
    /// `node_access.required` for a source link without Gateway access.
    #[error("{message}")]
    Forbidden { code: String, message: String },
    /// Any other refusal. `status` is `0` when Conn refused the request before sending it.
    #[error("{message}")]
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// No answer: a network failure, a timeout, or a proxy's `502`/`503`/`504` without the
    /// Gateway's error body. The draft may or may not be saved; retry with the same
    /// `submission_id`.
    #[error("{message}")]
    Unreachable { message: String },
}

impl TaskSubmitError {
    /// Whether retrying the same request with the same `submission_id` is the right next step.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Unreachable { .. })
    }
}

/// Collects field messages, keyed like the Hub's `details.fields`.
#[derive(Default)]
struct FieldErrors(BTreeMap<String, String>);

impl FieldErrors {
    fn add(&mut self, field: &str, message: &str) {
        self.0
            .entry(field.to_owned())
            .and_modify(|existing| {
                existing.push_str("; ");
                existing.push_str(message);
            })
            .or_insert_with(|| message.to_owned());
    }

    fn finish(self) -> Result<(), TaskSubmitError> {
        if self.0.is_empty() {
            return Ok(());
        }
        let message = self
            .0
            .iter()
            .map(|(field, message)| format!("{field}: {message}"))
            .collect::<Vec<_>>()
            .join("; ");
        Err(TaskSubmitError::Validation {
            fields: self.0,
            message,
        })
    }
}

/// A non-nil hyphenated UUID, such as `0b6f6c4e-3f1a-4a5e-9d63-2f4b1c0d9e7a`.
#[must_use]
pub fn is_submission_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, b)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
        && value.bytes().any(|b| b.is_ascii_hexdigit() && b != b'0')
}

fn check_text(errors: &mut FieldErrors, field: &str, value: &str, max: usize) {
    if value.trim().is_empty() {
        errors.add(field, "is required");
    } else if value.chars().count() > max {
        errors.add(field, &format!("must be at most {max} characters"));
    }
}

/// Checks what Conn can check without the Hub, with the Hub's messages, so a draft that cannot
/// be saved is refused before it is sent.
fn validate(draft: &TaskDraftSubmission, start: bool) -> Result<(), TaskSubmitError> {
    let mut errors = FieldErrors::default();
    if !ProposalObjective::valid_list(&draft.objectives) {
        errors.add(
            "objectives",
            "provide a nonempty list of distinct verifiable objectives",
        );
    }
    if draft.project_id == 0 {
        errors.add("project_id", "must be a Project id, a whole number from 1");
    }
    check_text(&mut errors, "title", &draft.title, TASK_TITLE_MAX);
    check_text(&mut errors, "brief", &draft.brief, TASK_BRIEF_MAX);
    if draft.status.as_deref().is_some_and(|s| s != "backlog") {
        errors.add("status", "must be backlog for a draft");
    }
    if draft
        .issue
        .is_some_and(|n| !(1..=2_147_483_647).contains(&n))
    {
        errors.add("issue", "must be a GitHub issue number from 1");
    }
    if draft
        .mode
        .as_deref()
        .is_some_and(|m| !matches!(m, "automated" | "interactive"))
    {
        errors.add("mode", "must be automated or interactive");
    }
    match draft.submission_id.as_deref() {
        Some(id) if !is_submission_id(id) => errors.add("submission_id", "must be a non-nil UUID"),
        None if start => errors.add(
            "start",
            "needs a submission_id, so a retry of Save and start reuses the same task",
        ),
        _ => {}
    }
    match (draft.base_ref.is_some(), draft.base_commit.is_some()) {
        (true, false) => errors.add("base_commit", "is required with base_ref"),
        (false, true) => errors.add("base_ref", "is required with base_commit"),
        _ => {}
    }
    errors.finish()
}

/// The serialized body of one `task:create`, after the local checks.
pub(crate) fn create_body(
    draft: &TaskDraftSubmission,
    start: bool,
) -> Result<String, TaskSubmitError> {
    validate(draft, start)?;
    let body = TaskCreateBody {
        project_id: draft.project_id,
        title: &draft.title,
        brief: &draft.brief,
        objectives: &draft.objectives,
        status: draft.status.as_deref(),
        issue: draft.issue,
        mode: draft.mode.as_deref(),
        runner: draft.runner.as_ref(),
        submission_id: draft.submission_id.as_deref(),
        start: start.then_some(true),
        repo: draft.repo.as_deref(),
        base_ref: draft.base_ref.as_deref(),
        base_commit: draft.base_commit.as_deref(),
        excluded_changes: draft.excluded_changes.as_deref(),
        source_link: draft.source_link.as_deref(),
    };
    serde_json::to_string(&body).map_err(|error| TaskSubmitError::Rejected {
        status: 0,
        code: None,
        message: format!("The draft could not be encoded: {error}"),
    })
}

/// A transport failure: no answer is [`TaskSubmitError::Unreachable`]; a request the client
/// refused to send never left, so it is a local [`TaskSubmitError::Rejected`].
pub(crate) fn transport_error(error: GatewayError) -> TaskSubmitError {
    match error {
        GatewayError::Timeout | GatewayError::Network(_) => TaskSubmitError::Unreachable {
            message: format!("The Orbit Gateway did not answer: {error}"),
        },
        GatewayError::PathNotAllowed
        | GatewayError::QueryNotAllowed
        | GatewayError::InvalidRequest(_) => TaskSubmitError::Rejected {
            status: 0,
            code: None,
            message: error.to_string(),
        },
    }
}

/// `details.fields` of a validation refusal: each member's message, or its list joined.
fn field_messages(details: Option<&Value>) -> BTreeMap<String, String> {
    let Some(fields) = details
        .and_then(|d| d.get("fields"))
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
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

/// The Gateway's answer to one `task:create`: the saved task on `200` or `201`, or the refusal.
pub(crate) fn decode_answer(status: u16, body: &str) -> Result<TaskSummary, TaskSubmitError> {
    let json = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    if matches!(status, 200 | 201) {
        return decode_task_created(&json).ok_or_else(|| TaskSubmitError::Rejected {
            status,
            code: None,
            message: "The Orbit Gateway sent an unexpected task-create response.".to_owned(),
        });
    }
    let Some((code, message)) = decode_error_envelope(&json) else {
        let message = format!("The Orbit Gateway answered {status}.");
        return Err(if matches!(status, 502..=504) {
            TaskSubmitError::Unreachable { message }
        } else {
            TaskSubmitError::Rejected {
                status,
                code: None,
                message,
            }
        });
    };
    let details = json.get("error").and_then(|e| e.get("details"));
    Err(match (status, code.as_str()) {
        (409, "tasks.submission_conflict") => TaskSubmitError::SubmissionConflict {
            task_id: details
                .and_then(|d| d.get("task_id"))
                .and_then(Value::as_u64),
            message,
        },
        (422, "tasks.repository_mismatch") => TaskSubmitError::RepositoryMismatch { message },
        (422, "validation_failed" | "validation.failed") => TaskSubmitError::Validation {
            fields: field_messages(details),
            message,
        },
        (403, _) => TaskSubmitError::Forbidden { code, message },
        _ => TaskSubmitError::Rejected {
            status,
            code: Some(code),
            message,
        },
    })
}
