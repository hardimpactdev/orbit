//! The runs of `workflow` Project schedules, from the claim to the end. The Hub queues a run
//! ([`orbit_hub_schedules::scheduler`]) and waits for whoever runs the workflow, which it never calls:
//!
//! 1. `instance:create` with a `schedule_run_id` claims the queued run and gives it a restricted Instance of its own
//!    ([`create`]). The name is on the run before the Instance is made, so a Hub that stops in between finds it again.
//! 2. `schedule-run:complete` (`POST /schedule-runs/{run}/complete`) says how the workflow ended. The Hub destroys the
//!    Instance, and only then ends the run.
//! 3. `schedule-run:publish` (`POST /schedule-runs/{run}/publish`) ends a run whose workflow changed something: the Hub
//!    itself brings the commit of the Instance onto the run's branch and its one pull request ([`publish`]). The run
//!    records all of that before anything is pushed, and only then the Hub destroys the Instance.
//! 4. `schedule-run:repair` (`POST /schedule-runs/{run}/repair`) gives a run whose change fails the Project's checks to one
//!    task that repairs it in the same Instance ([`repair`]). The task owns the Instance from then on, and its end ends the
//!    run.
//! 5. [`run`] cleans up a run past its deadline, ends the runs nobody claimed, and goes on with every publication that is
//!    owed a try, whether its caller is still there or not.
//!
//! Each step out of `queued` or `running` is one conditional update ([`crate::db::schedules::workflow`]). The run's lock
//! keeps a cleanup from judging that a run has no Instance while one is being made, and two tries of one publication
//! apart.

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_extension::task_groups::TaskGroups;
use orbit_hub_projects::github::git_push::grouped;
use orbit_hub_schedules::scheduler::{TICK, check_workflow};
use orbit_proto::{
    action,
    instance_check::Commit,
    instance_publish::{CHECKOUT_DIRTY, CleanCheckout, HEAD_DRIFT, TaskCheckout, VerifyCheckout},
    rpc::{Call, CancelOrder, CancelOrderReply},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{clone_restricted, destroy_instance, rules::Errors};
use crate::{
    AppState,
    api::{ApiError, ApiResult, data, transaction},
    db::{
        self,
        instances::{self as idb, Instance},
        projects::Project,
        schedules::{
            self as sdb, ProjectScheduleRun, ProjectScheduleSpec, WorkflowRun,
            workflow::{self as wdb, Cleanup, Outcome, Phase, PublishState, Published},
        },
    },
    locks::{Key, ResourceKind},
    operations::{self, instances as ops, kinds::INSTANCE_EXEC},
    redact,
};

pub(super) mod repair;

/// The longest pause between two tries to destroy a run's Instance.
const RETRY_MAX: Duration = Duration::from_secs(600);
/// How long one try waits for a command or a create to stop.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// How long one try waits for `instance.destroy`. A longer one goes on, and the next try waits for it again.
const DESTROY_WAIT: Duration = Duration::from_secs(300);
/// The most bytes of a `summary` or an `error`. A run keeps [`sdb::RUN_TEXT_MAX`] characters.
const TEXT_MAX: usize = 4096;

/// How many tries a publication has. Their pauses add up to about half an hour.
const PUBLISH_ATTEMPTS: i64 = 8;
/// The pause after the first failed try of a publication. It doubles up to [`RETRY_MAX`].
const PUBLISH_RETRY: Duration = Duration::from_secs(30);
/// The most characters of a pull request's title, as GitHub takes it.
const PR_TITLE_MAX: usize = 256;
/// The most bytes of a pull request's body. GitHub takes twice as many characters, which leaves room for redaction.
const PR_BODY_MAX: usize = 32 * 1024;

/// What the name of every run's Instance starts with. No other restricted Instance may have it.
pub(super) const NAME_PREFIX: &str = "sched-";

fn lock(run: &str) -> Key {
    Key::new(ResourceKind::ScheduleRun, run)
}

fn claimed() -> ApiError {
    ApiError::conflict(
        "workflow.run_claimed",
        "The run is claimed already and has its own Instance.",
    )
}

fn unclaimed() -> ApiError {
    ApiError::conflict(
        "workflow.run_unclaimed",
        "The run has no Instance yet. Claim it first.",
    )
}

fn ended() -> ApiError {
    ApiError::conflict("workflow.run_ended", "The run has ended.")
}

fn run_owned() -> ApiError {
    ApiError::conflict(
        "workflow.run_owned",
        "The run is being published, or a task has taken it over.",
    )
}

// ---- claim ----

/// How long the workflow of run `id` may take, when the run still waits at `now` and `project` may have it.
async fn claimable(project: &Project, id: &str, now: DateTime<Utc>) -> ApiResult<TimeDelta> {
    // One answer for every run that is not this Project's to claim, so it tells nothing about the others.
    let unknown = || {
        ApiError::validation(
            "schedule_run_id",
            "names no run of a workflow of this Project",
        )
    };
    let run = sdb::get_project_schedule_run(id)
        .await?
        .ok_or_else(unknown)?;
    let workflow = run.workflow.ok_or_else(unknown)?;
    let definition = sdb::project_schedule_by_id(&run.project_schedule_id)
        .await?
        .filter(|definition| definition.project_id == project.id)
        .ok_or_else(unknown)?;
    let ProjectScheduleSpec::Workflow {
        timeout_seconds, ..
    } = definition.spec
    else {
        return Err(unknown());
    };
    let expired = match workflow.lifecycle_phase {
        Phase::Queued => workflow.queue_expires_at.is_none_or(|at| at <= now),
        Phase::Terminal => run.error_code.as_deref() == Some(wdb::QUEUE_TIMEOUT),
        _ => return Err(claimed()),
    };
    if expired {
        return Err(ApiError::conflict(
            wdb::QUEUE_TIMEOUT,
            "The run waited too long for its workflow.",
        ));
    }
    if workflow.lifecycle_phase == Phase::Terminal {
        return Err(ended());
    }
    check_workflow(project.id, workflow.publish_branch.as_deref()).await?;
    Ok(TimeDelta::seconds(timeout_seconds))
}

/// Claims queued run `id` of `project` and starts the create of its restricted Instance. A fleet that cannot place the
/// Instance now refuses before the claim, so the run can be claimed again until it expires.
pub(super) async fn create(
    state: &AppState,
    project: &Project,
    id: &str,
) -> ApiResult<(i64, db::Operation)> {
    // Held until the run names its Instance, or has none. A caller that hangs up lets it go, and `tick` cleans up.
    let _lock = state.locks.try_claim([lock(id)]).map_err(|_| claimed())?;
    let name = format!(
        "{NAME_PREFIX}{id}-{:08x}",
        uuid::Uuid::new_v4().as_fields().0
    );
    claimable(project, id, Utc::now()).await?;
    super::check_linux_task_placement(state, project.id, &name, None).await?;
    transaction(async || {
        let now = Utc::now();
        let timeout = claimable(project, id, now).await?;
        if !wdb::claim(id, &name, now, now + timeout).await? {
            return Err(claimed());
        }
        Ok(())
    })
    .await?;
    let clone = orbit_extension::RestrictedClone {
        project: project.id,
        name,
        // No credential and no program of a workflow goes into the Instance.
        files: Vec::new(),
        runner: None,
        preview: false,
        elsewhere: None,
    };
    match clone_restricted(state, idb::RestrictedGuestOwner::ScheduleRun, clone).await {
        Ok((instance, operation)) => {
            wdb::bind_instance(id, instance).await?;
            Ok((instance, operation))
        }
        Err(refused) => {
            let why = Cleanup::Refused {
                code: refused.code,
                error: &refused.message,
            };
            wdb::begin_cleanup(id, why, Utc::now()).await?;
            // An Instance under the name that is not the run's stays. What fails here is tried again by `tick`.
            if let Err(error) = clean_now(state, id).await {
                tracing::warn!(
                    code = error.code,
                    run = id,
                    "could not end a refused workflow run"
                );
            }
            Err(refused)
        }
    }
}

// ---- complete ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CompleteBody {
    outcome: Option<Value>,
    summary: Option<Value>,
    error: Option<Value>,
}

