//! Carries an independent approval to a new head of the same pull request that differs only by a clean update from the
//! target branch (`task/publish-and-merge`). The Hub proves the update from Git objects it fetches from GitHub
//! ([`Host::prove_base_update`]); this module decides whose approval it is and when it may move.
//!
//! The original review receipt stays the only one. A carry adds no review, round or finding: it binds that receipt, the
//! objectives it assessed, the task, the pull request and both exact heads in `task_approval_carries`, once per new head.
//! Every read checks the binding again, so a later review, other objectives or another head end it.
//!
//! Two heads can qualify:
//!
//! - **A checked delivery** that repairs only the CI of an approved head. It is published first, fast-forward as every
//!   revision, and its reviewer has not been asked yet.
//! - **A push** to the task's own pull request, such as GitHub's "Update branch", while the task only waits on it or
//!   waits in an idle, undispatched red-CI-only repair round (for example a manual task paused at
//!   `post_publish_attention` or an autopilot task held at `review_limit` after consecutive red CI rounds).
//!
//! Every other case, a failed proof and a proof that could not be made leave the ordinary path as it is.

use orbit_extension::task_merge::{BASE_UPDATE_PROOF_VERSION, BaseUpdate, BaseUpdateVerdict};

use super::*;
use crate::{model::GateKind, store::sql};

/// How the new head came to the pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Delivery,
    Push,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Delivery => "delivery",
            Self::Push => "push",
        }
    }
}

/// Which task state the carry leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// A delivery whose reviewer waits to be asked, or a push while the task only waits on the pull request.
    Waiting,
    /// A push during an idle, undispatched red-CI-only repair round, carrying the pull request's live draft state.
    RedCiRepair(PullDraftState),
}

/// The publication moved by [`settle_pushed`], and whether it cleared an idle red-CI-only repair round.
#[derive(Debug, Clone)]
pub(crate) struct SettledPush {
    pub pull_request: orbit_extension::TaskPullRequest,
    /// True when the push cleared an idle red-CI-only repair round.
    pub cleared_red_ci: bool,
    /// True when clearing that round left the task waiting on its pull request (no new gate or feedback turn).
    pub waits_on_pull_request: bool,
}

/// The task's latest review, when it is an independent approval of the objectives the task has now.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Original {
    handoff: i64,
    head: Commit,
    /// The base the reviewer compared the head with.
    base: Commit,
    objectives: String,
}

/// One approval that may move to one new head. Equal plans before and after a proof mean that nothing it rests on changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    project: i64,
    pull_request: u64,
    source: Source,
    target: Target,
    original: Original,
    /// The published head that has the approval now: the original one or one it was carried to.
    previous: Commit,
    update: BaseUpdate,
    /// An objective needs hosted CI, so the new head's own results must be verified before the approval counts.
    hosted: bool,
}

/// Which objectives a review assesses, whatever progress a delivery reported on them.
pub(crate) fn digest(items: &[TaskObjective]) -> HostResult<String> {
    let mut items = items.to_vec();
    for item in &mut items {
        item.checked = false;
    }
    items.sort_unstable_by_key(|item| item.position);
    serde_json::to_string(&items)
        .map(|text| prompt_hash(&text))
        .map_err(store::invalid_record)
}

