//! `task:request-changes` (`POST /tasks/{task}/request-changes`, MCP `task-request-changes`): sends an approved task
//! back for one round on the same copy and branch. An approval held for review before publication gets a correction
//! round whose new approval is held again. An approval that its open pull request already carries gets a fix-up round,
//! exactly as trusted GitHub feedback does, which publishes its new approval to the same pull request. The request is
//! bound to one verified approval by its opaque `review_approval_id` and made idempotent by the caller's `request_id`,
//! which `task_corrections` keeps for the life of the task.

use std::fmt::Write as _;
use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{Host, HostResult, OperationOutput, Refusal};
use orbit_proto::instance_check::Commit;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    SLUG, database_error, feedback,
    model::{AttentionReason, TaskStatus},
    publish,
    store::{self, Row},
    tasks,
    workflow::{self, CorrectionRound},
};

pub(crate) const KIND: &str = "tasks.request_changes";
const FEEDBACK_MAX: usize = 16_000;
const APPROVAL_ID_MAX: usize = 128;

/// The validated body of `task:request-changes`.
#[derive(Debug, Clone)]
pub(crate) struct Input {
    pub review_approval_id: String,
    pub feedback: String,
    pub request_id: Uuid,
}

impl Input {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let value: Value = serde_json::from_slice(body).map_err(|_| {
            crate::validation(
                "Send a JSON object with review_approval_id, feedback and request_id.",
            )
        })?;
        let Some(map) = value.as_object() else {
            return Err(crate::validation("body: must be a JSON object"));
        };
        let mut errors = crate::deliverable::Errors::default();
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "review_approval_id" | "feedback" | "request_id"
            ) {
                errors.add(key.clone(), "is not a task:request-changes field");
            }
        }
        let mut text = |name: &'static str, max: usize| match map.get(name) {
            Some(Value::String(text)) if crate::trim_text(text).is_empty() => {
                errors.add(name, "is required");
                None
            }
            Some(Value::String(text)) if text.chars().count() > max => {
                errors.add(name, format!("must hold at most {max} characters"));
                None
            }
            Some(Value::String(text)) => Some(text.clone()),
            None | Some(Value::Null) => {
                errors.add(name, "is required");
                None
            }
            Some(_) => {
                errors.add(name, "must be a string");
                None
            }
        };
        let review_approval_id = text("review_approval_id", APPROVAL_ID_MAX);
        let feedback = text("feedback", FEEDBACK_MAX);
        let request_id = match map.get("request_id") {
            Some(Value::String(text)) => match Uuid::parse_str(text) {
                Ok(id) if !id.is_nil() => Some(id),
                _ => {
                    errors.add("request_id", "must be a non-nil UUID");
                    None
                }
            },
            None | Some(Value::Null) => {
                errors.add("request_id", "is required");
                None
            }
            Some(_) => {
                errors.add("request_id", "must be a UUID string");
                None
            }
        };
        errors.finish()?;
        let (Some(review_approval_id), Some(feedback), Some(request_id)) =
            (review_approval_id, feedback, request_id)
        else {
            unreachable!("every missing field added an error");
        };
        Ok(Self {
            review_approval_id,
            feedback,
            request_id,
        })
    }
}

/// The result of a `tasks.request_changes` Operation. It names the revoked approval, never a receipt.
#[derive(Debug, Serialize)]
struct Output {
    task_id: i64,
    request_id: Uuid,
    round: u32,
    review_approval_id: String,
    prior_candidate_commit: Commit,
    feedback_sha256: String,
    replayed: bool,
}

fn sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

// ---- records ----

/// One row of `task_corrections`.
#[derive(Debug)]
struct Record {
    round: u32,
    request_id: String,
    review_approval_id: String,
    feedback: String,
    feedback_sha256: String,
    prior_candidate_commit: String,
    operation_id: String,
    prior_reviewer: Option<String>,
    candidate_commit: Option<String>,
    approved_at: Option<String>,
    created_at: String,
}