/// The outcome of `body`. No refusal repeats what the body holds.
fn completion(body: &CompleteBody) -> ApiResult<Cleanup<'_>> {
    let mut e = Errors::default();
    let outcome = match e.required_str("outcome", &body.outcome) {
        Some("noop") => Some(Outcome::Noop),
        Some("ineligible") => Some(Outcome::Ineligible),
        Some("upgrade_failed") => Some(Outcome::UpgradeFailed),
        Some("cancelled") => Some(Outcome::Cancelled),
        Some(_) => {
            e.add(
                "outcome",
                "must be noop, ineligible, upgrade_failed or cancelled",
            );
            None
        }
        None => None,
    };
    let summary = e.optional_str("summary", &body.summary);
    let error = e.optional_str("error", &body.error);
    for (field, text) in [("summary", summary), ("error", error)] {
        if text.is_some_and(|text| text.len() > TEXT_MAX) {
            e.add(field, "must have at most 4096 bytes");
        }
    }
    if error.is_some() && outcome.is_some_and(|outcome| outcome.error_code().is_none()) {
        e.add("error", "is only for upgrade_failed and cancelled");
    }
    e.finish()?;
    Ok(Cleanup::Completed {
        outcome: outcome.expect("validated"),
        summary,
        error,
    })
}