/// The task's latest review receipt of any commit, if it approves: a later verdict on another head supersedes an
/// approval, and one whose objectives were not recorded, or changed since, proves nothing about the task as it is now.
async fn original(group: &Row) -> HostResult<Option<Original>> {
    let Some(items) = group.objectives.as_deref() else {
        return Ok(None);
    };
    let Some(row) = sql(
        "SELECT h.id, h.commit_sha, h.receipt, h.objectives_sha256, h.assessed_base
         FROM task_handoffs h
         JOIN task_agents a ON a.id = h.agent_id AND a.task_id = h.task_id
         WHERE h.id = (SELECT max(id) FROM task_handoffs WHERE task_id = ?1 AND kind = 'review')
           AND h.work_id = h.task_id AND a.role = 'reviewer'",
    )?
    .bind(group.id)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    let head: String = row.try_get(1).map_err(crate::database_error)?;
    let receipt: String = row.try_get(2).map_err(crate::database_error)?;
    let assessed: Option<String> = row.try_get(3).map_err(crate::database_error)?;
    let base: Option<String> = row.try_get(4).map_err(crate::database_error)?;
    let (Some(head), Ok(review), Some(objectives), Some(base)) = (
        Commit::parse(&head),
        serde_json::from_str::<Review>(&receipt),
        assessed,
        base.as_deref().and_then(Commit::parse),
    ) else {
        return Ok(None);
    };
    if objectives != digest(items)? || crate::merge::verified_review(group, &head, review).is_none()
    {
        return Ok(None);
    }
    Ok(Some(Original {
        handoff: row.try_get(0).map_err(crate::database_error)?,
        head,
        base,
        objectives,
    }))
}

/// The base an earlier carry of `original` proved for `head`: `None` when nothing was compared there, `Some(None)` when
/// the current or a newer engine refused. Obsolete refusals count as unexamined.
async fn recorded(
    task: i64,
    original: &Original,
    head: &Commit,
) -> HostResult<Option<Option<Commit>>> {
    Ok(sql(
        "SELECT CASE WHEN kind IS NOT NULL THEN candidate_base END FROM task_approval_carries
         WHERE task_id = ?1 AND candidate_head = ?2 AND review_handoff_id = ?3
           AND (kind IS NOT NULL OR proof_version >= ?4)",
    )?
    .bind(task)
    .bind(head.as_str())
    .bind(original.handoff)
    .bind(BASE_UPDATE_PROOF_VERSION)
    .scalar::<Option<String>>()
    .await
    .map_err(crate::database_error)?
    .map(|base| base.as_deref().and_then(Commit::parse)))
}

/// The approval carried to `commit`, for admission: only while `commit` is the task's published head on the pull request
/// it was carried on, and the original review is still the task's latest and assessed the same objectives.
pub(crate) async fn approval(
    group: &Row,
    commit: &Commit,
) -> HostResult<Option<ReviewedPullRequest>> {
    let Some(row) = sql(
        "SELECT k.approved_head, h.receipt, h.objectives_sha256
         FROM task_approval_carries k
         JOIN task_publications p ON p.task_id = k.task_id
              AND json_extract(p.pull_request, '$.commit') = k.candidate_head
              AND json_extract(p.pull_request, '$.number') = k.pull_request
         JOIN task_handoffs h ON h.id = k.review_handoff_id AND h.task_id = k.task_id AND h.work_id = h.task_id
              AND h.commit_sha = k.approved_head AND h.objectives_sha256 = k.objectives_sha256
         JOIN task_agents a ON a.id = h.agent_id AND a.task_id = h.task_id AND a.role = 'reviewer'
         WHERE k.task_id = ?1 AND k.candidate_head = ?2 AND k.kind IS NOT NULL
           AND h.id = (SELECT max(r.id) FROM task_handoffs r WHERE r.task_id = k.task_id AND r.kind = 'review')",
    )?
    .bind(group.id)
    .bind(commit.as_str())
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    let approved: String = row.try_get(0).map_err(crate::database_error)?;
    let receipt: String = row.try_get(1).map_err(crate::database_error)?;
    let assessed: Option<String> = row.try_get(2).map_err(crate::database_error)?;
    Ok(
        verified(group, &approved, assessed.as_deref(), &receipt)?.map(|review| {
            ReviewedPullRequest {
                commit: commit.clone(),
                ..review
            }
        }),
    )
}