macro_rules! select_corrections {
    ($tail:literal) => {
        store::sql(concat!(
            "SELECT round, request_id, review_approval_id, feedback, feedback_sha256, prior_candidate_commit, \
             operation_id, prior_reviewer, candidate_commit, approved_at, created_at FROM task_corrections ",
            $tail
        ))
    };
}

fn record(row: &laravel::db::Row) -> laravel::Result<Record> {
    Ok(Record {
        round: u32::try_from(row.try_get::<i64>(0)?)
            .map_err(|_| laravel::Error::msg("stored correction round"))?,
        request_id: row.try_get(1)?,
        review_approval_id: row.try_get(2)?,
        feedback: row.try_get(3)?,
        feedback_sha256: row.try_get(4)?,
        prior_candidate_commit: row.try_get(5)?,
        operation_id: row.try_get(6)?,
        prior_reviewer: row.try_get(7)?,
        candidate_commit: row.try_get(8)?,
        approved_at: row.try_get(9)?,
        created_at: row.try_get(10)?,
    })
}

fn records(rows: &[laravel::db::Row]) -> HostResult<Vec<Record>> {
    rows.iter()
        .map(|row| record(row).map_err(database_error))
        .collect()
}

async fn all(task: i64) -> HostResult<Vec<Record>> {
    records(
        &select_corrections!("WHERE task_id = ?1 ORDER BY round")?
            .bind(task)
            .select()
            .await
            .map_err(database_error)?,
    )
}

async fn by_round(task: i64, round: u32) -> HostResult<Option<Record>> {
    Ok(records(
        &select_corrections!("WHERE task_id = ?1 AND round = ?2")?
            .bind(task)
            .bind(i64::from(round))
            .select()
            .await
            .map_err(database_error)?,
    )?
    .into_iter()
    .next())
}

async fn by_request(task: i64, request: Uuid) -> HostResult<Option<Record>> {
    Ok(records(
        &select_corrections!("WHERE task_id = ?1 AND request_id = ?2")?
            .bind(task)
            .bind(request.to_string())
            .select()
            .await
            .map_err(database_error)?,
    )?
    .into_iter()
    .next())
}

async fn next_round(task: i64) -> HostResult<u32> {
    let last =
        store::sql("SELECT coalesce(max(round), 0) FROM task_corrections WHERE task_id = ?1")?
            .bind(task)
            .scalar::<i64>()
            .await
            .map_err(database_error)?
            .unwrap_or(0);
    u32::try_from(last + 1).map_err(|_| database_error(laravel::Error::msg("correction round")))
}

/// What the implementer and the reviewer of a round receive: the exact feedback and the prior candidate.
fn context_text(round: u32, prior: &Commit, feedback: &str) -> String {
    format!(
        "Requested correction (round {round}). Prior approved candidate: {}.\nFeedback, exactly as requested:\n<<<\n{feedback}\n>>>",
        prior.as_str()
    )
}

/// The correction context of a recorded round, for a retried turn and for the round's reviewer.
pub(crate) async fn context(task: i64, round: &CorrectionRound) -> HostResult<String> {
    let record = by_round(task, round.round)
        .await?
        .ok_or_else(|| database_error(laravel::Error::msg("missing task correction record")))?;
    Ok(context_text(
        round.round,
        &round.prior_candidate,
        &record.feedback,
    ))
}