async fn find(id: &str) -> ApiResult<(ProjectScheduleRun, WorkflowRun)> {
    let run = sdb::get_project_schedule_run(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("schedule run {id} not found")))?;
    let workflow = run.workflow.clone().ok_or_else(|| {
        ApiError::conflict(
            "workflow.run_required",
            "Only the run of a workflow is completed, published or repaired by request.",
        )
    })?;
    Ok((run, workflow))
}

/// Ends a run as its workflow says. Answers the run, which is `cleaning_up` until its Instance is gone. The same outcome
/// again answers the run as it is now. A request after the run's deadline changes nothing: the deadline ends the run.
pub(super) async fn complete(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<CompleteBody>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    let why = completion(&body)?;
    let Cleanup::Completed { outcome, .. } = why else {
        unreachable!("a completion has an outcome");
    };
    let now = Utc::now();
    // On its own, so that the refusal below does not take it back.
    if db::transaction(async |_| wdb::enforce_deadline(&id, now).await).await? {
        clean(&state, &id);
    }
    let (run, phase) = transaction(async || {
        let (_, workflow) = find(&id).await?;
        if wdb::begin_cleanup(&id, why, now).await? {
            // Nobody claimed it, so there is nothing to clean up.
            if workflow.instance_name.is_none() {
                wdb::finish(&id, now).await?;
            }
        } else {
            match workflow.lifecycle_phase {
                Phase::CleaningUp | Phase::Terminal if workflow.outcome == Some(outcome) => {}
                Phase::CleaningUp | Phase::Terminal => return Err(ended()),
                _ => return Err(run_owned()),
            }
        }
        let (run, workflow) = find(&id).await?;
        Ok((run, workflow.lifecycle_phase))
    })
    .await?;
    if phase == Phase::CleaningUp {
        clean(&state, &id);
    }
    Ok(data(run))
}

// ---- publish ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublishBody {
    head_commit: Option<Value>,
    pr_title: Option<Value>,
    pr_body: Option<Value>,
}

/// What a request wants published. The texts are as the caller sent them.
struct Requested {
    head: Commit,
    title: String,
    body: String,
}

/// The request of `body`. No refusal repeats what the body holds.
fn requested(body: &PublishBody) -> ApiResult<Requested> {
    let mut e = Errors::default();
    let head = e
        .required_str("head_commit", &body.head_commit)
        .and_then(|text| {
            let commit = Commit::parse(text);
            if commit.is_none() {
                e.add("head_commit", "must be a full Git commit SHA");
            }
            commit
        });
    let title = e.required_str("pr_title", &body.pr_title).map(str::trim);
    if title.is_some_and(|title| {
        title.is_empty()
            || title.chars().count() > PR_TITLE_MAX
            || title.chars().any(char::is_control)
    }) {
        e.add("pr_title", "must be one line of 1 to 256 characters");
    }
    let text = e.required_str("pr_body", &body.pr_body);
    if text.is_some_and(|text| text.trim().is_empty() || text.len() > PR_BODY_MAX) {
        e.add("pr_body", "must have 1 to 32768 bytes");
    }
    e.finish()?;
    Ok(Requested {
        head: head.expect("validated"),
        title: title.expect("validated").to_owned(),
        body: text.expect("validated").to_owned(),
    })
}

/// What a request to publish `head` finds.
enum Admission {
    /// The workflow still has the run.
    Claim,
    /// The Hub publishes the same commit already.
    Resume,
    /// The same commit is published.
    Done,
}

