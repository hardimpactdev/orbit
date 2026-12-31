//! `task:request-changes` (`POST /tasks/{task}/request-changes`, MCP `task-request-changes`): sends an approved task
//! back for one round on the same copy, branch and pull request. Every approval publishes its ready pull request, so the
//! request acts only on the head its open pull request carries: it gets a fix-up round, exactly as trusted GitHub
//! feedback does, which fast-forwards the same branch and publishes its new approval to the same pull request. The
//! request is bound to that head by `head_sha`, checked live on GitHub, and made idempotent by the caller's
//! `request_id`, which `task_corrections` keeps for the life of the task with the head it acted on.
//!
//! `review_approval_id` is deprecated: `task:show` still names the current approval and a request may still carry one,
//! which is ignored, until the hosted Tasks panel sends `head_sha`. A request without `head_sha` is refused, never
//! bound to the live head in its place.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{Caller, Host, HostResult, OperationOutput, Refusal};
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
    tasks, workflow,
};

pub(crate) const KIND: &str = "tasks.request_changes";
const FEEDBACK_MAX: usize = 16_000;
const APPROVAL_ID_MAX: usize = 128;

/// The validated body of `task:request-changes`.
#[derive(Debug, Clone)]
pub(crate) struct Input {
    /// The open pull request's head the request acts on, as `hub.head_sha` on `task:show` names it.
    pub head_sha: Commit,
    pub feedback: String,
    pub request_id: Uuid,
}

fn head_sha_required() -> Refusal {
    Refusal::new(
        422,
        "tasks.head_sha_required",
        "Send head_sha, the open pull request's head as hub.head_sha on task:show names it. review_approval_id alone is no longer accepted.",
    )
}

impl Input {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let value: Value = serde_json::from_slice(body).map_err(|_| {
            crate::validation("Send a JSON object with head_sha, feedback and request_id.")
        })?;
        let Some(map) = value.as_object() else {
            return Err(crate::validation("body: must be a JSON object"));
        };
        // A legacy request names only an approval: it is refused before anything is read, never bound to the live head.
        if matches!(map.get("head_sha"), None | Some(Value::Null)) {
            return Err(head_sha_required());
        }
        let mut errors = crate::validation::Errors::default();
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "head_sha" | "review_approval_id" | "feedback" | "request_id"
            ) {
                errors.add(key.clone(), "is not a task:request-changes field");
            }
        }
        // Deprecated and ignored, but still a bounded string when sent.
        match map.get("review_approval_id") {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) if text.chars().count() <= APPROVAL_ID_MAX => {}
            Some(Value::String(_)) => errors.add(
                "review_approval_id",
                format!("must hold at most {APPROVAL_ID_MAX} characters"),
            ),
            Some(_) => errors.add("review_approval_id", "must be a string"),
        }
        let head_sha = if let Some(Value::String(text)) = map.get("head_sha") {
            Commit::parse(text).or_else(|| {
                errors.add("head_sha", "must be a full hexadecimal commit SHA");
                None
            })
        } else {
            errors.add("head_sha", "must be a string");
            None
        };
        let feedback = match map.get("feedback") {
            Some(Value::String(text)) if crate::trim_text(text).is_empty() => {
                errors.add("feedback", "is required");
                None
            }
            Some(Value::String(text)) if text.chars().count() > FEEDBACK_MAX => {
                errors.add(
                    "feedback",
                    format!("must hold at most {FEEDBACK_MAX} characters"),
                );
                None
            }
            Some(Value::String(text)) => Some(text.clone()),
            None | Some(Value::Null) => {
                errors.add("feedback", "is required");
                None
            }
            Some(_) => {
                errors.add("feedback", "must be a string");
                None
            }
        };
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
        let (Some(head_sha), Some(feedback), Some(request_id)) = (head_sha, feedback, request_id)
        else {
            unreachable!("every missing field added an error");
        };
        Ok(Self {
            head_sha,
            feedback,
            request_id,
        })
    }
}

/// The write needs the Hub access of the other task lifecycle commands. Checked before any replay or record.
pub(crate) async fn authorize(host: &dyn Host, caller: &Caller) -> HostResult<()> {
    if host.hub_access(caller).await? {
        Ok(())
    } else {
        Err(Refusal::new(
            403,
            "node_access.required",
            "Requesting changes on a task needs Hub access.",
        ))
    }
}