/// Records a new approval as the approved candidate of the round that led to it: the correction `round`, or the
/// fix-up subtask `work` (source `correction:<round>`) of a round on the published pull request. Any other approval
/// records nothing.
pub(crate) async fn approved(
    task: i64,
    round: Option<&CorrectionRound>,
    work: i64,
    commit: &Commit,
    approval: Option<&str>,
) -> HostResult<()> {
    store::sql(
        "UPDATE task_corrections SET candidate_commit = ?4, approval_id = ?5, approved_at = ?6
         WHERE task_id = ?1 AND (round = ?2
             OR 'correction:' || round = (SELECT source FROM task_feedback_fixups WHERE subtask_id = ?3))",
    )?
    .bind(task)
    .bind(round.map(|round| i64::from(round.round)))
    .bind(work)
    .bind(commit.as_str())
    .bind(approval)
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Keeps the earlier reviewer's conversation and metrics with the round before its fresh reviewer replaces them.
pub(crate) async fn record_prior_reviewer(
    task: i64,
    round: &CorrectionRound,
    reviewer: &Value,
) -> HostResult<()> {
    store::sql(
        "UPDATE task_corrections SET prior_reviewer = coalesce(prior_reviewer, ?3)
         WHERE task_id = ?1 AND round = ?2",
    )?
    .bind(task)
    .bind(i64::from(round.round))
    .bind(reviewer.to_string())
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// The correction history on `task:show`. It names each revoked approval, never a current one or a receipt.
pub(crate) async fn history(task: &Row) -> HostResult<Value> {
    let records = all(task.id).await?;
    let last = records.last().map(|record| record.round);
    let ended = tasks::status_of(task)?.ended();
    Ok(json!(
        records
            .iter()
            .map(|record| {
                let outcome = if record.approved_at.is_some() {
                    "approved"
                } else if ended || Some(record.round) != last {
                    "ended"
                } else {
                    "in_progress"
                };
                json!({
                    "round": record.round,
                    "request_id": record.request_id,
                    "review_approval_id": record.review_approval_id,
                    "feedback": record.feedback,
                    "feedback_sha256": record.feedback_sha256,
                    "prior_candidate_commit": record.prior_candidate_commit,
                    "candidate_commit": record.candidate_commit,
                    "prior_reviewer": record
                        .prior_reviewer
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok()),
                    "outcome": outcome,
                    "created_at": record.created_at,
                    "approved_at": record.approved_at,
                })
            })
            .collect::<Vec<_>>()
    ))
}

// ---- eligibility ----

fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal::conflict(code, message)
}

fn publication_started() -> Refusal {
    refusal(
        "tasks.publication_started",
        "The task's approval is neither held before publication nor the head of its open pull request with nothing else running: a release, a merge, a feedback or conflict round or a publication exists or may exist.",
    )
}

/// Whether the task's Instance is its own active restricted copy in its Project.
pub(crate) async fn own_copy(host: &dyn Host, task: &Row) -> HostResult<bool> {
    let Some(binding) = store::task_instance(task.id).await? else {
        return Ok(false);
    };
    let Some(id) = binding.instance_id else {
        return Ok(false);
    };
    Ok(host.instance(id).await?.is_some_and(|facts| {
        facts.id == id
            && facts.project_id == task.project_id
            && facts.name == binding.name
            && facts.restricted
            && !facts.production
            && facts.status == "active"
            && binding.host.as_ref().is_none_or(|node| node == &facts.node)
    }))
}

/// The approval a request acts on.
struct Eligible {
    commit: Commit,
    approval_id: Option<String>,
    /// The open pull request's number, when the approval is published.
    published: Option<u64>,
}

/// Checks everything but the caller's approval identifier.
async fn eligible(host: &dyn Host, task: &Row) -> HostResult<Eligible> {
    if task.parent_id.is_some() {
        return Err(refusal(
            "tasks.subtask_lifecycle",
            "Request changes on the top-level task.",
        ));
    }
    let not_correctable = || {
        refusal(
            "tasks.not_correctable",
            "Request changes on a task that is waiting for review with an approved candidate. An interactive task takes changes only after task:finish.",
        )
    };
    if tasks::status_of(task)? != TaskStatus::WaitingForReview
        || workflow::interactive_editing(task).await?
    {
        return Err(not_correctable());
    }
    let approval = workflow::held_approval(task.id)
        .await?
        .ok_or_else(not_correctable)?;
    let failed_release = task
        .attention
        .as_ref()
        .is_some_and(|attention| attention.reason == AttentionReason::PublishFailed);
    // After publication only the open pull request's own head takes a round, as trusted GitHub feedback does, and only
    // while no publication, merge, conflict round or attention holds the task.
    let started = publish::started(task.id).await?;
    let mut published = None;
    if started
        && task.attention.is_none()
        && task.merged_at.is_none()
        && workflow::conflict_view(task.id)
            .await?
            .is_some_and(|view| view.round.is_none() && !view.publishing)
    {
        published = publish::pull_request(task.id)
            .await?
            .filter(|pr| pr.commit == approval.commit)
            .map(|pr| pr.number);
    }
    let held = if started {
        published.is_some()
    } else {
        approval.held && !failed_release
    };
    if !held || feedback::pending(task.id).await? {
        return Err(publication_started());
    }
    if !own_copy(host, task).await? {
        return Err(refusal(
            "tasks.instance_unavailable",
            "The task has no active restricted copy of its own.",
        ));
    }
    Ok(Eligible {
        commit: approval.commit,
        approval_id: approval.approval_id,
        published,
    })
}

