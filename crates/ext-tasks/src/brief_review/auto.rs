//! The automatic read-only brief review of requested Backlog starts.
//!
//! A Backlog Save and start records `start_requested_at` and leaves the task in `backlog`
//! (`crate::brief::draft::start`). This worker reviews such a task's current brief version before anything else
//! happens to it: it sends the immutable version snapshot alone to the reviewer role's model
//! ([`roles::effective`]) through the Gateway's read-only [`BriefReviewer`], with no tools and no write capability. It
//! provisions no task instance, takes no node capacity slot and starts no Operation.
//!
//! - **Triggers.** Every commit that records a brief version or a verdict, a Save and start, and a change of the
//!   reviewer role's model trigger a check of the task after commit ([`trigger_after_commit`]); the Gateway's start
//!   checks every requested Backlog task ([`recover`]). A check of a task that is not a requested Backlog start does
//!   nothing.
//! - **One run per version.** A run is claimed in `task_brief_review_runs` per `(task_id, version)`, so duplicate
//!   triggers ask the model at most once. A run a previous Gateway process left `running` is taken over; an
//!   `unsupported` one is claimed again, as it made no model call.
//! - **Verdicts.** The model's answer must be one JSON object with `verdict` and, with `changes_requested`, `findings`.
//!   It passes the same rules as a `task:brief-review` submission ([`VerdictSubmission`]). Before it is stored, the task
//!   must still be in `backlog` with its start requested, the version must still be current, and no other verdict may
//!   have landed on it; otherwise the run is `stale` and stores nothing.
//! - **Held in Backlog.** `changes_requested` is a verdict: the task stays in `backlog`, and its version is not reviewed
//!   again; the next brief version is. A failed, timed out or malformed answer stores no verdict: the run is `failed`,
//!   the task stays in `backlog`, and only a new brief version or a `task:brief-review` verdict moves it on. A selection
//!   the Gateway cannot serve is `unsupported` and also stays in `backlog`.
//! - **Promotion.** An approved current version moves the task to `todo` through `task:update`'s own path
//!   ([`crate::tasks::promote_requested`]): the todo brief contract, then [`crate::lifecycle::enter_todo`], which queues
//!   the start. A requested start whose current version is already approved, by this worker before a restart or by a
//!   `task:brief-review` verdict, is promoted without asking the model.
//!
//! Without a registered [`BriefReviewer`] the worker does nothing.

use std::sync::{Arc, LazyLock};

use chrono::Utc;
use futures::future::BoxFuture;
use orbit_ext_ai_router::{BriefReviewFailure, BriefReviewRequest, BriefReviewer};
use orbit_extension::{Host, HostResult, Refusal};
use serde_json::{Value, json};

use super::{BriefVerdict, VerdictSubmission};
use crate::{
    model::TaskStatus,
    roles,
    store::{self, sql, ts},
    tasks,
    workflow::Role,
};

/// The application's spawned review checks that have not finished.
pub(crate) struct Reviews {
    spawned: tokio::sync::watch::Sender<usize>,
}

impl Default for Reviews {
    fn default() -> Self {
        Self {
            spawned: tokio::sync::watch::Sender::new(0),
        }
    }
}

static FALLBACK: LazyLock<Arc<Reviews>> = LazyLock::new(Arc::default);

/// This Gateway process, as the owner of the runs it claims.
static OWNER: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

async fn reviews() -> Arc<Reviews> {
    laravel::resolve::<Reviews>()
        .await
        .map_or_else(|_| Arc::clone(&FALLBACK), Into::into)
}

/// A spawned check, counted until it ends.
struct Spawned(Arc<Reviews>);

impl Spawned {
    fn enter(reviews: &Arc<Reviews>) -> Self {
        reviews.spawned.send_modify(|spawned| *spawned += 1);
        Self(Arc::clone(reviews))
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        self.0.spawned.send_modify(|spawned| *spawned -= 1);
    }
}