fn admission(
    run: &ProjectScheduleRun,
    workflow: &WorkflowRun,
    head: &Commit,
) -> ApiResult<Admission> {
    let same = workflow.head_commit.as_deref() == Some(head.as_str());
    if run.task_id.is_some() {
        return Err(run_owned());
    }
    match workflow.lifecycle_phase {
        Phase::Running => Ok(Admission::Claim),
        Phase::Publishing if same => Ok(Admission::Resume),
        Phase::CleaningUp | Phase::Terminal
            if same && workflow.publish_state == Some(PublishState::Succeeded) =>
        {
            Ok(Admission::Done)
        }
        Phase::CleaningUp | Phase::Terminal => Err(ended()),
        Phase::Publishing | Phase::HandedOff => Err(run_owned()),
        Phase::Queued => Err(unclaimed()),
    }
}

/// Publishes the commit that the run's Instance has checked out as the one pull request of the run's branch. Answers the
/// run, which is `cleaning_up` until its Instance is gone. While GitHub or the node cannot be reached it answers a `503`
/// that names the next try, which the Hub makes by itself.
pub(super) async fn publish(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<PublishBody>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    let requested = requested(&body)?;
    let state = (*state).clone();
    // Runs to its end when the caller hangs up, so that a push is recorded and its token revoked.
    let run = laravel::task::spawn(orbit_hub_core::node_rename::carried(async move {
        // On its own, as for a completion.
        let now = Utc::now();
        if db::transaction(async |_| wdb::enforce_deadline(&id, now).await).await? {
            clean(&state, &id);
        }
        publish_requested(&state, &id, &requested).await
    }))
    .await
    .map_err(|error| ApiError::from(laravel::Error::msg(error.to_string())))??;
    Ok(data(run))
}

async fn publish_requested(
    state: &AppState,
    id: &str,
    requested: &Requested,
) -> ApiResult<ProjectScheduleRun> {
    let (run, workflow) = find(id).await?;
    if let Admission::Done = admission(&run, &workflow, &requested.head)? {
        return Ok(run);
    }
    let Ok(lock) = state.locks.try_claim([lock(id)]) else {
        return Err(publish_pending(
            &workflow,
            "Another request or the Hub works on the run.",
        ));
    };
    // Again, now that nothing else can publish the run or make its Instance.
    let (run, workflow) = find(id).await?;
    match admission(&run, &workflow, &requested.head)? {
        Admission::Done => return Ok(run),
        Admission::Resume => {}
        Admission::Claim => claim_publication(state, &run, &workflow, requested).await?,
    }
    let result = attempt(state, id, Utc::now()).await;
    let run = find(id).await;
    drop(lock);
    clean(state, id);
    result?;
    Ok(run?.0)
}

/// The Instance of a claimed run and the commit it started from, when the node can read its checkout now.
async fn worked(workflow: &WorkflowRun) -> ApiResult<(Instance, String)> {
    let unavailable = || {
        ApiError::conflict(
            "workflow.instance_unavailable",
            "The run has no active restricted Linux Instance on its own branch.",
        )
    };
    let i = match workflow.instance_id {
        Some(id) => idb::get(id).await?.ok_or_else(unavailable)?,
        None => return Err(unavailable()),
    };
    if i.is_production()
        || i.status != idb::status::ACTIVE
        || i.power != idb::power::AWAKE
        || i.branch.as_deref() != Some(&i.name)
        || !idb::restricted_guest(i.id).await?
        || idb::vm_template(i.id).await?.is_some()
    {
        return Err(unavailable());
    }
    let base = workflow.base_commit.clone().ok_or_else(unavailable)?;
    Ok((i, base))
}

/// Checks that the Instance of `run` has the requested commit, and gives the run to its publication.
async fn claim_publication(
    state: &AppState,
    run: &ProjectScheduleRun,
    workflow: &WorkflowRun,
    requested: &Requested,
) -> ApiResult<()> {
    let head = requested.head.as_str();
    let branch = workflow.publish_branch.as_deref().ok_or_else(|| {
        ApiError::conflict(
            "workflow.publish_branch_required",
            "The Project schedule of this run names no publish_branch.",
        )
    })?;
    let (i, base) = worked(workflow).await?;
    if base == head {
        return Err(ApiError::conflict(
            "workflow.nothing_to_publish",
            "The commit is the one the Instance started from.",
        ));
    }
    check_workflow(i.project_id, Some(branch)).await?;
    verify_head(state, &i, &requested.head).await?;
    let values = redact::values([&i.environment]);
    let title: String = redact::log_text(&requested.title, &values)
        .chars()
        .take(PR_TITLE_MAX)
        .collect();
    let body = redact::log_text(&requested.body, &values);
    if wdb::begin_publishing(&run.id, head, &title, &body, Utc::now()).await? {
        return Ok(());
    }
    // A completion or the deadline was first.
    let (run, workflow) = find(&run.id).await?;
    admission(&run, &workflow, &requested.head)?;
    Err(ended())
}

