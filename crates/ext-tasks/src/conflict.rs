//! Confirmed-conflict rounds on a published task pull request (`task/resolve-conflicts`): a signed GitHub event or
//! `task:resolve-conflicts` (`POST /tasks/{task}/resolve-conflicts`, MCP `task-resolve-conflicts`) asks the task's own
//! implementer to merge the exact target revision into the published head, in the task's original Instance and
//! conversation. The Project check and a fresh independent reviewer follow, and the approved commit is pushed to the same
//! pull request. Merging stays a separate decision.
//!
//! Both triggers take the task lock and run the same checks, so a racing event and request act once. A round is keyed by
//! task, pull request, pinned head and pinned base in `task_conflict_rounds`, with the Operation that started it and its
//! implementer turn's client request ID, so a repeat, a restart and a recovery find the same round.

use std::sync::Arc;

use axum::response::Response;
use chrono::Utc;
use orbit_extension::{
    Host, HostLock, HostResult, OperationOutput, Refusal,
    task_merge::{ConflictCheck, LivePullRequest, TaskMergeQueue},
};
use orbit_proto::instance_check::{Commit, MergeRound};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    SLUG, correction, database_error, feedback,
    model::{AttentionReason, HoldReason, TaskMode, TaskStatus},
    problem::{self, Decision},
    publish,
    store::{self, Row},
    tasks, workflow,
};

pub(crate) const KIND: &str = "tasks.resolve_conflicts";
/// The code of a round refused because its head and base already had one, the only refusal of admission with it.
const ALREADY_TRIED: &str = "tasks.merge_round_unavailable";

/// What started a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Event,
    Request,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Request => "request",
        }
    }
}

/// The result of a `tasks.resolve_conflicts` Operation.
#[derive(Debug, Clone, Serialize)]
struct Output {
    task_id: i64,
    pull_request: u64,
    head: Commit,
    base: Commit,
    base_branch: String,
    outcome: &'static str,
    replayed: bool,
}

impl Output {
    fn new(task: i64, pull_request: u64, round: &MergeRound, outcome: &'static str) -> Self {
        Self {
            task_id: task,
            pull_request,
            head: round.head.clone(),
            base: round.base.clone(),
            base_branch: round.base_branch.clone(),
            outcome,
            replayed: false,
        }
    }
}

// ---- records ----

/// A saved round that has not completed.
#[derive(Debug)]
struct Record {
    pull_request: u64,
    round: MergeRound,
    operation: Uuid,
}

async fn record(task: i64, round: &MergeRound) -> HostResult<Option<Record>> {
    let Some(row) = store::sql(
        "SELECT pull_request, operation_id FROM task_conflict_rounds
         WHERE task_id = ?1 AND head = ?2 AND base = ?3 AND completed_at IS NULL",
    )?
    .bind(task)
    .bind(round.head.as_str())
    .bind(round.base.as_str())
    .select_one()
    .await
    .map_err(database_error)?
    else {
        return Ok(None);
    };
    let corrupt = || database_error(laravel::Error::msg("stored conflict round"));
    let pull_request: i64 = row.try_get(0).map_err(database_error)?;
    let operation: String = row.try_get(1).map_err(database_error)?;
    Ok(Some(Record {
        pull_request: u64::try_from(pull_request).map_err(|_| corrupt())?,
        round: round.clone(),
        operation: operation.parse().map_err(|_| corrupt())?,
    }))
}

/// Reads one flag of the round's row. A merge round saved before rounds had rows counts as `true`.
async fn flag(task: i64, round: &MergeRound, column: &'static str) -> HostResult<bool> {
    let query = match column {
        "prepared" => {
            "SELECT prepared FROM task_conflict_rounds WHERE task_id = ?1 AND head = ?2 AND base = ?3"
        }
        _ => {
            "SELECT prior_reviewer IS NOT NULL FROM task_conflict_rounds WHERE task_id = ?1 AND head = ?2 AND base = ?3"
        }
    };
    Ok(store::sql(query)?
        .bind(task)
        .bind(round.head.as_str())
        .bind(round.base.as_str())
        .scalar::<bool>()
        .await
        .map_err(database_error)?
        .unwrap_or(true))
}