/// The approval a read offers `request_changes` for, after the same checks as the command.
pub(crate) async fn offer(host: &dyn Host, task: &Row) -> Option<String> {
    let eligible = eligible(host, task).await.ok()?;
    // Only a verified approving receipt for the held commit makes the approval current.
    workflow::approved_review(task.id)
        .await
        .ok()
        .flatten()
        .filter(|review| review.commit == eligible.commit)?;
    eligible.approval_id
}

// ---- the command ----

/// The stored answer to a repeated `request_id`, whatever happened to the task since.
async fn replay(
    host: &dyn Host,
    task: i64,
    input: &Input,
) -> HostResult<Option<axum::response::Response>> {
    let Some(record) = by_request(task, input.request_id).await? else {
        return Ok(None);
    };
    if record.feedback_sha256 != sha256(&input.feedback)
        || record.review_approval_id != input.review_approval_id
    {
        return Err(refusal(
            "tasks.idempotency_conflict",
            "This request_id was already used with a different feedback or review_approval_id.",
        ));
    }
    let operation = record
        .operation_id
        .parse()
        .map_err(|_| database_error(laravel::Error::msg("stored correction operation")))?;
    host.accepted_operation(operation)
        .await?
        .map(Some)
        .ok_or_else(|| Refusal::new(500, "internal", "The correction's Operation is missing."))
}