/// Refuses unless `checkout` has its commit on its branch and no other change, staged, unstaged or untracked: the
/// Instance is destroyed after the publication, so what is not committed would be lost.
pub async fn verify_clean(
    state: &AppState,
    node: &str,
    checkout: TaskCheckout,
) -> Result<(), operations::JobError> {
    operations::require_online(state, node).await?;
    let order = VerifyCheckout {
        checkout,
        clean: true,
    };
    let answer =
        operations::send_action(state, node, action::INSTANCE_TASK_VERIFY, json!(order)).await?;
    if serde_json::from_value::<CleanCheckout>(answer).is_ok_and(|answer| answer.clean) {
        return Ok(());
    }
    Err(operations::JobError::from(format!(
        "Orbit Agent on {node} does not say whether the checkout is clean. Update its orbit-agent Tool."
    )))
}

/// Refuses unless `i` has `head` checked out on its own branch, and nothing beside it.
async fn verify_head(state: &AppState, i: &Instance, head: &Commit) -> ApiResult<()> {
    let unavailable = |error: operations::JobError| {
        let message = orbit_redact::redact_credentials(error.message());
        for refused in [HEAD_DRIFT, CHECKOUT_DIRTY] {
            if error.code() == refused {
                return ApiError::conflict(refused, message);
            }
        }
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "workflow.checkout_unavailable",
            message,
        )
        .with_details(json!({"retryable": true}))
    };
    let checkout = TaskCheckout {
        instance_id: i.id.unsigned_abs(),
        branch: i.name.clone(),
        commit: head.clone(),
    };
    verify_clean(state, &i.node, checkout)
        .await
        .map_err(unavailable)
}

/// The answer while the publication goes on. The Hub needs no other request to finish it.
fn publish_pending(workflow: &WorkflowRun, message: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "workflow.publish_pending",
        message,
    )
    .with_details(json!({
        "retryable": true,
        "publish_attempts": workflow.publish_attempts,
        "publish_next_retry_at": workflow.publish_next_retry_at,
    }))
}

/// Whether no other try can end better than one that was refused with `code`.
fn is_final(code: &str) -> bool {
    matches!(
        code,
        grouped::STALE_BASE
            | grouped::BRANCH_CONFLICT
            | HEAD_DRIFT
            | "tasks.github_app_required"
            | "workflow.publish_branch_default"
    )
}

/// Makes the try that the publication of run `id` is owed at `now`, and records how it went: the run is then
/// `cleaning_up`, or waits for the next try with its Instance. The caller holds the run's lock.
async fn attempt(state: &AppState, id: &str, now: DateTime<Utc>) -> ApiResult<()> {
    let started = db::transaction(async |_| wdb::start_publish_attempt(id, now).await).await?;
    let Some(publication) = started else {
        let (_, workflow) = find(id).await?;
        return Err(publish_pending(
            &workflow,
            "The Hub publishes the run and tries again by itself.",
        ));
    };
    // A failed last try ends the publication below. So a later one means that the Hub stopped during the last, which can
    // have published the commit: it gets one more look.
    let result = if publication.attempt > PUBLISH_ATTEMPTS + 1 {
        Err(ApiError::conflict(
            wdb::PUBLISH_FAILED,
            "The Hub stopped during the last tries.",
        ))
    } else {
        match state.hooks.publish_run {
            Some(publish) => publish(state, &publication).await.map_err(ApiError::from),
            None => Err(ApiError::from(laravel::Error::msg("no publication"))),
        }
    };
    // A test can look at a later time than the clock's.
    let now = now.max(Utc::now());
    let refused = match result {
        Ok(published) => {
            let end = Published::Succeeded {
                number: published.pull_request.number.cast_signed(),
                url: &published.pull_request.url,
            };
            wdb::end_publishing(id, end, now).await?;
            return Ok(());
        }
        Err(refused) => refused,
    };
    let message = orbit_redact::redact_credentials(&refused.message);
    tracing::warn!(
        code = refused.code,
        run = id,
        attempt = publication.attempt,
        "a workflow run was not published"
    );
    let last = publication.attempt >= PUBLISH_ATTEMPTS;
    if last || is_final(refused.code) {
        let code = if is_final(refused.code) {
            refused.code
        } else {
            wdb::PUBLISH_FAILED
        };
        let end = Published::Failed {
            code,
            error: &message,
        };
        wdb::end_publishing(id, end, now).await?;
        return Err(ApiError::conflict(code, message).with_details(json!({"retryable": false})));
    }
    let doubled = u32::try_from(publication.attempt - 1).unwrap_or(0);
    let pause = PUBLISH_RETRY
        .saturating_mul(2_u32.saturating_pow(doubled))
        .min(RETRY_MAX);
    wdb::postpone_publishing(id, now + pause).await?;
    let (_, workflow) = find(id).await?;
    Err(publish_pending(&workflow, &message).with_detail("cause", json!(refused.code)))
}