/// The approval of `approved` in `receipt`, when it assessed the objectives `group` has now.
pub(crate) fn verified(
    group: &Row,
    approved: &str,
    assessed: Option<&str>,
    receipt: &str,
) -> HostResult<Option<ReviewedPullRequest>> {
    let (Some(items), Some(approved), Ok(review)) = (
        group.objectives.as_deref(),
        Commit::parse(approved),
        serde_json::from_str::<Review>(receipt),
    ) else {
        return Ok(None);
    };
    if assessed != Some(digest(items)?.as_str()) {
        return Ok(None);
    }
    Ok(crate::merge::verified_review(group, &approved, review))
}

/// What an admission of a carried head must still check against GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    /// The branch the update was proven against. The same head may hold anything against another one.
    pub target_branch: String,
    /// An objective needs hosted CI, and no green results of this head were verified yet.
    pub hosted_pending: bool,
}

/// The binding of `head`, or `None` for a head with a review of its own, whose draft
/// verifies its hosted results before the review counts ([`Draft::needs_evidence`]).
pub(crate) async fn binding(task: i64, head: &Commit) -> HostResult<Option<Binding>> {
    sql(
        "SELECT k.target_branch, coalesce(k.hosted_ci IN ('pending', 'red'), 0) FROM task_approval_carries k
         WHERE k.task_id = ?1 AND k.candidate_head = ?2 AND k.kind IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM task_handoffs h
                           WHERE h.task_id = k.task_id AND h.kind = 'review' AND h.commit_sha = k.candidate_head)
         ORDER BY k.id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(head.as_str())
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| {
        Ok(Binding {
            target_branch: row.try_get(0)?,
            hosted_pending: row.try_get(1)?,
        })
    })
    .transpose()
    .map_err(crate::database_error)
}

/// Whether `head` holds a carried approval whose hosted results are not verified yet.
pub(crate) async fn hosted_pending(task: i64, head: &Commit) -> HostResult<bool> {
    Ok(binding(task, head)
        .await?
        .is_some_and(|binding| binding.hosted_pending))
}