/// Whether the node already fetched the round's pinned base into the task's checkout.
pub(crate) async fn prepared(task: i64, round: &MergeRound) -> HostResult<bool> {
    flag(task, round, "prepared").await
}

pub(crate) async fn mark_prepared(task: i64, round: &MergeRound) -> HostResult<()> {
    store::sql(
        "UPDATE task_conflict_rounds SET prepared = 1 WHERE task_id = ?1 AND head = ?2 AND base = ?3",
    )?
    .bind(task)
    .bind(round.head.as_str())
    .bind(round.base.as_str())
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Whether the round's fresh reviewer conversation was already started.
pub(crate) async fn reviewer_started(task: i64, round: &MergeRound) -> HostResult<bool> {
    flag(task, round, "prior_reviewer").await
}

/// Keeps the earlier reviewer's conversation and metrics with the round before its fresh reviewer replaces them.
pub(crate) async fn record_prior_reviewer(
    task: i64,
    round: &MergeRound,
    reviewer: &Value,
) -> HostResult<()> {
    store::sql(
        "UPDATE task_conflict_rounds SET prior_reviewer = coalesce(prior_reviewer, ?4)
         WHERE task_id = ?1 AND head = ?2 AND base = ?3",
    )?
    .bind(task)
    .bind(round.head.as_str())
    .bind(round.base.as_str())
    .bind(reviewer.to_string())
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Retain the publication that ended a round, including a checked successor
/// that needs new pins before it can finish review.
pub(crate) async fn complete(task: i64, round: &MergeRound, published: &Commit) -> HostResult<()> {
    let updated = store::sql(
        "UPDATE task_conflict_rounds SET published = ?4, completed_at = ?5
         WHERE task_id = ?1 AND head = ?2 AND base = ?3 AND completed_at IS NULL",
    )?
    .bind(task)
    .bind(round.head.as_str())
    .bind(round.base.as_str())
    .bind(published.as_str())
    .bind(store::ts(Utc::now()))
    .update()
    .await
    .map_err(database_error)?;
    if updated > 0 {
        crate::owner::resume_after_commit().await?;
    }
    Ok(())
}

/// The saved round of the task's current workflow, and what it needs.
enum Saved {
    None,
    /// Pending, running or reviewing: a repeat replays it.
    Active(Record),
    /// Its implementer turn was never acknowledged by Conn; the turn's client request ID.
    Undelivered(Record, Uuid),
    /// Its approved commit failed to publish.
    Unpublished(Record, Commit),
}

impl Saved {
    fn record(&self) -> Option<&Record> {
        match self {
            Self::None => None,
            Self::Active(record) | Self::Undelivered(record, _) | Self::Unpublished(record, _) => {
                Some(record)
            }
        }
    }
}

async fn saved(task: &Row) -> HostResult<Saved> {
    let Some(view) = workflow::conflict_view(task.id).await? else {
        return Ok(Saved::None);
    };
    let Some(round) = &view.round else {
        return Ok(Saved::None);
    };
    let Some(record) = record(task.id, round).await? else {
        return Ok(Saved::None);
    };
    // A checked successor can itself conflict before the review/CI join.
    // Keep the old row live until admission commits its replacement.
    if view.draft.as_ref().is_some_and(|head| *head != round.head)
        && publish::pull_request(task.id).await?.is_some_and(|pr| {
            pr.number == record.pull_request && Some(&pr.commit) == view.draft.as_ref()
        })
    {
        return Ok(Saved::None);
    }
    let reason = task.attention.as_ref().map(|attention| attention.reason);
    Ok(match (reason, view.unacknowledged, view.approved) {
        (Some(AttentionReason::TurnFailed), Some(request), _) => {
            Saved::Undelivered(record, request)
        }
        (Some(AttentionReason::PublishFailed), _, Some(approved)) => {
            Saved::Unpublished(record, approved)
        }
        _ => Saved::Active(record),
    })
}

// ---- refusals ----

fn refuse(code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal::conflict(code, message)
}

fn unavailable() -> Refusal {
    refuse(
        "tasks.merge_round_unavailable",
        "Resolve conflicts needs a published approval or a checked, published task draft with no turn in flight.",
    )
}

fn not_published() -> Refusal {
    refuse(
        "tasks.not_published",
        "The task has no open, ready or managed draft pull request that it published on its own branch.",
    )
}

fn moved(live: &LivePullRequest) -> Refusal {
    refuse(
        "tasks.publication_moved",
        format!(
            "Pull request #{} has head {} on {} and targets {}: not the task's recorded publication on the expected target branch. Nothing was changed.",
            live.number,
            live.head.as_str(),
            live.head_branch,
            live.base_branch,
        ),
    )
}

fn held(message: &'static str) -> Refusal {
    refuse("tasks.repair_held", message)
}

fn unknown() -> Refusal {
    refuse(
        "tasks.mergeability_unknown",
        "GitHub has not computed mergeability for the current target yet. Nothing started; call Resolve conflicts again, or a later relevant event checks again.",
    )
}

pub(crate) fn github_unavailable() -> Refusal {
    Refusal::new(
        503,
        "github.unavailable",
        "GitHub could not be read. Nothing changed.",
    )
}

/// Why no round starts: the refusal an explicit request answers and, when no later read starts the round by itself
/// either, the hold a person must end (`crate::problem`). Without a hold the task is at work, waits or needs attention.
struct Declined {
    /// Boxed so the answer of a check stays small.
    refusal: Box<Refusal>,
    hold: Option<HoldReason>,
}

impl Declined {
    fn held(hold: HoldReason, refusal: Refusal) -> Self {
        Self {
            refusal: Box::new(refusal),
            hold: Some(hold),
        }
    }
}

impl From<Refusal> for Declined {
    fn from(refusal: Refusal) -> Self {
        Self {
            refusal: Box::new(refusal),
            hold: None,
        }
    }
}

impl From<store::Error> for Declined {
    fn from(error: store::Error) -> Self {
        Refusal::from(error).into()
    }
}

impl From<Declined> for Refusal {
    fn from(declined: Declined) -> Self {
        *declined.refusal
    }
}

/// Whether an event drops a refusal silently. Database and service failures still surface.
fn silent(refusal: &Refusal) -> bool {
    refusal.status != 500
}

// ---- GitHub ----

pub(crate) async fn merge_queue() -> HostResult<Arc<dyn TaskMergeQueue>> {
    Ok(laravel::resolve::<dyn TaskMergeQueue>()
        .await
        .map_err(|_| {
            refuse(
                "extension.disabled",
                "The tasks merge queue is not registered.",
            )
        })?
        .into())
}

/// Reads the pull request through the merge queue's reader, which checks its repository and its App author.
pub(crate) async fn read(project: i64, number: u64) -> HostResult<LivePullRequest> {
    match merge_queue().await?.conflict_pull(project, number).await {
        Ok(live) => Ok(live),
        Err(error) if error.code == "extension.disabled" => Err(error),
        Err(error) if error.status >= 500 => Err(github_unavailable()),
        Err(_) => Err(not_published()),
    }
}

/// A saved round can already have returned its own pull request to draft.
fn identity(branch: &str, number: u64, live: &LivePullRequest) -> HostResult<()> {
    if live.number != number || !live.open || live.head_branch != branch {
        return Err(not_published());
    }
    Ok(())
}

// ---- eligibility ----

/// The task's own active Instance on an online node. A sleeping or busy task instance is accepted: the round is
/// recorded and its first step asks for the wake (`task/park-and-wake`), so the pinned base is fetched and the turn sent
/// once the task instance is awake.
async fn instance(host: &dyn Host, task: &Row) -> Result<String, Declined> {
    let gone = |refusal| Declined::held(HoldReason::ConflictInstance, refusal);
    if !correction::own_copy(host, task).await? {
        return Err(gone(refuse(
            "tasks.instance_unavailable",
            "The task has no active Instance of its own. Nothing was provisioned.",
        )));
    }
    let binding = store::task_instance(task.id)
        .await?
        .ok_or_else(|| gone(unavailable()))?;
    let facts = match binding.instance_id {
        Some(id) => host.instance(id).await?,
        None => None,
    }
    .ok_or_else(|| gone(unavailable()))?;
    if facts.branch.as_deref() != Some(&binding.name) {
        return Err(Declined::held(HoldReason::ConflictMoved, not_published()));
    }
    let online = host
        .node(&facts.node)
        .await?
        .is_some_and(|node| node.online);
    if !matches!(facts.power.as_str(), "awake" | "asleep") || !online {
        return Err(Declined::held(
            HoldReason::ConflictHost,
            refuse(
                "tasks.capacity_unavailable",
                "The task's Instance cannot run its agents now: its node is offline. Call Resolve conflicts again once it is online.",
            ),
        ));
    }
    Ok(binding.name)
}

/// The implementer that delivered the published commit, in its existing Conn conversation.
async fn implementer(task: i64, commit: &Commit) -> Result<i64, Declined> {
    let commit = workflow::carry::delivered_head(task, commit.clone()).await?;
    store::sql(
        "SELECT h.agent_id FROM task_handoffs h
         JOIN task_agents a ON a.id = h.agent_id AND a.task_id = h.task_id
         WHERE h.task_id = ?1 AND h.kind = 'delivery' AND h.commit_sha = ?2
           AND a.role = 'implementer' AND a.conversation_id IS NOT NULL
         ORDER BY h.id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(commit.as_str())
    .scalar::<i64>()
    .await
    .map_err(database_error)?
    .ok_or_else(|| {
        Declined::held(
            HoldReason::ConflictConversation,
            refuse(
                "tasks.merge_round_unavailable",
                "The implementer that delivered the published commit has no Conn conversation to continue. Nothing was sent.",
            ),
        )
    })
}

/// A new round's admission: everything checked, nothing recorded.
struct Plan {
    project: i64,
    number: u64,
    round: MergeRound,
    implementer: i64,
    queued: bool,
}

/// The checks for a new round, local ones first, then GitHub's answer. `number` is the pull request an event names.
/// Answers the live pull request when GitHub has not computed its mergeability for the live target (see [`unknown`]).
async fn admissible(
    host: &dyn Host,
    task: &Row,
    number: Option<u64>,
) -> Result<Result<Plan, LivePullRequest>, Declined> {
    let status = tasks::status_of(task)?;
    if !matches!(status, TaskStatus::Reviewing | TaskStatus::WaitingForReview)
        || task.ended_at.is_some()
        || task.merged_at.is_some()
        || workflow::interactive_editing(task.id).await?
    {
        return Err(unavailable().into());
    }
    let lost = || Declined::held(HoldReason::ConflictRefused, unavailable());
    if task.objectives.is_none() {
        return Err(lost());
    }
    let view = workflow::conflict_view(task.id).await?.ok_or_else(lost)?;
    let publication = publish::pull_request(task.id)
        .await?
        .ok_or_else(unavailable)?;
    if number.is_some_and(|number| number != publication.number) {
        return Err(unavailable().into());
    }
    let head = publication.commit;
    let managed = task.mode == TaskMode::Autopilot && view.draft.as_ref() == Some(&head);
    // Only the managed draft can proceed before approval. A Ready PR still
    // needs its verified receipt, including when a human changed draft state.
    let approved = status == TaskStatus::WaitingForReview
        && view.approved.as_ref() == Some(&head)
        && workflow::approved_review(task.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|review| review.commit == head);
    if !managed && !approved {
        // A review still to end, or an approved commit still to publish, starts the round later. An approval of this very
        // head without its receipt never does.
        return Err(
            if status == TaskStatus::WaitingForReview && view.approved.as_ref() == Some(&head) {
                lost()
            } else {
                unavailable().into()
            },
        );
    }
    if crate::pulls::blocked(task) {
        return Err(held(
            "The task needs attention. Clear the reason it names before resolving conflicts.",
        )
        .into());
    }
    if view.publishing
        || feedback::holds_conflict(task.id, view.feedback_source.as_deref()).await?
        || (view.feedback_source.is_some() && !managed)
    {
        return Err(held("Feedback or a publication holds this task.").into());
    }
    if let Some(previous) = &view.round
        && (!managed
            || previous.head == head
            || record(task.id, previous)
                .await?
                .is_none_or(|r| r.pull_request != publication.number))
    {
        return Err(held("A conflict round is already running on this task.").into());
    }
    let branch = instance(host, task).await?;
    let implementer = implementer(task.id, &head).await?;
    let default_branch = host
        .project_by_id(task.project_id)
        .await?
        .and_then(|project| project.default_branch)
        .ok_or_else(|| {
            Declined::held(
                HoldReason::ConflictNoBase,
                refuse(
                    "tasks.merge_round_unavailable",
                    "The Project has no configured default branch to resolve conflicts against.",
                ),
            )
        })?;

    let changed = |refusal| Declined::held(HoldReason::ConflictMoved, refusal);
    let live = match read(task.project_id, publication.number).await {
        // GitHub did not answer, or the merge queue is off.
        Err(error) if error.status >= 500 || error.code == "extension.disabled" => {
            return Err(error.into());
        }
        live => live.map_err(changed)?,
    };
    if !live.open {
        return Err(not_published().into());
    }
    identity(&branch, publication.number, &live).map_err(changed)?;
    if live.head != head || live.base_branch != default_branch {
        return Err(changed(moved(&live)));
    }
    // A person turned the ready pull request back into a draft.
    if live.draft && !managed {
        return Err(not_published().into());
    }
    if !live.draft && !approved {
        return Err(Declined::held(HoldReason::ConflictRefused, not_published()));
    }
    // GitHub's recorded base lags the target. A clean answer for an older base is no answer for the live target, but a
    // conflict found there still needs a round, against the live tip.
    match live
        .mergeable
        .filter(|clean| !clean || live.base == live.base_tip)
    {
        None => Ok(Err(live)),
        Some(true) => Err(refuse(
            "tasks.no_conflict",
            "GitHub reports that the pull request merges cleanly. Nothing started.",
        )
        .into()),
        Some(false) => Ok(Ok(Plan {
            project: task.project_id,
            number: publication.number,
            round: MergeRound {
                head,
                base: live.base_tip,
                base_branch: live.base_branch,
            },
            implementer,
            queued: live.queued,
        })),
    }
}

pub(crate) fn instruction(round: &MergeRound) -> String {
    format!(
        concat!(
            "GitHub confirmed a merge conflict between the published head {head} and {branch}. ",
            "The node fetched {branch} at {base} into this checkout. Merge that exact commit into the task branch, ",
            "keeping the published head {head} as a parent and all approved work. ",
            "Resolve the conflicts, regenerate any conflicting generated files or recorded digests, ",
            "and commit the merge."
        ),
        head = round.head.as_str(),
        base = round.base.as_str(),
        branch = round.base_branch,
    )
}

// ---- rounds ----

/// Records the round and revokes the published head's approval in one transaction under the task lock, then fetches
/// the pinned base and sends the one implementer turn from the round's Operation.
async fn start(
    host: Arc<dyn Host>,
    lock: HostLock,
    task: i64,
    plan: Plan,
    source: Source,
) -> HostResult<Response> {
    let Plan {
        project,
        number,
        round,
        implementer,
        queued,
    } = plan;
    let output = Output::new(task, number, &round, "started");
    let request_id = Uuid::now_v7();
    let text = instruction(&round);
    let admitted = round.clone();
    let admit: orbit_extension::AdmitOperation = Box::new(move |operation: Uuid| {
        Box::pin(async move {
            let duplicate = tasks::transaction(async {
                let inserted = store::sql(
                    "INSERT INTO task_conflict_rounds (task_id, pull_request, head, base, base_branch, operation_id,
                         source, request_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT (task_id, pull_request, head, base) DO NOTHING",
                )?
                .bind(task)
                .bind(i64::try_from(number).map_err(|_| not_published())?)
                .bind(admitted.head.as_str())
                .bind(admitted.base.as_str())
                .bind(&admitted.base_branch)
                .bind(operation.to_string())
                .bind(source.as_str())
                .bind(request_id.to_string())
                .bind(store::ts(Utc::now()))
                .statement()
                .await
                .map_err(database_error)?;
                if inserted.rows_affected() == 0 {
                    return Ok(true);
                }
                workflow::begin_merge_round(task, implementer, admitted, request_id, &text, source)
                    .await?;
                Ok(false)
            })
            .await?;
            if duplicate {
                // The base was already tried: the task only waits again, once the caller lets go of the task lock.
                crate::park::schedule(task).await;
                return Err(refuse(
                    ALREADY_TRIED,
                    "This head and base already had a conflict round.",
                ));
            }
            Ok(())
        })
    });
    let worker = Arc::clone(&host);
    host.start_admitted_operation_with_input(
        KIND,
        crate::operation_input(task),
        lock,
        admit,
        Box::pin(async move {
            // The round already holds the pull request out of the queue; a queue entry from before goes too.
            if queued && let Err(error) = withdraw(project, number).await {
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not withdraw a conflicted pull request"
                );
            }
            // A failed fetch or turn flags `turn_failed` and keeps the round; Resolve conflicts resumes it.
            match workflow::start_merge_round(&worker, task, round).await {
                Ok(Err(error)) | Err(error) => {
                    tracing::warn!(task, code = error.code, "Conflict round turn did not start");
                }
                Ok(Ok(_)) => {}
            }
            OperationOutput::new(output)
        }),
    )
    .await
}

pub(crate) async fn withdraw(project: i64, number: u64) -> HostResult<()> {
    merge_queue().await?.withdraw(project, number).await
}

/// The saved round's Operation, as it was first returned. Nothing is sent, read or recorded.
async fn replay(host: &dyn Host, record: &Record) -> HostResult<Response> {
    host.accepted_operation(record.operation)
        .await?
        .ok_or_else(|| {
            Refusal::new(
                500,
                "internal",
                "The conflict round's Operation is missing.",
            )
        })
}

/// An Operation that records an outcome decided under the lock.
async fn settled(host: &dyn Host, lock: HostLock, output: Output) -> HostResult<Response> {
    host.start_operation_with_input(
        KIND,
        crate::operation_input(output.task_id),
        lock,
        Box::pin(async move { OperationOutput::new(output) }),
    )
    .await
}

/// Sends a saved round's undelivered implementer turn again, with the same prompt and client request ID, after the
/// task and its pull request are checked again. A round whose base was never fetched is first re-pinned to the live tip.
async fn resume(
    host: Arc<dyn Host>,
    lock: HostLock,
    task: &Row,
    record: Record,
    request_id: Uuid,
) -> HostResult<Response> {
    let branch = instance(&*host, task).await?;
    let view = workflow::conflict_view(task.id)
        .await?
        .ok_or_else(unavailable)?;
    if feedback::holds_conflict(task.id, view.feedback_source.as_deref()).await? {
        return Err(held(
            "Trusted feedback arrived after the round started. Nothing was sent.",
        ));
    }
    let live = read(task.project_id, record.pull_request).await?;
    identity(&branch, record.pull_request, &live)?;
    if live.head != record.round.head
        || live.base_branch != record.round.base_branch
        || publish::pull_request(task.id)
            .await?
            .is_none_or(|pr| pr.number != record.pull_request || pr.commit != record.round.head)
    {
        return Err(moved(&live));
    }
    // A round whose base never reached the checkout moves to the live tip instead of fetching a base that is gone.
    let (record, request_id) =
        if live.base_tip != record.round.base && !prepared(task.id, &record.round).await? {
            repin(task.id, record, live.base_tip).await?
        } else {
            (record, request_id)
        };
    let answer = workflow::start_merge_round(&host, task.id, record.round.clone()).await?;
    match answer {
        Ok(_) => {
            let output = Output::new(task.id, record.pull_request, &record.round, "resumed");
            settled(&*host, lock, output).await
        }
        Err(error) if !prepared(task.id, &record.round).await? => Err(error),
        Err(_) => Err(refuse(
            "tasks.dispatch_unacknowledged",
            format!(
                "Conn did not acknowledge the conflict round's implementer turn ({request_id}). Reconcile that client request ID in Conn, then call Resolve conflicts again. Nothing else was sent."
            ),
        )),
    }
}

/// Moves an unprepared round to `base` in one transaction under the task lock: its row, the workflow's round, and its
/// pending turn's prompt under a fresh client request ID, as Conn never saw the turn. The row stays the task's one round
/// for the head, and `turn_failed` stays until the turn is accepted.
async fn repin(task: i64, record: Record, base: Commit) -> HostResult<(Record, Uuid)> {
    let request_id = Uuid::now_v7();
    let round = tasks::transaction(async {
        // A round already recorded for the new base, or a row that is no longer unprepared, is not moved.
        let moved = store::sql(
            "UPDATE OR IGNORE task_conflict_rounds SET base = ?4, request_id = ?5
             WHERE task_id = ?1 AND head = ?2 AND base = ?3 AND prepared = 0 AND completed_at IS NULL",
        )?
        .bind(task)
        .bind(record.round.head.as_str())
        .bind(record.round.base.as_str())
        .bind(base.as_str())
        .bind(request_id.to_string())
        .statement()
        .await
        .map_err(database_error)?;
        if moved.rows_affected() != 1 {
            return Err(refuse(
                "tasks.merge_round_unavailable",
                "This head and base already had a conflict round.",
            ));
        }
        workflow::repin_merge_round(task, base, request_id).await
    })
    .await?;
    Ok((Record { round, ..record }, request_id))
}

/// Retries only the publication of a round's approved commit, after reading the branch. The implementer and reviewer
/// never run again, and the Instance is kept.
async fn republish(
    host: Arc<dyn Host>,
    lock: HostLock,
    task: &Row,
    record: Record,
    approved: Commit,
) -> HostResult<Response> {
    let binding = store::task_instance(task.id)
        .await?
        .ok_or_else(not_published)?;
    let recorded = publish::pull_request(task.id)
        .await?
        .filter(|pr| pr.number == record.pull_request)
        .ok_or_else(not_published)?;
    let live = read(task.project_id, record.pull_request).await?;
    if live.number != record.pull_request || !live.open || live.head_branch != binding.name {
        return Err(moved(&live));
    }
    if live.base_branch != record.round.base_branch {
        return Err(moved(&live));
    }
    let Some(mut candidate) = workflow::publication(task.id)
        .await?
        .filter(|candidate| candidate.commit == approved)
    else {
        return Err(unavailable());
    };
    let id = task.id;
    // The push landed before its publication failed. Only the pull request's text and Orbit's record are left to do.
    if live.head == approved {
        let output = Output::new(id, record.pull_request, &record.round, "already_published");
        candidate.pull_request = Some(recorded.number);
        let restore = (candidate.draft && !live.draft).then_some(recorded);
        let worker = Arc::clone(&host);
        return host
            .start_operation_with_input(
                KIND,
                crate::operation_input(id),
                lock,
                Box::pin(async move {
                    publish::finish_pushed(&worker, id, candidate, restore).await?;
                    publish::follow_up(worker, id, &Ok(())).await;
                    OperationOutput::new(output)
                }),
            )
            .await;
    }
    if live.head != recorded.commit {
        return Err(moved(&live));
    }
    let view = workflow::conflict_view(task.id)
        .await?
        .ok_or_else(unavailable)?;
    if feedback::holds_conflict(task.id, view.feedback_source.as_deref()).await? {
        return Err(held(
            "Trusted feedback arrived after the round was approved. Nothing was pushed.",
        ));
    }
    if !correction::own_copy(&*host, task).await? {
        return Err(refuse(
            "tasks.instance_unavailable",
            "The task has no active Instance of its own. Nothing was pushed.",
        ));
    }
    let output = Output::new(task.id, record.pull_request, &record.round, "published");
    let worker = Arc::clone(&host);
    host.start_operation_with_input(
        KIND,
        crate::operation_input(id),
        lock,
        Box::pin(async move {
            // The remote update requires the recorded head and a fast-forward from it.
            publish::release(&worker, id).await?;
            publish::follow_up(worker, id, &Ok(())).await;
            OperationOutput::new(output)
        }),
    )
    .await
}

/// `task:resolve-conflicts`.
pub(crate) async fn request(host: Arc<dyn Host>, id: i64) -> HostResult<Response> {
    let task = tasks::find(id).await?;
    if task.parent_id.is_some() {
        return Err(refuse(
            "tasks.subtask_lifecycle",
            "Resolve conflicts on the top-level task.",
        ));
    }
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = tasks::find(id).await?;
    match saved(&task).await? {
        Saved::Active(record) => replay(&*host, &record).await,
        Saved::Undelivered(record, request) => resume(host, lock, &task, record, request).await,
        Saved::Unpublished(record, approved) => {
            republish(host, lock, &task, record, approved).await
        }
        Saved::None => {
            let plan = admissible(&*host, &task, None)
                .await?
                .map_err(|_| unknown())?;
            start(host, lock, id, plan, Source::Request).await
        }
    }
}

/// A signed GitHub event or the merge queue's periodic reconciliation that names, or may concern, the task's pull request
/// `number`. A refusal starts nothing; one no later read ends by itself is recorded as the task's hold, which any other
/// decision clears. An unknown mergeability decides nothing: the next event or reconciliation tick reads the pull request
/// again. `mergeable` is what the caller just read: only a conflict there costs another read.
pub(crate) async fn event(
    host: Arc<dyn Host>,
    id: i64,
    number: u64,
    mergeable: Option<bool>,
) -> HostResult<ConflictCheck> {
    // `check` lets go of the task lock before it answers.
    Ok(match check(host, id, number, mergeable).await? {
        Ok(check) => check,
        Err(live) => {
            tracing::debug!(
                task = id,
                pr = number,
                head = live.head.as_str(),
                base = live.base.as_str(),
                base_tip = live.base_tip.as_str(),
                "GitHub's mergeability for the task pull request is unknown; the reconciler reads it again"
            );
            ConflictCheck::None
        }
    })
}

/// One check of [`event`] under the task lock. Answers the live pull request when its mergeability is unknown.
async fn check(
    host: Arc<dyn Host>,
    id: i64,
    number: u64,
    mergeable: Option<bool>,
) -> HostResult<Result<ConflictCheck, LivePullRequest>> {
    let lock = host.lock(SLUG, &id.to_string()).await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(Ok(ConflictCheck::None));
    }
    let Ok(task) = tasks::find(id).await else {
        return Ok(Ok(ConflictCheck::None));
    };
    if task.parent_id.is_some() {
        return Ok(Ok(ConflictCheck::None));
    }
    let saved = saved(&task).await?;
    if let Some(record) = saved.record() {
        // A running round, or one that waits for an explicit recovery: the event changes nothing.
        if record.pull_request != number {
            return Ok(Ok(ConflictCheck::None));
        }
        // Without its Instance, a round whose first turn never went out cannot go on.
        if matches!(saved, Saved::Active(_))
            && !crate::pulls::blocked(&task)
            && workflow::conflict_view(id)
                .await?
                .is_some_and(|view| view.unacknowledged.is_some())
            && !correction::own_copy(&*host, &task).await?
        {
            problem::settle(id, Decision::Conflict, Some(HoldReason::ConflictInstance)).await?;
        }
        // A round holds admission across revisions. Without a fresh conflict on the live
        // head, only the pinned commit can inherit the round's refusal.
        if mergeable != Some(false) {
            crate::merge::record_conflict(id, &record.round.head).await?;
        }
        return Ok(Ok(ConflictCheck::Repairing));
    }
    // A clean or unknown mergeability starts no round: the live read would answer the same.
    if mergeable != Some(false) {
        if mergeable == Some(true) {
            problem::settle(id, Decision::Conflict, None).await?;
        }
        return Ok(Ok(ConflictCheck::None));
    }
    let plan = match admissible(&*host, &task, Some(number)).await {
        Ok(Ok(plan)) => plan,
        Ok(Err(live)) => return Ok(Err(live)),
        Err(declined) if silent(&declined.refusal) => {
            // A read GitHub did not answer decides nothing.
            if declined.refusal.status < 500 {
                problem::settle(id, Decision::Conflict, declined.hold).await?;
            }
            return Ok(Ok(ConflictCheck::None));
        }
        Err(declined) => return Err(*declined.refusal),
    };
    Ok(Ok(match start(host, lock, id, plan, Source::Event).await {
        Ok(_) => ConflictCheck::Started,
        Err(refusal) if silent(&refusal) => {
            if refusal.status < 500 {
                let hold = if refusal.code == ALREADY_TRIED {
                    HoldReason::ConflictRepeated
                } else {
                    HoldReason::ConflictRefused
                };
                problem::settle(id, Decision::Conflict, Some(hold)).await?;
            }
            ConflictCheck::None
        }
        Err(error) => return Err(error),
    }))
}