pub(crate) async fn request(
    host: Arc<dyn Host>,
    id: i64,
    input: Input,
) -> HostResult<axum::response::Response> {
    let task = tasks::find(id).await?;
    if task.parent_id.is_some() {
        return Err(refusal(
            "tasks.subtask_lifecycle",
            "Request changes on the top-level task.",
        ));
    }
    if let Some(answer) = replay(&*host, id, &input).await? {
        return Ok(answer);
    }
    let lock = host.try_lock(SLUG, &id.to_string())?;
    // A duplicate delivery may have committed while this one waited for its first read.
    if let Some(answer) = replay(&*host, id, &input).await? {
        return Ok(answer);
    }
    let task = tasks::find(id).await?;
    let Eligible {
        commit: prior,
        approval_id: current,
        published,
    } = eligible(&*host, &task).await?;
    let verified = workflow::approved_review(id)
        .await
        .ok()
        .flatten()
        .is_some_and(|review| review.commit == prior);
    if !verified || current.as_deref() != Some(input.review_approval_id.as_str()) {
        return Err(refusal(
            "tasks.approval_stale",
            "review_approval_id is not the task's current approval. Read the task again.",
        ));
    }
    // As trusted GitHub feedback: only a pull request still open on the approved head takes the round, and it leaves
    // GitHub's merge queue before anything is recorded, so a refusal or a failed withdrawal can be retried as it was.
    if let Some(number) = published {
        let live = crate::conflict::read(task.project_id, number)
            .await
            .map_err(|error| {
                if error.status >= 500 {
                    error
                } else {
                    publication_started()
                }
            })?;
        if !live.open || live.head != prior {
            return Err(publication_started());
        }
        if live.queued {
            crate::conflict::withdraw(task.project_id, number)
                .await
                .map_err(|_| crate::conflict::github_unavailable())?;
        }
    }
    let orchestration = workflow::held_approval(id)
        .await?
        .map(|approval| approval.orchestration)
        .ok_or_else(|| database_error(laravel::Error::msg("missing held approval")))?;
    let round = next_round(id).await?;
    let feedback_sha256 = sha256(&input.feedback);
    let output = Output {
        task_id: id,
        request_id: input.request_id,
        round,
        review_approval_id: input.review_approval_id.clone(),
        prior_candidate_commit: prior.clone(),
        feedback_sha256: feedback_sha256.clone(),
        replayed: false,
    };
    let subtasks = !store::subtasks(id).await?.is_empty();
    let admit: orbit_extension::AdmitOperation = Box::new(move |operation: Uuid| {
        Box::pin(async move {
            let correction = CorrectionRound {
                round,
                request_id: input.request_id,
                prior_candidate: prior.clone(),
                reviewer_started: false,
            };
            let context = context_text(round, &prior, &input.feedback);
            let mut instruction = format!(
                "A reviewer requested changes on the approved candidate {} (correction round {round}). Keep the existing work on this branch, make the correction below, commit it, and write a delivery receipt for a new candidate commit that differs from {}.",
                prior.as_str(),
                prior.as_str(),
            );
            if subtasks {
                instruction.push_str(" This is one correction over the whole task and its combined candidate: keep every completed subtask and do not redo them.");
            }
            let _ = write!(instruction, "\n\n{context}");
            tasks::transaction(async {
                store::sql(
                    "INSERT INTO task_corrections (task_id, round, request_id, review_approval_id, feedback,
                         feedback_sha256, prior_candidate_commit, operation_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?
                .bind(id)
                .bind(i64::from(round))
                .bind(input.request_id.to_string())
                .bind(&input.review_approval_id)
                .bind(&input.feedback)
                .bind(&feedback_sha256)
                .bind(prior.as_str())
                .bind(operation.to_string())
                .bind(store::ts(Utc::now()))
                .statement()
                .await
                .map_err(database_error)?;
                // Revokes the approval in the same transaction: the new workflow holds no approval.
                if published.is_some() {
                    let brief = format!(
                        "**Slice:** Address the requested change on the task pull request.\n\n{context}"
                    );
                    workflow::begin_fixup(id, &format!("correction:{round}"), "Address requested changes", &brief)
                        .await
                } else {
                    workflow::begin_correction(id, orchestration, correction, &instruction).await
                }
            })
            .await
        })
    });
    let worker = Arc::clone(&host);
    host.start_admitted_operation_with_input(
        KIND,
        crate::operation_input(id),
        lock,
        admit,
        Box::pin(async move {
            // A round on the published pull request sends its turn as trusted GitHub feedback does, waking the task
            // instance first when it sleeps.
            let dispatched = if published.is_some() {
                workflow::dispatch_feedback(&*worker, id).await
            } else {
                workflow::dispatch_with_host(&worker, id).await
            };
            // A refused or lost dispatch flags `turn_failed` and keeps the round; task:start resends it.
            if let Err(error) = dispatched {
                tracing::warn!(
                    task = id,
                    code = error.code,
                    "Correction turn dispatch failed"
                );
            }
            OperationOutput::new(output)
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_needs_bounded_feedback_an_approval_and_a_request_id() {
        let id = Uuid::new_v4();
        let parsed = Input::parse(
            json!({"review_approval_id": "a1", "feedback": " Fix it ", "request_id": id})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(parsed.feedback, " Fix it ");
        assert_eq!(parsed.request_id, id);
        for body in [
            json!({}),
            json!({"review_approval_id": "a1", "feedback": " \n", "request_id": id}),
            json!({"review_approval_id": "", "feedback": "x", "request_id": id}),
            json!({"review_approval_id": "a1", "feedback": "x".repeat(16_001), "request_id": id}),
            json!({"review_approval_id": "a1", "feedback": "x", "request_id": Uuid::nil()}),
            json!({"review_approval_id": "a1", "feedback": "x", "request_id": "nope"}),
            json!({"review_approval_id": "a1", "feedback": "x", "request_id": id, "merge": true}),
        ] {
            let refused = Input::parse(body.to_string().as_bytes()).unwrap_err();
            assert_eq!(
                (refused.status, refused.code),
                (422, "validation_failed"),
                "{body}"
            );
        }
        assert!(Input::parse(b"[]").is_err());
    }
}