/// Records that the hosted jobs of exactly `head` were verified, and whether CI on it was green then. Red results start a
/// repair, and a rerun that turns them green is verified again.
pub(crate) async fn hosted_verified(task: i64, head: &Commit, ci: CiOutcome) -> HostResult<()> {
    sql("UPDATE task_approval_carries SET hosted_ci = ?3
         WHERE task_id = ?1 AND candidate_head = ?2 AND hosted_ci IS NOT NULL")?
    .bind(task)
    .bind(head.as_str())
    .bind(match ci {
        CiOutcome::Green => "verified",
        CiOutcome::Red => "red",
    })
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// The original receipt behind a carried head, naming that head, for the steps that read back an earlier verdict. It
/// grants nothing: admission asks [`approval`].
pub(super) async fn verdict(task: i64, commit: &Commit) -> HostResult<Option<Review>> {
    let Some(text) = sql(
        "SELECT json_set(h.receipt, '$.commit', c.candidate_head)
         FROM task_approval_carries c JOIN task_handoffs h ON h.id = c.review_handoff_id AND h.task_id = c.task_id
         WHERE c.task_id = ?1 AND c.candidate_head = ?2 AND c.kind IS NOT NULL
         ORDER BY c.id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(commit.as_str())
    .scalar::<String>()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(store::invalid_record)
}

/// The delivery behind a published head. Syncing a push changes the checkout but creates no new delivery.
pub(crate) async fn delivered_head(task: i64, head: Commit) -> HostResult<Commit> {
    trace_pushes(task, head, Endpoint::Delivery).await
}

/// Acknowledging a fast-forward changes the saved checkout, never the original receipt.
pub(crate) async fn checkout_head(task: i64, head: Commit) -> HostResult<Commit> {
    trace_pushes(task, head, Endpoint::Checkout).await
}

enum Endpoint {
    Delivery,
    Checkout,
}

async fn trace_pushes(task: i64, head: Commit, endpoint: Endpoint) -> HostResult<Commit> {
    let mut at = head;
    let mut seen = Vec::new();
    while !seen.contains(&at) {
        let previous = sql("SELECT previous_head FROM task_approval_carries
             WHERE task_id = ?1 AND candidate_head = ?2 AND source = 'push' AND kind IS NOT NULL
               AND (NOT ?3 OR checkout_synced_at IS NULL)
             ORDER BY id DESC LIMIT 1")?
        .bind(task)
        .bind(at.as_str())
        .bind(matches!(endpoint, Endpoint::Checkout))
        .scalar::<String>()
        .await
        .map_err(crate::database_error)?;
        let Some(previous) = previous.as_deref().and_then(Commit::parse) else {
            break;
        };
        seen.push(std::mem::replace(&mut at, previous));
    }
    Ok(at)
}

/// Called under the task lock after wake. Persist the acknowledgement before sending any turn:
/// later turns may have local work of their own, and must never revisit this fast-forward.
pub(super) async fn sync_checkout(host: &dyn Host, task: i64) -> HostResult<()> {
    let Some(row) = sql("SELECT c.id, c.candidate_head FROM task_approval_carries c
         JOIN task_publications p ON p.task_id = c.task_id
             AND json_extract(p.pull_request, '$.commit') = c.candidate_head
             AND json_extract(p.pull_request, '$.number') = c.pull_request
         WHERE c.task_id = ?1 AND c.source = 'push' AND c.kind IS NOT NULL
           AND c.checkout_synced_at IS NULL ORDER BY c.id DESC LIMIT 1")?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(());
    };
    let id: i64 = row.try_get(0).map_err(crate::database_error)?;
    let head: String = row.try_get(1).map_err(crate::database_error)?;
    let published = Commit::parse(&head).ok_or_else(stale_check)?;
    // A previous push in this chain may already have reached the checkout.
    let from = checkout_head(task, published.clone()).await?;
    let instance = tasks_store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
        .ok_or_else(|| {
            Refusal::conflict(
                "tasks.instance_unavailable",
                "The task has no active Instance.",
            )
        })?;
    host.sync_task_head(instance, from, published).await?;
    sql("UPDATE task_approval_carries SET checkout_synced_at = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// A head that waits for an approval, and what the workflow says about the one before it.
struct Move {
    source: Source,
    target: Target,
    previous: Commit,
    candidate: Commit,
    pull_request: u64,
}

/// The part of a plan both sources share. Nothing here reads GitHub.
async fn plan(host: &dyn Host, group: &Row, step: Move) -> HostResult<Option<Plan>> {
    let task = group.id;
    let Some(original) = original(group).await? else {
        return Ok(None);
    };
    // A proven head is final. One that held the approval before and comes back is a rewind, never an update: the task
    // moved past it, and the event that carried it finds it published already.
    if original.head == step.candidate
        || recorded(task, &original, &step.candidate).await?.is_some()
    {
        return Ok(None);
    }
    // The approval must stand at the previous head, by its own receipt or by a carry of it.
    let published_base = if original.head == step.previous {
        original.base.clone()
    } else if let Some(Some(base)) = recorded(task, &original, &step.previous).await? {
        base
    } else {
        return Ok(None);
    };
    let Some(target_branch) = host
        .project_by_id(group.project_id)
        .await?
        .and_then(|project| project.default_branch)
    else {
        return Ok(None);
    };
    Ok(Some(Plan {
        project: group.project_id,
        pull_request: step.pull_request,
        source: step.source,
        target: step.target,
        hosted: group
            .objectives
            .as_deref()
            .is_some_and(crate::objective::needs_hosted_ci),
        update: BaseUpdate {
            approved_base: original.base.clone(),
            approved: original.head.clone(),
            published_base,
            onto: (step.source == Source::Delivery).then(|| step.previous.clone()),
            candidate: step.candidate,
            target_branch,
        },
        previous: step.previous,
        original,
    }))
}

/// The proof of `plan`, or `None` when it could not be made: nothing is recorded then and the ordinary path goes on.
pub(crate) async fn prove(host: &dyn Host, task: i64, plan: &Plan) -> Option<BaseUpdateVerdict> {
    match host
        .prove_base_update(plan.project, plan.update.clone())
        .await
    {
        Ok(verdict) => Some(verdict),
        Err(error) => {
            tracing::warn!(
                task,
                code = error.code,
                "Could not prove the pull request update; it needs a review"
            );
            None
        }
    }
}

impl Plan {
    /// Records the verdict once and answers whether the approval may move. Called with the task lock, in the transaction
    /// that moves it.
    async fn record(&self, task: i64, verdict: &BaseUpdateVerdict) -> HostResult<bool> {
        let (proof, refusal) = match verdict {
            BaseUpdateVerdict::Proven(proof) => (Some(proof), None),
            BaseUpdateVerdict::Unproven(reason) => (None, Some(*reason)),
            _ => return Ok(false),
        };
        let written = sql("INSERT INTO task_approval_carries
                (task_id, pull_request, review_handoff_id, objectives_sha256, source, approved_head, previous_head,
                 candidate_head, target_branch, kind, approved_base, candidate_base, target_head, refusal, created_at,
                 published_base, hosted_ci, proof_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(task_id, candidate_head, review_handoff_id) DO UPDATE SET
                 pull_request = excluded.pull_request, objectives_sha256 = excluded.objectives_sha256,
                 source = excluded.source, approved_head = excluded.approved_head, previous_head = excluded.previous_head,
                 target_branch = excluded.target_branch, kind = excluded.kind, approved_base = excluded.approved_base,
                 candidate_base = excluded.candidate_base, target_head = excluded.target_head, refusal = excluded.refusal,
                 created_at = excluded.created_at, published_base = excluded.published_base, hosted_ci = excluded.hosted_ci,
                 proof_version = excluded.proof_version
             WHERE task_approval_carries.kind IS NULL AND task_approval_carries.proof_version < excluded.proof_version")?
        .bind(task)
        .bind(i64::try_from(self.pull_request).map_err(store::invalid_record)?)
        .bind(self.original.handoff)
        .bind(self.original.objectives.as_str())
        .bind(self.source.as_str())
        .bind(self.original.head.as_str())
        .bind(self.previous.as_str())
        .bind(self.update.candidate.as_str())
        .bind(self.update.target_branch.as_str())
        .bind(proof.map(|proof| proof.kind.as_str()))
        .bind(proof.map(|proof| proof.approved_base.as_str()))
        .bind(proof.map(|proof| proof.candidate_base.as_str()))
        .bind(proof.map(|proof| proof.target.as_str()))
        .bind(refusal)
        .bind(tasks_store::ts(Utc::now()))
        .bind(self.update.published_base.as_str())
        .bind((self.hosted && proof.is_some()).then_some("pending"))
        .bind(BASE_UPDATE_PROOF_VERSION)
        .statement()
        .await
        .map_err(crate::database_error)?;
        if written.rows_affected() != 1 {
            return Ok(false);
        }
        tracing::info!(
            task,
            pr = self.pull_request,
            review = self.original.handoff,
            from = self.previous.as_str(),
            to = self.update.candidate.as_str(),
            refusal,
            "Compared an approved pull request head with its update"
        );
        Ok(proof.is_some())
    }
}

/// Nothing holds the task, and its pull request can still take a commit. A question about the published head's hosted CI
/// holds nothing: updating the branch is one answer to it, and the new head's checks are judged anew.
fn unheld(group: &Row) -> bool {
    group.parent_id.is_none()
        && !crate::pulls::blocked(group)
        && group.merged_at.is_none()
        && group.ended_at.is_none()
}

/// No other round, publication or migrated record is involved.
fn settled(workflow: &Workflow) -> bool {
    let review = &workflow.review;
    workflow.merge_round.is_none()
        && workflow.publish_operation.is_none()
        && !workflow.is_interactive_editing()
        && workflow.gate.is_none()
        && !review.held
        && !review.needs_parent_check
        && review.delivery.is_none()
        && review.restore.is_none()
        && review.migrated.is_none()
        && review.migrated_delivery.is_none()
}

/// Attention holds that an idle red-CI-only repair round can clear on a proven base-branch push: none (including
/// owner-only flags, which `hold()` ignores), hosted-CI questions, a held `review_limit` on this red-CI round, or a
/// failed wake for the unneeded repair round.
fn red_ci_unheld(group: &Row, workflow: &Workflow) -> bool {
    group.parent_id.is_none()
        && group.merged_at.is_none()
        && group.ended_at.is_none()
        && match group.hold() {
            None => true,
            Some(attention) => {
                crate::pulls::asked(group)
                    || (workflow.review.held && attention.reason == AttentionReason::ReviewLimit)
                    || attention.reason == AttentionReason::WakeFailed
            }
        }
}

/// Whether `workflow` waits in an undispatched red-CI-only repair round for `published` that a clean update from the
/// target branch can replace with a fresh CI evaluation.
async fn idle_red_ci_push(
    task: i64,
    group: &Row,
    workflow: &Workflow,
    published: &Commit,
    draft_state: PullDraftState,
) -> HostResult<bool> {
    if red_ci_candidate(workflow).as_ref() != Some(published)
        || !tasks::status_of(group)?.active()
        || !red_ci_unheld(group, workflow)
        || workflow.merge_round.is_some()
        || workflow.is_interactive_editing()
        || !workflow.review.guidance.is_empty()
        || workflow.review.needs_parent_check
        || workflow.review.migrated.is_some()
        || workflow.review.migrated_delivery.is_some()
        || workflow
            .feedback_source
            .as_deref()
            .is_some_and(|source| source != FeedbackSource::Checks(published.clone()).key())
        || workflow
            .gate
            .as_ref()
            .is_some_and(|gate| gate.kind != GateKind::PostPublishAttention)
        || (draft_state == PullDraftState::Draft && !workflow.allows_red_ci_draft(group, published))
        || (draft_state == PullDraftState::Ready
            && !crate::maintenance::settings::auto_merge(group.project_id).await?)
        || tasks_store::teardown(task).await?.is_some()
    {
        return Ok(false);
    }
    let Step::Agent(ActiveAgent {
        id,
        candidate: None,
        turn: Turn::Pending { request_id, .. },
        ..
    }) = &workflow.step
    else {
        return Ok(false);
    };
    Ok(!crate::roles::dispatched(*id, *request_id).await?)
}

/// The published delivery whose reviewer waits to be asked, when it repairs an approved head and nothing else.
async fn delivery_plan(
    host: &dyn Host,
    task: i64,
    workflow: &Workflow,
) -> HostResult<Option<Plan>> {
    let Step::Agent(ActiveAgent {
        id,
        candidate: Some(candidate),
        turn: Turn::Pending { request_id, .. },
        review_dispatch,
        ..
    }) = &workflow.step
    else {
        return Ok(None);
    };
    if !settled(workflow)
        // Someone steered this round, so its reviewer has more to judge than the commit.
        || !workflow.review.guidance.is_empty()
        || !workflow.review.draft.as_ref().is_some_and(|draft| {
            draft.head == *candidate && !draft.reviewed && !draft.ready
        })
    {
        return Ok(None);
    }
    // Feedback and a rejected commit have no approved head to repair, and one without a readable verdict proves none.
    let Ok(Some(previous)) = prior_approved(task, workflow).await else {
        return Ok(None);
    };
    // A reviewer that may already work keeps its turn.
    for request in std::iter::once(*request_id).chain(*review_dispatch) {
        if crate::roles::dispatched(*id, request).await? {
            return Ok(None);
        }
    }
    let group = tasks::find(task).await?;
    let Some(pull) = publish::pull_request(task)
        .await?
        .filter(|pull| unheld(&group) && pull.commit == *candidate)
    else {
        return Ok(None);
    };
    let step = Move {
        source: Source::Delivery,
        target: Target::Waiting,
        previous,
        candidate: candidate.clone(),
        pull_request: pull.number,
    };
    plan(host, &group, step).await
}

/// Before a reviewer is asked: carries the approval to the published delivery when it is only a clean update. The review
/// then counts as given, and the head waits for its own CI as any reviewed draft does. Called with the task lock.
pub(super) async fn delivered(host: &dyn Host, task: i64, workflow: &Workflow) -> HostResult<bool> {
    let Some(planned) = delivery_plan(host, task, workflow).await? else {
        return Ok(false);
    };
    let Some(verdict) = prove(host, task, &planned).await else {
        return Ok(false);
    };
    tasks::transaction(async {
        let Some(mut current) = store::workflow(task).await? else {
            return Ok(false);
        };
        if delivery_plan(host, task, &current).await?.as_ref() != Some(&planned)
            || !planned.record(task, &verdict).await?
        {
            return Ok(false);
        }
        // No reviewer is asked. `hosted_ci` of the carry keeps the requirement for hosted results.
        if let Some(draft) = &mut current.review.draft {
            draft.reviewed = true;
            draft.needs_evidence = false;
        }
        store::save(task, &current).await?;
        changed(task).await?;
        Ok(true)
    })
    .await
}

/// The approval that may move to `head`, which GitHub shows on the task's pull request in place of the published head,
/// while the task only waits on that pull request or waits in an idle, undispatched red-CI-only repair round.
pub(crate) async fn pushed(
    host: &dyn Host,
    task: i64,
    number: u64,
    head: &Commit,
    draft_state: PullDraftState,
) -> HostResult<Option<Plan>> {
    let Some(pull) = publish::pull_request(task)
        .await?
        .filter(|pull| pull.number == number && pull.commit != *head)
    else {
        return Ok(None);
    };
    let Some(workflow) = store::workflow(task).await? else {
        return Ok(None);
    };
    let group = tasks::find(task).await?;
    let target = if settled(&workflow) && unheld(&group) {
        let reviewed =
            workflow.review.draft.as_ref().map(|draft| {
                draft.head == pull.commit && draft.reviewed && draft.rejection.is_none()
            });
        let waits = match &workflow.step {
            Step::Approved(commit) => {
                *commit == pull.commit
                    && reviewed.unwrap_or(true)
                    && !feedback::pending(task).await?
            }
            // Reviewed, and the review counts once CI on the head is green.
            Step::Agent(active) => {
                active.candidate.as_ref() == Some(&pull.commit) && reviewed == Some(true)
            }
            _ => false,
        };
        if !waits {
            return Ok(None);
        }
        Target::Waiting
    } else if idle_red_ci_push(task, &group, &workflow, &pull.commit, draft_state).await? {
        Target::RedCiRepair(draft_state)
    } else {
        return Ok(None);
    };
    let step = Move {
        source: Source::Push,
        target,
        previous: pull.commit,
        candidate: head.clone(),
        pull_request: number,
    };
    plan(host, &group, step).await
}

/// Moves the approval and the publication to the pushed head, or records why not. The pull request keeps its draft
/// status, nothing recorded about CI on the earlier head counts for this one, and an idle red-CI-only repair round is
/// cleared without resetting the consecutive red-CI round counter until fresh CI turns green. Called with the task
/// lock, once the caller read the pull request again.
pub(crate) async fn settle_pushed(
    host: &Arc<dyn Host>,
    task: i64,
    planned: &Plan,
    verdict: &BaseUpdateVerdict,
    draft_state: PullDraftState,
) -> HostResult<Option<SettledPush>> {
    let head = &planned.update.candidate;
    let settled = tasks::transaction(async {
        if pushed(&**host, task, planned.pull_request, head, draft_state)
            .await?
            .as_ref()
            != Some(planned)
            || !planned.record(task, verdict).await?
        {
            return Ok(None);
        }
        let (Some(mut workflow), Some(mut pull)) = (
            store::workflow(task).await?,
            publish::pull_request(task).await?,
        ) else {
            return Ok(None);
        };
        pull.commit = head.clone();
        publish::moved(task, &pull).await?;
        let cleared_red_ci = match planned.target {
            Target::Waiting => {
                match &mut workflow.step {
                    Step::Approved(commit) => *commit = head.clone(),
                    Step::Agent(active) => active.candidate = Some(head.clone()),
                    _ => return Err(stale_check()),
                }
                if let Some(draft) = &mut workflow.review.draft {
                    draft.head = head.clone();
                    draft.ci = None;
                    draft.needs_evidence = false;
                }
                store::save(task, &workflow).await?;
                changed(task).await?;
                false
            }
            Target::RedCiRepair(live_draft) => {
                let group = tasks::find(task).await?;
                let Step::Agent(active) = &workflow.step else {
                    return Err(stale_check());
                };
                store::state(active.id, AgentState::Done).await?;
                let checks_key = FeedbackSource::Checks(planned.previous.clone()).key();
                feedback::complete(task, &checks_key).await?;
                if workflow.feedback_source.as_deref() == Some(checks_key.as_str()) {
                    workflow.feedback_source = None;
                    workflow.feedback_base = None;
                }
                crate::retries::done(task, crate::retries::RetryKind::TurnDispatch).await?;
                crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
                if group.hold().is_some() {
                    tasks_store::clear(task, Utc::now()).await?;
                }
                tasks_store::clear_admission_refusal(task).await?;
                workflow.check_failures = 0;
                workflow.last_failed_check_commit = None;
                workflow.same_failed_commit_streak = 0;
                workflow.setup_recoveries = None;
                workflow.instruction = None;
                if live_draft == PullDraftState::Ready {
                    workflow.preserve_pr_body = false;
                }
                workflow.review.restore = None;
                workflow.review.red_ci_ready = None;
                workflow.review.draft = workflow.uses_managed_draft(&group).then(|| Draft {
                    head: head.clone(),
                    needs_evidence: false,
                    ci: None,
                    reviewed: true,
                    rejection: None,
                    ready: live_draft == PullDraftState::Ready,
                    update_body: false,
                });
                Box::pin(accept(&group, &mut workflow, head.clone())).await?;
                store::save(task, &workflow).await?;
                // The pushed head is published already, so any non-CI feedback waiting behind the red-CI gate
                // opens its gate now instead of waiting for a future publication.
                gate::next_feedback(task).await?;
                changed(task).await?;
                true
            }
        };
        Ok(Some((pull, cleared_red_ci)))
    })
    .await?;
    let Some((pull_request, cleared_red_ci)) = settled else {
        return Ok(None);
    };
    let waits_on_pull_request = if cleared_red_ci {
        let waits = waits_on_pull_request(task).await?;
        if waits {
            crate::wake::retire_if_idle(host, task).await?;
        }
        waits
    } else {
        false
    };
    Ok(Some(SettledPush {
        pull_request,
        cleared_red_ci,
        waits_on_pull_request,
    }))
}

/// Where a carried head's approval comes from, as the evidence of its revision shows it, and when it was carried.
pub(crate) async fn evidence(task: i64, commit: &str) -> HostResult<Option<(String, String)>> {
    sql(
        "SELECT 'Approval of ' || c.approved_head || ' (review handoff ' || c.review_handoff_id || ') carried from '
                || c.previous_head || ' over a clean ' || c.kind || ' of ' || c.target_branch || ' at '
                || c.candidate_base, c.created_at
         FROM task_approval_carries c
         WHERE c.task_id = ?1 AND lower(c.candidate_head) = lower(?2) AND c.kind IS NOT NULL
         ORDER BY c.id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(commit)
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .transpose()
    .map_err(crate::database_error)
}