/// Checks `task` once the caller's transaction commits.
pub(crate) async fn trigger_after_commit(task: i64) -> Result<(), Refusal> {
    laravel::db::after_commit(move || async move {
        spawn(task).await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

/// The Gateway's start: checks every requested Backlog start, so one a restart cut off is reviewed or promoted.
pub(crate) async fn recover() -> HostResult<()> {
    for task in store::requested_backlog().await? {
        spawn(task).await;
    }
    Ok(())
}

async fn spawn(task: i64) {
    // Counted before the spawn, so a settle that follows always sees the check.
    let spawned = Spawned::enter(&reviews().await);
    laravel::task::spawn(async move {
        let _spawned = spawned;
        if let Err(error) = check(task).await {
            tracing::warn!(
                task,
                code = error.code,
                "the automatic brief review did not finish"
            );
        }
    });
}

/// Waits until every check spawned so far has ended.
#[cfg(test)]
pub(crate) async fn settled() {
    let reviews = reviews().await;
    let _ = reviews
        .spawned
        .subscribe()
        .wait_for(|spawned| *spawned == 0)
        .await;
}

/// What a check found under its claim.
enum Next {
    /// Nothing to do: not a requested Backlog start, a verdict that holds it, or a run already claimed.
    Hold,
    /// The current version is approved: move the task to `todo`.
    Promote,
    /// This check claimed the review of `version`.
    Review {
        version: i64,
        request: BriefReviewRequest,
    },
}

/// Boxed, so the review that promotes a task (and so records its brief) has a nameable future.
fn check(task: i64) -> BoxFuture<'static, HostResult<()>> {
    Box::pin(check_task(task))
}

async fn check_task(task: i64) -> HostResult<()> {
    let Ok(reviewer) = laravel::resolve::<dyn BriefReviewer>().await else {
        return Ok(());
    };
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    let (version, mut request) = match tasks::transaction(claim(task)).await? {
        Next::Hold => return Ok(()),
        Next::Promote => return promote(task).await,
        Next::Review { version, request } => (version, request),
    };
    // Only the owner of the claim reads the live catalog. Record the exact
    // release that will be asked, leaving a failed lookup eligible for retry.
    let answer = match roles::concrete_model(&*host, &request.provider, &request.model).await {
        Ok(model) => {
            if model != request.model {
                sql("UPDATE task_brief_review_runs SET model = ?3
                     WHERE task_id = ?1 AND version = ?2 AND owner = ?4 AND state = 'running'")?
                .bind(task)
                .bind(version)
                .bind(&model)
                .bind(OWNER.as_str())
                .statement()
                .await
                .map_err(store::Error::from)?;
                request.model = model;
            }
            reviewer.review(&*host, &request).await
        }
        Err(error) => Err(BriefReviewFailure::Unsupported(error.message)),
    };
    let submission = match answer {
        Ok(text) => verdict(&text, version, &request).map_err(Failure::Malformed),
        Err(failure) => Err(Failure::Model(failure)),
    };
    let submission = match submission {
        Ok(submission) => submission,
        Err(failure) => {
            let state = match &failure {
                Failure::Model(BriefReviewFailure::Unsupported(_)) => "unsupported",
                _ => "failed",
            };
            tracing::warn!(
                task,
                version,
                code = failure.code(),
                "the automatic brief review stored no verdict; the start stays in backlog"
            );
            return tasks::transaction(async {
                finish(
                    task,
                    version,
                    state,
                    Some(failure.code()),
                    Some(&failure.message()),
                )
                .await?;
                tasks::publish(tasks::UPDATED, task).await
            })
            .await;
        }
    };
    let approved = tasks::transaction(record(task, submission)).await?;
    if approved {
        promote(task).await?;
    }
    Ok(())
}

/// Reads the task and claims the review of its current version, in one transaction.
async fn claim(task: i64) -> HostResult<Next> {
    let Some(version) = requested_version(task).await? else {
        return Ok(Next::Hold);
    };
    let state = super::state(task).await?;
    match state.verdict.as_ref().map(|v| v.verdict) {
        Some(BriefVerdict::Approved) => return Ok(Next::Promote),
        // A verdict on this version holds it: it is never reviewed again.
        Some(BriefVerdict::ChangesRequested) => return Ok(Next::Hold),
        None => {}
    }
    let row = tasks::find(task).await?;
    let (selection, _) = roles::effective(task, row.project_id, Role::Reviewer).await?;
    let now = ts(Utc::now());
    let claimed = sql(
        "INSERT INTO task_brief_review_runs
             (task_id, version, state, owner, provider, model, created_at, updated_at)
         VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT (task_id, version) DO UPDATE SET
             state = 'running', owner = excluded.owner, provider = excluded.provider, model = excluded.model,
             code = NULL, message = NULL, updated_at = excluded.updated_at
         WHERE state = 'unsupported' OR (state = 'running' AND owner != excluded.owner)
         RETURNING task_id",
    )?
    .bind(task)
    .bind(version)
    .bind(OWNER.as_str())
    .bind(&selection.provider)
    .bind(&selection.model)
    .bind(now)
    .select_one()
    .await
    .map_err(store::Error::from)?
    .is_some();
    if !claimed {
        return Ok(Next::Hold);
    }
    let snapshot: String =
        sql("SELECT snapshot FROM task_brief_versions WHERE task_id = ?1 AND version = ?2")?
            .bind(task)
            .bind(version)
            .scalar()
            .await
            .map_err(store::Error::from)?
            .ok_or_else(|| {
                crate::database_error(laravel::Error::msg(format!(
                    "brief version {version} of task {task} has no snapshot"
                )))
            })?;
    Ok(Next::Review {
        version,
        request: BriefReviewRequest {
            provider: selection.provider,
            model: selection.model,
            effort: selection.effort,
            snapshot,
        },
    })
}

/// The current brief version of a top-level `backlog` task whose start is requested and has no Instance.
async fn requested_version(task: i64) -> HostResult<Option<i64>> {
    let Some(row) = store::get(task).await? else {
        return Ok(None);
    };
    if row.parent_id.is_some() || tasks::status_of(&row)? != TaskStatus::Backlog {
        return Ok(None);
    }
    let requested = store::task_instance(task)
        .await?
        .is_some_and(|binding| binding.requested && binding.instance_id.is_none());
    if !requested {
        return Ok(None);
    }
    Ok(super::current(task).await?)
}

/// Stores a valid verdict when nothing changed since the claim; answers whether it approved the current version.
async fn record(task: i64, submission: VerdictSubmission) -> HostResult<bool> {
    let version = submission.version;
    let current = requested_version(task).await?;
    let intervening = super::state(task).await?.verdict.is_some();
    if current != Some(version) || intervening {
        let code = if current.is_none() {
            "start_withdrawn"
        } else if current != Some(version) {
            "brief_changed"
        } else {
            "verdict_exists"
        };
        finish(task, version, "stale", Some(code), None).await?;
        return Ok(false);
    }
    let approved = submission.verdict == BriefVerdict::Approved;
    if !super::insert(
        task,
        version,
        submission.verdict,
        &submission.reviewer,
        submission.findings.as_deref(),
        Utc::now(),
    )
    .await?
    {
        finish(task, version, "stale", Some("brief_changed"), None).await?;
        return Ok(false);
    }
    finish(task, version, "reviewed", None, None).await?;
    tasks::publish(tasks::UPDATED, task).await?;
    Ok(approved)
}

async fn finish(
    task: i64,
    version: i64,
    state: &str,
    code: Option<&str>,
    message: Option<&str>,
) -> HostResult<()> {
    sql(
        "UPDATE task_brief_review_runs SET state = ?3, code = ?4, message = ?5, updated_at = ?6
         WHERE task_id = ?1 AND version = ?2",
    )?
    .bind(task)
    .bind(version)
    .bind(state)
    .bind(code)
    .bind(message)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(store::Error::from)?;
    Ok(())
}

/// Moves a requested Backlog start with an approved current version to `todo`. A refusal, such as a todo contract the
/// brief does not meet, rolls the move back, keeps the task in `backlog` and is noted on the version's run.
async fn promote(task: i64) -> HostResult<()> {
    let Err(refusal) = tasks::transaction(async {
        if requested_version(task).await?.is_some() && super::state(task).await?.approved() {
            tasks::promote_requested(task).await?;
        }
        Ok(())
    })
    .await
    else {
        return Ok(());
    };
    tracing::warn!(
        task,
        code = refusal.code,
        "an approved requested start could not move to todo; it stays in backlog"
    );
    tasks::transaction(async {
        sql("UPDATE task_brief_review_runs SET code = ?2, message = ?3, updated_at = ?4
             WHERE task_id = ?1 AND version = (SELECT max(version) FROM task_brief_versions WHERE task_id = ?1)")?
        .bind(task)
        .bind(refusal.code)
        .bind(&refusal.message)
        .bind(ts(Utc::now()))
        .statement()
        .await
        .map_err(store::Error::from)?;
        Ok(())
    })
    .await
}

/// Why a review stored no verdict.
enum Failure {
    Model(BriefReviewFailure),
    Malformed(String),
}

impl Failure {
    fn code(&self) -> &'static str {
        match self {
            Self::Model(failure) => failure.code(),
            Self::Malformed(_) => "malformed_verdict",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Model(failure) => failure.message(),
            Self::Malformed(message) => message.clone(),
        }
    }
}

/// The reviewer name a verdict is stored under: never a `system:` reviewer.
fn reviewer_name(request: &BriefReviewRequest) -> String {
    format!("brief-reviewer:{}/{}", request.provider, request.model)
        .chars()
        .take(super::REVIEWER_MAX)
        .collect()
}

/// Reads the model's answer as a verdict on `version` under `task:brief-review`'s rules. One JSON object with
/// `verdict` and optional `findings`, optionally in a single Markdown code fence; anything else is malformed.
fn verdict(
    text: &str,
    version: i64,
    request: &BriefReviewRequest,
) -> Result<VerdictSubmission, String> {
    let text = text.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|inner| inner.strip_suffix("```"))
        .map_or(text, str::trim);
    let Ok(Value::Object(mut answer)) = serde_json::from_str::<Value>(text) else {
        return Err("The reviewer did not answer one JSON object.".to_owned());
    };
    if let Some(key) = answer
        .keys()
        .find(|k| !matches!(k.as_str(), "verdict" | "findings"))
    {
        return Err(format!("The reviewer answered an unknown field {key:?}."));
    }
    answer.insert("version".into(), json!(version));
    answer.insert("reviewer".into(), json!(reviewer_name(request)));
    VerdictSubmission::parse(&Value::Object(answer))
        .and_then(VerdictSubmission::normalized)
        .map_err(|refusal| format!("The reviewer's verdict is invalid: {}", refusal.message))
}

#[cfg(test)]
mod tests;