/// Makes the due try of run `id` in the background, unless something works on the run.
fn publish_due(state: &AppState, id: &str, now: DateTime<Utc>) {
    let Ok(lock) = state.locks.try_claim([lock(id)]) else {
        return;
    };
    let (state, id) = (state.clone(), id.to_owned());
    laravel::task::spawn(async move {
        // What it came to is on the run.
        let _ = attempt(&state, &id, now).await;
        drop(lock);
        clean(&state, &id);
    });
}

// ---- cleanup ----

/// The Instance of a run, when there is one that is certainly the run's.
///
/// One that the run names is: an Instance id is never used again. A run whose create stopped in the middle has only the
/// name it reserved. An Instance under that name is the run's when it is a restricted Linux copy in the same Project, made
/// after the claim, that no other run and no task names.
async fn owned(run: &ProjectScheduleRun, workflow: &WorkflowRun) -> ApiResult<Option<Instance>> {
    if let Some(id) = workflow.instance_id {
        return Ok(idb::get(id).await?);
    }
    let (Some(name), Some(claimed_at)) = (&workflow.instance_name, run.started_at) else {
        return Ok(None);
    };
    let Some(definition) = sdb::project_schedule_by_id(&run.project_schedule_id).await? else {
        return Ok(None);
    };
    let Some(i) = idb::by_name(definition.project_id, name).await? else {
        return Ok(None);
    };
    let tasks = laravel::resolve::<dyn TaskGroups>().await?;
    let own = i.created_at >= claimed_at
        && !i.is_production()
        && !i.has_own_seed()
        && idb::restricted_guest(i.id).await?
        && idb::vm_template(i.id).await?.is_none()
        && !wdb::names_instance(Some(&run.id), i.project_id, name, i.id).await?
        && !tasks.names_instance(name, i.id).await?;
    if !own {
        tracing::warn!(run = %run.id, instance = i.id, "an Instance has the name of a workflow run and is not the run's; it stays");
        return Ok(None);
    }
    wdb::bind_instance(&run.id, i.id).await?;
    Ok(Some(i))
}

/// Tries once to destroy the Instance of run `id` and to end the run. Does nothing for a run that is not `cleaning_up`. The
/// caller holds the run's lock.
pub async fn clean_now(state: &AppState, id: &str) -> ApiResult<()> {
    let Some(run) = sdb::get_project_schedule_run(id).await? else {
        return Ok(());
    };
    let Some(workflow) = run
        .workflow
        .as_ref()
        .filter(|workflow| workflow.lifecycle_phase == Phase::CleaningUp)
    else {
        return Ok(());
    };
    if let Some(i) = owned(&run, workflow).await? {
        // Without this an offline node would leave one failed Operation for each try.
        if !state.presence.is_online(&i.node) {
            return Err(ApiError::conflict(
                "node.offline",
                format!("node {} is offline", i.node),
            ));
        }
        stop_commands(state, &i).await?;
        stop_create(state, &i).await?;
        destroy(state, &i).await?;
    }
    db::transaction(async |_| wdb::finish(id, Utc::now()).await).await?;
    Ok(())
}