/// The result of a `tasks.request_changes` Operation. It names the head it acted on, never a receipt.
#[derive(Debug, Serialize)]
struct Output {
    task_id: i64,
    request_id: Uuid,
    round: u32,
    head_sha: Commit,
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
pub(crate) struct Record {
    round: u32,
    request_id: String,
    /// The approval a round recorded before requests named the head; null since.
    review_approval_id: Option<String>,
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
             operation_id, prior_reviewer, candidate_commit, approved_at, created_at, task_id FROM task_corrections ",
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

#[cfg(test)]
async fn all(task: i64) -> HostResult<Vec<Record>> {
    records(
        &select_corrections!("WHERE task_id = ?1 ORDER BY round")?
            .bind(task)
            .select()
            .await
            .map_err(database_error)?,
    )
}

/// The rounds of each task in the JSON list `ids`, oldest first, in one query.
pub(crate) async fn of_tasks(ids: &str) -> store::Result<HashMap<i64, Vec<Record>>> {
    let rows = select_corrections!(
        "WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY task_id, round"
    )?
    .bind(ids)
    .select()
    .await?;
    let mut tasks = HashMap::<i64, Vec<Record>>::new();
    for row in &rows {
        tasks
            .entry(row.try_get(11)?)
            .or_default()
            .push(record(row)?);
    }
    Ok(tasks)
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

/// Earlier corrections had no fix-up row carrying the feedback.
pub(crate) async fn with_context(task: i64, source: &str, prompt: String) -> HostResult<String> {
    let Some(round) = source
        .strip_prefix("correction:")
        .and_then(|n| n.parse().ok())
    else {
        return Ok(prompt);
    };
    let record = by_round(task, round)
        .await?
        .ok_or_else(|| database_error(laravel::Error::msg("missing task correction record")))?;
    Ok(format!(
        "{prompt}\n\nReview the whole candidate for correction round {round} against {}.\n{}",
        record.prior_candidate_commit, record.feedback
    ))
}

pub(crate) async fn approved(
    task: i64,
    source: Option<&str>,
    commit: &Commit,
    approval: Option<&str>,
) -> HostResult<()> {
    store::sql(
        "UPDATE task_corrections SET candidate_commit = ?3, approval_id = ?4, approved_at = ?5
         WHERE task_id = ?1 AND 'correction:' || round = ?2",
    )?
    .bind(task)
    .bind(source)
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
    source: Option<&str>,
    reviewer: &Value,
) -> HostResult<()> {
    store::sql(
        "UPDATE task_corrections SET prior_reviewer = coalesce(prior_reviewer, ?3)
         WHERE task_id = ?1 AND 'correction:' || round = ?2",
    )?
    .bind(task)
    .bind(source)
    .bind(reviewer.to_string())
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// The correction history on `task:show`. It names each corrected head, never a current approval or a receipt.
pub(crate) fn history(records: &[Record], status: Option<TaskStatus>) -> Value {
    let last = records.last().map(|record| record.round);
    json!(
        records
            .iter()
            .map(|record| {
                let outcome = if record.approved_at.is_some() {
                    "approved"
                } else if status.is_some_and(TaskStatus::ended) || Some(record.round) != last {
                    "ended"
                } else {
                    "in_progress"
                };
                json!({
                    "round": record.round,
                    "request_id": record.request_id,
                    "head_sha": record.prior_candidate_commit,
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
    )
}

// ---- eligibility ----

fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal::conflict(code, message)
}

fn publication_started() -> Refusal {
    refusal(
        "tasks.publication_started",
        "The task's approval is not the idle head of its open pull request: a release, a feedback or conflict round or a publication exists, may exist or has not finished.",
    )
}

fn pull_request_not_open() -> Refusal {
    refusal(
        "tasks.pull_request_not_open",
        "The task has no open published pull request: it was never published, or GitHub shows it closed or merged.",
    )
}

fn head_moved() -> Refusal {
    refusal(
        "tasks.head_moved",
        "head_sha is not the head of the task's open pull request. Read the task again.",
    )
}

fn github_unavailable() -> Refusal {
    Refusal::new(
        503,
        "tasks.github_unavailable",
        "GitHub could not confirm the pull request or take it out of the merge queue. Nothing changed; retry with the same request_id.",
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

/// The published head a request acts on.
pub(crate) struct Eligible {
    /// The approved commit, which the open pull request carries.
    pub head_sha: Commit,
    /// The deprecated identifier of the held approval, for reads only.
    pub approval_id: Option<String>,
    /// The open pull request's number: only a published approval takes a round.
    published: u64,
}

/// Checks everything but the live pull request and the caller's head.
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
            "Request changes on a task that is waiting for review with an approved candidate. A manual task takes changes only once its caller published it.",
        )
    };
    if tasks::status_of(task)? != TaskStatus::WaitingForReview
        || workflow::interactive_editing(task.id).await?
    {
        return Err(not_correctable());
    }
    let approval = workflow::held_approval(task.id)
        .await?
        .ok_or_else(not_correctable)?;
    // Only a verified approving receipt for the held commit makes it an approval.
    if !workflow::approved_review(task.id)
        .await
        .ok()
        .flatten()
        .is_some_and(|review| review.commit == approval.commit)
    {
        return Err(not_correctable());
    }
    // A merged pull request, or a task with no recorded one, has no open pull request to revise.
    let merged = task.merged_at.is_some()
        || task.attention.as_ref().map(|attention| attention.reason)
            == Some(AttentionReason::PullRequestMerged);
    let recorded = publish::pull_request(task.id).await?;
    let Some(recorded) = recorded.filter(|_| !merged) else {
        return Err(pull_request_not_open());
    };
    // Only the open pull request's own head takes a round, as trusted GitHub feedback does, and only while no
    // publication, conflict round or attention holds the task. An approval whose publication has not finished waits.
    if !publish::started(task.id).await?
        || crate::pulls::blocked(task)
        || recorded.commit != approval.commit
        || !workflow::conflict_view(task.id)
            .await?
            .is_some_and(|view| view.round.is_none() && !view.publishing)
        || feedback::pending(task.id).await?
    {
        return Err(publication_started());
    }
    if !own_copy(host, task).await? {
        return Err(refusal(
            "tasks.instance_unavailable",
            "The task has no active restricted copy of its own.",
        ));
    }
    Ok(Eligible {
        head_sha: approval.commit,
        approval_id: approval.approval_id,
        published: recorded.number,
    })
}

/// The published head a read offers `request_changes` for, after the same stored checks as the command. The read never
/// asks GitHub.
pub(crate) async fn offer(host: &dyn Host, task: &Row) -> Option<Eligible> {
    eligible(host, task).await.ok()
}

pub(crate) fn summary_offer(
    data: &store::summary::Summary,
    observed: &crate::wake::Observed,
) -> Option<Eligible> {
    // summary_state verified the idle approval against this publication. observe
    // already matched the reserved ID, name, project, node and restricted copy.
    let approval = data.approval.as_ref()?;
    let pull = data.card.pull.as_ref()?;
    (observed.facts.as_ref()?.status == "active").then(|| Eligible {
        head_sha: approval.commit.clone(),
        approval_id: approval.approval_id.clone(),
        published: pull.number,
    })
}

// ---- the command ----

/// The stored answer to a repeated `request_id`, whatever happened to the task since: the same `head_sha` and
/// `feedback` get the original Operation back, even after the pull request advanced.
async fn replay(
    host: &dyn Host,
    task: i64,
    input: &Input,
) -> HostResult<Option<axum::response::Response>> {
    let Some(record) = by_request(task, input.request_id).await? else {
        return Ok(None);
    };
    if record.feedback_sha256 != sha256(&input.feedback)
        || record.prior_candidate_commit != input.head_sha.as_str()
    {
        return Err(refusal(
            "tasks.idempotency_conflict",
            "This request_id was already used with a different feedback or head_sha.",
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

/// Admits a round on the open pull request's head `input.head_sha`. Callers authorize first.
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
        head_sha: prior,
        published,
        ..
    } = eligible(&*host, &task).await?;
    if prior != input.head_sha {
        return Err(head_moved());
    }
    // As trusted GitHub feedback: only a pull request still open on that head takes the round, and it leaves GitHub's
    // merge queue before anything is recorded, so a refusal or a failed withdrawal can be retried as it was.
    let live = crate::conflict::read(task.project_id, published)
        .await
        .map_err(|error| {
            if error.code == "extension.disabled" || error.status == 500 {
                error
            } else if error.status >= 500 {
                github_unavailable()
            } else {
                pull_request_not_open()
            }
        })?;
    if live.number != published || !live.open || live.draft {
        return Err(pull_request_not_open());
    }
    if live.head != input.head_sha {
        return Err(head_moved());
    }
    if live.queued {
        crate::conflict::withdraw(task.project_id, published)
            .await
            .map_err(|_| github_unavailable())?;
    }
    let round = next_round(id).await?;
    let feedback_sha256 = sha256(&input.feedback);
    let output = Output {
        task_id: id,
        request_id: input.request_id,
        round,
        head_sha: prior.clone(),
        prior_candidate_commit: prior.clone(),
        feedback_sha256: feedback_sha256.clone(),
        replayed: false,
    };
    let admit: orbit_extension::AdmitOperation = Box::new(move |operation: Uuid| {
        Box::pin(async move {
            let context = context_text(round, &prior, &input.feedback);
            tasks::transaction(async {
                // The head is the round's prior candidate; a round names no approval.
                store::sql(
                    "INSERT INTO task_corrections (task_id, round, request_id, review_approval_id, feedback,
                         feedback_sha256, prior_candidate_commit, operation_id, created_at)
                     VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8)",
                )?
                .bind(id)
                .bind(i64::from(round))
                .bind(input.request_id.to_string())
                .bind(&input.feedback)
                .bind(&feedback_sha256)
                .bind(prior.as_str())
                .bind(operation.to_string())
                .bind(store::ts(Utc::now()))
                .statement()
                .await
                .map_err(database_error)?;
                // Revokes the approval in the same transaction: the new workflow holds no approval.
                workflow::begin_fixup(id, &format!("correction:{round}"), &context)
                    .await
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
            let dispatched = workflow::dispatch_feedback(&*worker, id).await;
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
    use laravel::Application;

    use super::*;

    const HEAD: &str = "c111111111111111111111111111111111111111";

    #[test]
    fn the_body_needs_a_head_bounded_feedback_and_a_request_id() {
        let id = Uuid::new_v4();
        let parsed = Input::parse(
            json!({"head_sha": HEAD, "feedback": " Fix it ", "request_id": id})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            (
                parsed.head_sha.as_str(),
                parsed.feedback.as_str(),
                parsed.request_id
            ),
            (HEAD, " Fix it ", id)
        );
        // The deprecated approval identifier is tolerated and ignored next to a head.
        let tolerated = Input::parse(
            json!({"head_sha": HEAD, "review_approval_id": "a1", "feedback": "x", "request_id": id})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(tolerated.head_sha.as_str(), HEAD);
        for body in [
            json!({"head_sha": HEAD, "feedback": " \n", "request_id": id}),
            json!({"head_sha": "c111", "feedback": "x", "request_id": id}),
            json!({"head_sha": 7, "feedback": "x", "request_id": id}),
            json!({"head_sha": HEAD, "feedback": "x".repeat(16_001), "request_id": id}),
            json!({"head_sha": HEAD, "feedback": "x", "request_id": Uuid::nil()}),
            json!({"head_sha": HEAD, "feedback": "x", "request_id": "nope"}),
            json!({"head_sha": HEAD, "feedback": "x", "request_id": id, "merge": true}),
            json!({"head_sha": HEAD, "review_approval_id": 1, "feedback": "x", "request_id": id}),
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

    /// The hosted Tasks panel's legacy body names only an approval: it is refused before anything is read.
    #[test]
    fn a_legacy_body_without_a_head_is_refused() {
        let id = Uuid::new_v4();
        for body in [
            json!({"request_id": id, "review_approval_id": "a1", "feedback": "Fix it"}),
            json!({"request_id": id, "review_approval_id": "a1", "feedback": "Fix it", "head_sha": null}),
            json!({}),
        ] {
            let refused = Input::parse(body.to_string().as_bytes()).unwrap_err();
            assert_eq!(
                (refused.status, refused.code),
                (422, "tasks.head_sha_required"),
                "{body}"
            );
        }
    }

    async fn insert_task() -> i64 {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        store::insert(
            &store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "t",
                brief: "b",
                status: "waiting_for_review",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
    }

    /// The forward migration keeps every recorded round byte for byte and both keys, and a round that names only its
    /// head inserts with no approval.
    #[laravel::test(app = crate::tests::app)]
    async fn the_nullable_approval_migration_keeps_every_round_and_both_keys(_app: Application) {
        let database = laravel::db::default_connection().unwrap();
        let task = insert_task().await;
        // The table as the earlier chain left it, with two historical rounds.
        for statement in [
            "DROP TABLE task_corrections",
            "CREATE TABLE task_corrections (
                id                     INTEGER PRIMARY KEY,
                task_id                INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
                round                  INTEGER NOT NULL,
                request_id             TEXT NOT NULL,
                review_approval_id     TEXT NOT NULL,
                feedback               TEXT NOT NULL,
                feedback_sha256        TEXT NOT NULL,
                prior_candidate_commit TEXT NOT NULL,
                operation_id           TEXT NOT NULL,
                prior_reviewer         TEXT,
                candidate_commit       TEXT,
                approval_id            TEXT,
                approved_at            TEXT,
                created_at             TEXT NOT NULL,
                UNIQUE (task_id, request_id),
                UNIQUE (task_id, round)
            )",
        ] {
            database.query(statement).statement().await.unwrap();
        }
        let insert = "INSERT INTO task_corrections (id, task_id, round, request_id, review_approval_id, feedback,
                 feedback_sha256, prior_candidate_commit, operation_id, prior_reviewer, candidate_commit, approval_id,
                 approved_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'f', 'h', 'c1', 'op', ?6, ?7, ?8, ?9, '2026-12-15 00:00:00+00:00')";
        for (id, round, request, approval, reviewer, candidate, new_approval, approved) in [
            (
                5,
                1,
                "r1",
                "a1",
                Some("{}"),
                Some("c2"),
                Some("a2"),
                Some("2026-12-15 01:00:00+00:00"),
            ),
            (9, 2, "r2", "a2", None, None, None, None),
        ] {
            store::sql(insert)
                .unwrap()
                .bind(id)
                .bind(task)
                .bind(round)
                .bind(request)
                .bind(approval)
                .bind(reviewer)
                .bind(candidate)
                .bind(new_approval)
                .bind(approved)
                .statement()
                .await
                .unwrap();
        }
        let dump = "SELECT json_group_array(json_array(id, task_id, round, request_id, review_approval_id, feedback,
                 feedback_sha256, prior_candidate_commit, operation_id, prior_reviewer, candidate_commit, approval_id,
                 approved_at, created_at)) FROM (SELECT * FROM task_corrections ORDER BY id)";
        let before: String = store::sql(dump).unwrap().scalar().await.unwrap().unwrap();

        for statement in crate::correction_approval_migration::STATEMENTS {
            database.query(statement).statement().await.unwrap();
        }

        let after: String = store::sql(dump).unwrap().scalar().await.unwrap().unwrap();
        assert_eq!(after, before);
        store::sql(
            "INSERT INTO task_corrections (task_id, round, request_id, review_approval_id, feedback, feedback_sha256,
                 prior_candidate_commit, operation_id, created_at)
             VALUES (?1, 3, 'r3', NULL, 'f', 'h', 'c3', 'op', '2026-12-20 00:00:00+00:00')",
        )
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
        let rounds = all(task).await.unwrap();
        assert_eq!(rounds.len(), 3);
        assert_eq!(rounds[0].review_approval_id.as_deref(), Some("a1"));
        assert_eq!(rounds[2].review_approval_id, None);
        for duplicate in [
            "INSERT INTO task_corrections (task_id, round, request_id, feedback, feedback_sha256, prior_candidate_commit,
                 operation_id, created_at) VALUES (?1, 4, 'r1', 'f', 'h', 'c', 'op', 'now')",
            "INSERT INTO task_corrections (task_id, round, request_id, feedback, feedback_sha256, prior_candidate_commit,
                 operation_id, created_at) VALUES (?1, 1, 'r4', 'f', 'h', 'c', 'op', 'now')",
        ] {
            assert!(
                store::sql(duplicate).unwrap().bind(task).statement().await.is_err(),
                "{duplicate}"
            );
        }
    }
}