/// Cancels each command that may still run in `i`, on the node itself for one the Hub no longer follows.
async fn stop_commands(state: &AppState, i: &Instance) -> ApiResult<()> {
    for op in wdb::unsettled_execs(i.id).await? {
        if op.status.is_open()
            && state.operation_runs.request(op.id)
            && operations::wait_settled(state, op.id, STOP_WAIT)
                .await
                .is_ok()
        {
            continue;
        }
        let order = CancelOrder {
            id: operations::first_order_id(op.id, INSTANCE_EXEC),
            kind: INSTANCE_EXEC.into(),
        };
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        let wait = operations::call_timeout(<CancelOrder as Call>::KIND);
        // Every other answer says that the node runs the command no more, and never will.
        while operations::cancel_order(
            state,
            &op.node,
            &order,
            wait,
            operations::call_retry_window(state, &op.node).await?,
        )
        .await
        .map_err(|_| ApiError::conflict("node.offline", "the node did not cancel a command"))?
            == CancelOrderReply::Signaled
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(still_running("a command"));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(())
}

fn still_running(what: &str) -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        format!("{what} still runs in the Instance"),
    )
}

/// Cancels the create of `i` when it still runs. Its rollback leaves the Instance `failed`, to destroy.
async fn stop_create(state: &AppState, i: &Instance) -> ApiResult<()> {
    if let Some(op) = db::latest_instance_operation(i.id, ops::CREATE).await?
        && op.status.is_open()
    {
        state.operation_runs.request(op.id);
        operations::wait_settled(state, op.id, STOP_WAIT).await?;
    }
    Ok(())
}

/// Destroys `i`, and answers once its record is gone, which only a node that confirmed the destroy brings about.
async fn destroy(state: &AppState, i: &Instance) -> ApiResult<()> {
    let running = db::latest_instance_operation(i.id, ops::DESTROY)
        .await?
        .filter(|op| op.status.is_open());
    let op = match running {
        Some(op) => Some(op),
        None => destroy_instance(state, i.id).await?,
    };
    if let Some(op) = op {
        operations::wait_settled(state, op.id, DESTROY_WAIT).await?;
    }
    if idb::get(i.id).await?.is_some() {
        return Err(ApiError::conflict(
            "workflow.cleanup_failed",
            format!("instance {} was not destroyed", i.id),
        ));
    }
    Ok(())
}

/// Cleans up run `id` in the background, trying again with a longer pause each time. Does nothing while that goes on.
fn clean(state: &AppState, id: &str) {
    let Ok(lock) = state.locks.try_claim([lock(id)]) else {
        return;
    };
    let (state, id) = (state.clone(), id.to_owned());
    laravel::task::spawn(async move {
        let _lock = lock;
        let mut pause = TICK;
        loop {
            let Err(error) = clean_now(&state, &id).await else {
                return;
            };
            tracing::warn!(code = error.code, run = %id, "could not clean up a workflow run yet");
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(RETRY_MAX);
        }
    });
}

/// Ends what is overdue, for as long as the Hub runs. The first look also finishes what the last Hub left, so it comes
/// after the interrupted Operations ended.
pub async fn run(state: AppState) {
    loop {
        tick(&state, Utc::now()).await;
        tokio::time::sleep(TICK).await;
    }
}

/// Ends every run that is overdue at `now`, and goes on with each publication and each cleanup that nothing works on.
pub async fn tick(state: &AppState, now: DateTime<Utc>) {
    if let Err(error) = advance(state, now).await {
        tracing::error!(%error, "could not look after the workflow runs");
    }
}

async fn advance(state: &AppState, now: DateTime<Utc>) -> db::Result<()> {
    db::transaction(async |_| wdb::expire_queued(now).await).await?;
    for id in wdb::without_instance().await? {
        // A create that goes on holds the lock.
        if let Ok(_lock) = state.locks.try_claim([lock(&id)]) {
            wdb::begin_cleanup(&id, Cleanup::Interrupted, now).await?;
        }
    }
    for id in wdb::timed_out(now).await? {
        wdb::begin_cleanup(&id, Cleanup::TimedOut, now).await?;
    }
    for id in wdb::publishing_due(now).await? {
        publish_due(state, &id, now);
    }
    for id in wdb::cleaning_up().await? {
        clean(state, &id);
    }
    Ok(())
}
