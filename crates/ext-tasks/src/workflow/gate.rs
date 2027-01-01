//! The gates of a manual task (`task/step`): after each step the workflow already holds the turn or publication
//! autopilot would go on with, and [`Gate`] keeps it from going out until `task:step` releases or replaces it. So both
//! modes run the same prompts, receipts, checks and publication.
//!
//! An annotation batch's task has an edit loop of its own ([`super::InteractiveWorkflow`]) and no gates.

use super::{
    ActiveAgent, AgentState, DateTime, Host, HostResult, OperationStatus, Pins, Refusal, Review,
    Role, Row, SetupRecoveries, Step, TaskObjective, TaskStatus, Turn, Utc, Workflow, changed,
    context, prior_approved, prompt, queue, queue_repair, store,
};
use crate::{
    SLUG, feedback,
    interventions::{self, Kind, Subject},
    model::{AttentionReason, GateKind},
    publish,
    receipt::Finding,
    store::{self as tasks_store, summary::AgentLink},
    task_checks, tasks, wake,
};
use orbit_proto::{conn::DeliveredAgent, instance_check::Commit};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// How long a task waits at a gate on an awake task instance before it parks by itself.
pub(crate) const IDLE: Duration = Duration::from_mins(10);

/// How long a task waits at `post_publish_attention` on an awake task instance before it parks by itself.
pub(crate) const POST_PUBLISH_IDLE: Duration = Duration::from_mins(30);

/// The longest `guidance` or `override_reason` of a step.
const TEXT_MAX: usize = 16_000;

/// Whether the task's owner should be told again when its sleeping task instance wakes at a gate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WakeNotice {
    /// No deferred wake, failed wake, or park has occurred for this gate.
    #[default]
    None,
    /// A wake was deferred, failed, or the gate parked; tell the owner once the task instance wakes.
    Pending,
    /// The task instance woke after being deferred, failing, or parking at this timestamp.
    Woken(DateTime<Utc>),
}

impl WakeNotice {
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    fn woken_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Woken(at) => Some(*at),
            Self::None | Self::Pending => None,
        }
    }
}

/// The step a manual task waits at, and what its caller decides on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Gate {
    pub kind: GateKind,
    since: DateTime<Utc>,
    /// Since when the task instance has been idle at the gate: a wake or an edit starts it again.
    idle_since: DateTime<Utc>,
    /// The task instance still has to wake for this gate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wake: bool,
    /// Whether a deferred, failed, or parked gate should tell the owner once awake, and when it last did.
    #[serde(default, skip_serializing_if = "WakeNotice::is_none")]
    wake_notice: WakeNotice,
    /// The caller explicitly parked this gate via `task:park` to release its owner's slot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    parked_by_user: bool,
    /// The failure, conflict or request that reached the published pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate: Option<Commit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diff: Option<Diff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check: Option<CheckOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<Verdict>,
    /// The objectives changed so that the check no longer covers them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    check_outdated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Diff {
    files: u64,
    additions: u64,
    deletions: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CheckOutcome {
    status: String,
    exit_code: Option<i64>,
    summary: String,
}

impl CheckOutcome {
    pub(super) fn of(check: &task_checks::Observation, summary: &str) -> Self {
        Self {
            status: check.status.clone(),
            exit_code: check.exit_code,
            summary: summary.to_owned(),
        }
    }

    /// Whether the commit may go on. A missing Project command alone does not stop it.
    fn clean(&self) -> bool {
        task_checks::settled_clean(&self.status, self.exit_code)
    }

    fn unconfigured(&self) -> bool {
        self.status == task_checks::UNCONFIGURED
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Verdict {
    handoff: i64,
    /// The digest of the objectives the review assessed.
    #[serde(default)]
    objectives: String,
    approved: bool,
    findings: Vec<Finding>,
}

impl Verdict {
    /// The verdict of `review`, handed in just now for `objectives`.
    pub(super) fn of(
        handoff: i64,
        review: &Review,
        objectives: Option<&[TaskObjective]>,
    ) -> HostResult<Self> {
        Ok(Self {
            handoff,
            objectives: super::carry::digest(objectives.unwrap_or_default())?,
            approved: matches!(review, Review::Approved { .. }),
            findings: review.findings().to_vec(),
        })
    }
}

impl Gate {
    async fn new(task: i64, kind: GateKind, candidate: Option<Commit>) -> HostResult<Box<Self>> {
        let now = Utc::now();
        let diff = store::agents(task, None)
            .await?
            .iter()
            .rfind(|agent| agent.role() == Role::Implementer)
            .and_then(|agent| agent.line_diff.as_ref())
            .map(|diff| Diff {
                files: diff.files,
                additions: diff.additions,
                deletions: diff.deletions,
            });
        Ok(Box::new(Self {
            kind,
            since: now,
            idle_since: now,
            wake: false,
            wake_notice: WakeNotice::None,
            parked_by_user: false,
            detail: None,
            candidate,
            diff,
            check: None,
            review: None,
            check_outdated: false,
        }))
    }

    pub(super) async fn implemented(
        task: i64,
        candidate: Commit,
        check: CheckOutcome,
    ) -> HostResult<Box<Self>> {
        let mut gate = Self::new(task, GateKind::ImplementFinished, Some(candidate)).await?;
        gate.check = Some(check);
        Ok(gate)
    }

    pub(super) async fn reviewed(
        task: i64,
        candidate: Commit,
        verdict: Verdict,
    ) -> HostResult<Box<Self>> {
        Self::reviewed_with_detail(task, candidate, verdict, None).await
    }

    pub(super) async fn reviewed_with_detail(
        task: i64,
        candidate: Commit,
        verdict: Verdict,
        detail: Option<&str>,
    ) -> HostResult<Box<Self>> {
        let mut gate = Self::new(task, GateKind::ReviewFinished, Some(candidate)).await?;
        gate.check =
            task_checks::observation(task, task, gate.candidate.as_ref().expect("set just above"))
                .await?
                .map(|check| CheckOutcome::of(&check, &check.summary));
        gate.review = Some(verdict);
        gate.detail = detail
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(orbit_redact::redact_credentials);
        Ok(gate)
    }

    /// `detail` is what GitHub or the caller reported about the published head `candidate`.
    pub(super) async fn published(
        task: i64,
        candidate: Commit,
        detail: String,
    ) -> HostResult<Box<Self>> {
        let mut gate = Self::new(task, GateKind::PostPublishAttention, Some(candidate)).await?;
        gate.wake = true;
        gate.detail = Some(orbit_redact::redact_credentials(&detail));
        Ok(gate)
    }

    /// The steps the caller can take now, for the task's `objectives` as they are.
    fn actions(&self, objectives: Option<&[TaskObjective]>) -> HostResult<Vec<Action>> {
        let mut actions = vec![Action::Implement];
        match self.kind {
            GateKind::ImplementFinished if self.checked() => actions.push(Action::Review),
            GateKind::ReviewFinished if self.checked() && self.reviewed_for(objectives)? => {
                actions.push(Action::Publish);
            }
            _ => {}
        }
        Ok(actions)
    }

    /// Whether the verdict was given for `objectives` as they are now, with their titles and notes. Without that nobody
    /// reviewed the commit for them, so an override would have no findings to override.
    fn reviewed_for(&self, objectives: Option<&[TaskObjective]>) -> HostResult<bool> {
        let Some(review) = &self.review else {
            return Ok(false);
        };
        Ok(review.objectives == super::carry::digest(objectives.unwrap_or_default())?)
    }

    /// How long this gate stays awake without activity before automatic idle parking.
    fn idle_limit(&self) -> Duration {
        match self.kind {
            GateKind::PostPublishAttention => POST_PUBLISH_IDLE,
            GateKind::ImplementFinished | GateKind::ReviewFinished => IDLE,
        }
    }

    /// Whether the check of the objectives as they are now lets the commit go on.
    fn checked(&self) -> bool {
        !self.check_outdated && self.check.as_ref().is_some_and(CheckOutcome::clean)
    }
}

impl Workflow {
    /// Whether the task pauses at exception gates. An annotation batch's task edits in turns of its own instead,
    /// and a merge that landed already leaves nothing to decide.
    pub(super) fn stepped(&self, group: &Row) -> bool {
        group.mode.is_manual() && self.interactive.is_none() && group.merged_at.is_none()
    }

    /// Whether the workflow uses managed draft pull requests with parallel hosted CI and independent review.
    /// Both `autopilot` and exception-gated `manual` tasks do; annotation edit-loop tasks and merged tasks do not.
    pub(super) fn uses_managed_draft(&self, group: &Row) -> bool {
        self.interactive.is_none() && group.merged_at.is_none()
    }

    /// Whether the workflow can accept new objectives, subject to pending retries.
    fn quiet(&self) -> bool {
        self.publish_operation.is_none()
            && match &self.step {
                Step::Agent(active) => {
                    // A failed review is taken up again for the objectives its commit was checked against.
                    self.gate.is_some()
                        || (active.candidate.is_none()
                            && matches!(active.turn, Turn::Accepted { terminal: true, .. }))
                }
                // A delivery that waits for `task:finish` was accepted for the objectives as they are.
                Step::InteractiveIdle { candidate, .. } => candidate.is_none(),
                // A check that has not started yet goes out for the objectives it was asked for.
                Step::Checking { .. } => false,
                Step::Approved(_) => self.gate.is_some(),
            }
    }
}

// ---- tasks of the previous Hub ----

/// What the implementer does next in a task whose edit loop stopped without a delivery.
const CONTINUE_INSTRUCTION: &str =
    "Continue the requested work from what is on the task branch and deliver it.";

/// When a task moves to the gates, which says who starts the check of the delivery it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Adoption {
    /// The Hub starts: its recovery, which runs next, starts the check.
    Startup,
    /// A follow-up settled while the Hub runs: whoever settled it starts the check, as after any delivery.
    Settled,
}

/// Moves `workflow` from the edit loop the previous Hub gave every interactive task to the gates, keeping what it
/// holds: a turn, check, review or publication under way goes on and ends at its gate, a delivery that waited for
/// `task:finish` is checked, and a loop that waits without one pauses with the next implementer turn held. Only an
/// annotation batch's task keeps its loop. Answers whether anything changed.
pub(super) async fn adopt(
    task: i64,
    workflow: &mut Workflow,
    adoption: Adoption,
) -> HostResult<bool> {
    let group = &tasks::find(task).await?;
    if workflow.interactive.is_none()
        || !group.mode.is_manual()
        || group.merged_at.is_some()
        || group.objectives.is_none()
        || crate::annotation::created_task(group.id).await?
    {
        return Ok(false);
    }
    match &workflow.step {
        // Conn may have the follow-up, whose text only its caller knows: `task:turn` settles it first, and its end comes
        // back here.
        Step::Agent(ActiveAgent {
            turn: Turn::Pending { prompt: None, .. },
            ..
        }) => return Ok(false),
        Step::InteractiveIdle {
            candidate: Some(delivery),
            ..
        } => {
            let handoff = delivery.handoff;
            workflow.step = Step::Checking {
                handoff,
                commit: delivery.commit.clone(),
                operation: None,
                corrected: false,
            };
            if adoption == Adoption::Startup {
                // The Hub's recovery starts the check, as it does after a setup failure; none is spent.
                workflow.setup_recoveries = Some(SetupRecoveries { handoff, count: 0 });
            }
        }
        Step::InteractiveIdle {
            candidate: None, ..
        } => {
            *workflow =
                Box::pin(queue(group, Role::Implementer, None, CONTINUE_INSTRUCTION)).await?;
            workflow.gate = Some(Gate::new(group.id, GateKind::ImplementFinished, None).await?);
        }
        Step::Agent(_) | Step::Checking { .. } | Step::Approved(_) => {}
    }
    workflow.interactive = None;
    Ok(true)
}

/// [`adopt`] for every open task, as the Hub starts and before anything resumes.
pub(crate) async fn adopt_all(host: &dyn Host) -> HostResult<()> {
    for task in store::active_workflows().await? {
        if store::workflow(task)
            .await?
            .is_none_or(|workflow| workflow.interactive.is_none())
        {
            continue;
        }
        let _lock = host.lock(SLUG, &task.to_string()).await?;
        tasks::transaction(async {
            let Some(mut workflow) = store::workflow(task).await? else {
                return Ok(());
            };
            if adopt(task, &mut workflow, Adoption::Startup).await? {
                store::save(task, &workflow).await?;
                changed(task).await?;
            }
            Ok(())
        })
        .await?;
    }
    Ok(())
}

// ---- reads ----

/// `manual_gate_context` of a task paused at a gate. It names agents and threads, never a prompt.
pub(super) fn view(
    task: &Row,
    workflow: &Workflow,
    agents: &[AgentLink],
) -> HostResult<Option<Value>> {
    let Some(gate) = &workflow.gate else {
        return Ok(None);
    };
    let next = match &workflow.step {
        Step::Agent(active) => agents.iter().find(|agent| agent.id == active.id),
        _ => None,
    };
    let environment = agents
        .iter()
        .rev()
        .find_map(|agent| agent.environment_id.as_deref());
    Ok(Some(json!({
        "gate": gate.kind,
        "since": gate.since,
        "detail": gate.detail,
        "candidate_commit": gate.candidate,
        "diff": gate.diff,
        "check": gate.check,
        "review": gate.review.as_ref().map(|review| json!({
            "verdict": if review.approved { "approved" } else { "changes_requested" },
            "findings": review.findings,
        })),
        "environment_id": environment,
        "next_turn": next.map(|agent| json!({
            "role": agent.role,
            "agent_id": agent.id,
            "thread_id": agent.conversation_id,
        })),
        "actions": gate.actions(task.objectives.as_deref())?,
    })))
}

/// A gate as the task's owner is told it.
#[derive(Debug, Clone)]
pub(crate) struct Paused {
    pub kind: GateKind,
    pub since: DateTime<Utc>,
    /// Whether this gate still expects an initial automatic wake.
    pub wake: bool,
    /// When a deferred, failed, or parked task instance last woke at this gate.
    pub woken_at: Option<DateTime<Utc>>,
    /// Whether its check lets the commit go on.
    pub check_clean: Option<bool>,
    /// Whether that check had no Project command to run.
    pub check_unconfigured: bool,
    pub approved: Option<bool>,
    /// The redacted failure, conflict or request recorded for a published pull request gate.
    pub detail: Option<String>,
}

/// An agent turn that Conn accepted and whose run goes on. One that ended and waits for its thread to settle is no such turn.
#[derive(Debug, Clone)]
pub(crate) struct RunningTurn {
    pub run_id: String,
    pub role: Role,
    pub last_progress_at: DateTime<Utc>,
}

/// The agent of the step a task is at, whose run Conn accepted.
#[derive(Debug, Clone)]
pub(crate) struct AcceptedTurn {
    pub agent: i64,
    pub run_id: String,
    /// Orbit ended the turn: it was decided, or given up.
    pub terminal: bool,
}

/// Where the workflow of a task stands, for its owner.
#[derive(Debug, Default)]
pub(crate) struct Standing {
    pub gate: Option<Box<Paused>>,
    /// The commit in check, in review, approved or decided on.
    pub commit: Option<Commit>,
    pub turn: Option<RunningTurn>,
    pub accepted: Option<AcceptedTurn>,
    /// The task is in the edit loop of an annotation batch, which has no gates.
    pub edits: bool,
}

/// Reads where `task` stands. A task without a readable workflow stands nowhere.
pub(crate) async fn standing(task: i64) -> HostResult<Standing> {
    let Some((_, workflow)) = store::workflows(&[task]).await?.pop() else {
        return Ok(Standing::default());
    };
    let held = match &workflow.step {
        Step::Agent(active) => active.candidate.as_ref(),
        Step::Checking { commit, .. } | Step::Approved(commit) => Some(commit),
        Step::InteractiveIdle { candidate, .. } => candidate.as_ref().map(|c| &c.commit),
    };
    let turn = match &workflow.step {
        Step::Agent(ActiveAgent {
            candidate,
            turn:
                Turn::Accepted {
                    run_id,
                    terminal: false,
                    ended: false,
                    accepted_at,
                    last_progress_at,
                    ..
                },
            ..
        }) => last_progress_at
            .or(*accepted_at)
            .map(|last_progress_at| RunningTurn {
                run_id: run_id.clone(),
                role: if candidate.is_some() {
                    Role::Reviewer
                } else {
                    Role::Implementer
                },
                last_progress_at,
            }),
        _ => None,
    };
    let accepted = match &workflow.step {
        Step::Agent(ActiveAgent {
            id,
            turn: Turn::Accepted {
                run_id, terminal, ..
            },
            ..
        }) => Some(AcceptedTurn {
            agent: *id,
            run_id: run_id.clone(),
            terminal: *terminal,
        }),
        _ => None,
    };
    let gate = workflow.gate.as_deref();
    Ok(Standing {
        commit: gate
            .and_then(|gate| gate.candidate.as_ref())
            .or(held)
            .cloned(),
        gate: gate.map(|gate| {
            Box::new(Paused {
                kind: gate.kind,
                since: gate.since,
                wake: gate.wake,
                woken_at: gate.wake_notice.woken_at(),
                check_clean: gate.check.as_ref().map(CheckOutcome::clean),
                check_unconfigured: gate.check.as_ref().is_some_and(CheckOutcome::unconfigured),
                approved: gate.review.as_ref().map(|review| review.approved),
                detail: gate.detail.clone(),
            })
        }),
        turn,
        accepted,
        edits: workflow.interactive.is_some(),
    })
}

/// The accepted turn `turn` of a task titled `title`, as its owner is told it: where it runs in Conn.
pub(crate) async fn delivered_agent(
    turn: &AcceptedTurn,
    title: &str,
) -> HostResult<Option<DeliveredAgent>> {
    let agent = store::agent(turn.agent).await?;
    let role = agent.role();
    Ok(agent
        .environment_id
        .zip(agent.conversation_id)
        .map(|(environment_id, thread_id)| DeliveredAgent {
            environment_id,
            thread_id,
            run_id: turn.run_id.clone(),
            role: role.as_str().to_owned(),
            title: format!("{} · {title}", role.label()),
        }))
}

/// The prompt of the turn the gate holds, for an authorized read of the task.
pub(crate) async fn held_prompt(task: i64) -> HostResult<Option<String>> {
    Ok(store::workflow(task)
        .await?
        .filter(|workflow| workflow.gate.is_some())
        .and_then(|workflow| match workflow.step {
            Step::Agent(ActiveAgent {
                turn: Turn::Pending { prompt, .. },
                ..
            }) => prompt,
            _ => None,
        }))
}

pub(crate) async fn paused(task: i64) -> HostResult<bool> {
    Ok(store::workflow(task)
        .await?
        .is_some_and(|workflow| workflow.gate.is_some()))
}

/// Whether `task` is paused at a manual gate with at least one callable `task:step` action.
pub(crate) async fn step_available(task: &Row) -> HostResult<bool> {
    if !task.mode.is_manual() || !tasks::status_of(task)?.active() || task.merged_at.is_some() {
        return Ok(false);
    }
    let Some(workflow) = store::workflow(task.id).await? else {
        return Ok(false);
    };
    let Some(gate) = workflow.gate else {
        return Ok(false);
    };
    Ok(gate
        .actions(task.objectives.as_deref())?
        .into_iter()
        .any(|action| action != Action::Implement || task.owner.is_some()))
}

/// The refusal of `task:start` at a gate, whatever step the gate holds. A wake that failed there is still retried by it.
pub(crate) async fn refuse_start(task: &Row) -> HostResult<()> {
    if !wake::flagged(task) && paused(task.id).await? {
        return Err(Refusal::conflict(
            "tasks.manual_gate",
            "The task is paused at a gate. Use task:step to choose its next step.",
        ));
    }
    Ok(())
}

// ---- parking ----

/// Why a park of a manual task is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkReason {
    /// The gate has been idle for [`IDLE`].
    Idle(DateTime<Utc>),
    /// `task:park`.
    Asked,
}

/// Whether nothing of the task runs, so its task instance may park for `reason`.
pub(crate) async fn parks(host: &dyn Host, task: i64, reason: ParkReason) -> HostResult<bool> {
    let Some(workflow) = store::workflow(task).await? else {
        return Ok(false);
    };
    if let ParkReason::Idle(now) = reason {
        let due = workflow
            .gate
            .as_ref()
            .filter(|gate| !gate.wake)
            .is_some_and(|gate| {
                (now - gate.idle_since)
                    .to_std()
                    .is_ok_and(|idle| idle >= gate.idle_limit())
            });
        if !due {
            return Ok(false);
        }
    }
    let running = async |id| {
        Ok::<_, Refusal>(match id {
            Some(id) => host
                .operation(id)
                .await?
                .is_some_and(|op| op.status == OperationStatus::Running),
            None => false,
        })
    };
    if running(workflow.publish_operation).await? {
        return Ok(false);
    }
    if workflow.gate.is_some() {
        return Ok(true);
    }
    Ok(match &workflow.step {
        Step::Agent(active) => matches!(active.turn, Turn::Accepted { terminal: true, .. }),
        // A check that waits to start is about to run, unless it stopped for a person.
        Step::Checking {
            operation: None, ..
        } => tasks::find(task).await?.hold().is_some(),
        Step::Checking { operation, .. } => !running(*operation).await?,
        Step::Approved(commit) => {
            publish::already_published(task, commit).await?
                && !workflow.draft_needs_body_update(commit)
        }
        Step::InteractiveIdle { .. } => true,
    })
}

/// The tasks whose gate has been idle for its limit ([`IDLE`], or [`POST_PUBLISH_IDLE`] at `post_publish_attention`) at `now`.
pub(crate) async fn idle(now: DateTime<Utc>) -> HostResult<Vec<i64>> {
    let mut idle = Vec::new();
    for row in tasks_store::sql(
        "SELECT w.task_id, json_extract(w.state, '$.gate.idle_since'), json_extract(w.state, '$.gate.kind')
         FROM task_workflows w
         JOIN tasks t ON t.id = w.task_id
         WHERE t.ended_at IS NULL AND json_extract(w.state, '$.gate.idle_since') IS NOT NULL
         ORDER BY w.task_id",
    )?
    .select()
    .await
    .map_err(crate::database_error)?
    {
        let since: String = row.try_get(1).map_err(crate::database_error)?;
        let kind: Option<String> = row.try_get(2).map_err(crate::database_error)?;
        let limit = if kind.as_deref() == Some(GateKind::PostPublishAttention.as_str()) {
            POST_PUBLISH_IDLE
        } else {
            IDLE
        };
        let since = tasks_store::parse_time(&since)?;
        if (now - since).to_std().is_ok_and(|for_| for_ >= limit) {
            idle.push(row.try_get(0).map_err(crate::database_error)?);
        }
    }
    Ok(idle)
}

/// Marks the current gate to tell the task's owner once its task instance wakes, in the caller's transaction.
pub(crate) async fn note_wake_waiting(task: i64) -> HostResult<()> {
    if let Some(mut workflow) = store::workflow(task).await?
        && let Some(gate) = &mut workflow.gate
        && !matches!(gate.wake_notice, WakeNotice::Pending)
    {
        gate.wake_notice = WakeNotice::Pending;
        store::save(task, &workflow).await?;
    }
    Ok(())
}

/// Keep the gate and its held step, but stop asking for a wake in the caller's transaction.
pub(crate) async fn clear_wake(task: i64) -> HostResult<()> {
    if let Some(mut workflow) = store::workflow(task).await?
        && let Some(gate) = &mut workflow.gate
    {
        gate.wake = false;
        gate.wake_notice = WakeNotice::Pending;
        store::save(task, &workflow).await?;
    }
    Ok(())
}

/// The task instance is awake for the gate now: its idle time starts again, in the caller's transaction.
pub(crate) async fn touch_in_tx(task: i64) -> HostResult<()> {
    if let Some(mut workflow) = store::workflow(task).await?
        && let Some(gate) = &mut workflow.gate
    {
        gate.idle_since = Utc::now();
        gate.wake = false;
        gate.wake_notice = WakeNotice::None;
        gate.parked_by_user = false;
        store::save(task, &workflow).await?;
    }
    Ok(())
}

/// The task instance is awake for the gate now: its idle time starts again.
pub(crate) async fn touch(task: i64) -> HostResult<()> {
    tasks::transaction(touch_in_tx(task)).await
}

/// Refresh a gate after a wake in the caller's transaction without announcing it yet.
/// When a wake was deferred, failed, or parked, record the wake timestamp so the caller's
/// `workflow::changed` delivers a wake-ready follow-up once attention and wake flags settle.
pub(crate) async fn record_woken(task: i64) -> HostResult<()> {
    if let Some(mut workflow) = store::workflow(task).await?
        && let Some(gate) = &mut workflow.gate
    {
        let now = Utc::now();
        gate.idle_since = now;
        gate.wake = false;
        gate.parked_by_user = false;
        if matches!(gate.wake_notice, WakeNotice::Pending) {
            gate.wake_notice = WakeNotice::Woken(now);
        }
        store::save(task, &workflow).await?;
    }
    Ok(())
}

/// Refresh a gate after a wake and observe deliveries in one transaction.
#[cfg(test)]
pub(crate) async fn woken(task: i64) -> HostResult<()> {
    Box::pin(tasks::transaction(async {
        if store::workflow(task)
            .await?
            .is_some_and(|workflow| workflow.gate.is_some())
        {
            record_woken(task).await?;
            crate::deliveries::observe(task).await?;
        }
        Ok(())
    }))
    .await
}

/// Wakes the task instance for a gate the published pull request opened, once. Called with the task lock.
pub(super) async fn wake(host: &dyn Host, task: i64, gate: &Gate) -> HostResult<()> {
    if gate.wake && wake::ready(host, task).await? {
        touch(task).await?;
    }
    Ok(())
}

/// After a publication: feedback that arrived while its round ran opens the next gate, which the task's owner is told with
/// it. A task instance that is awake already gives no later occasion.
pub(crate) async fn next_feedback(task: i64) -> HostResult<()> {
    let group = tasks::find(task).await?;
    let Some(mut workflow) = store::workflow(task).await? else {
        return Ok(());
    };
    if let Some(base) = workflow.published_step(&group).await?
        && let Some(pending) = feedback::next(task).await?
    {
        Box::pin(super::queue_fixup(&group, base, pending, &mut workflow)).await?;
        store::save(task, &workflow).await?;
        changed(task).await?;
    }
    Ok(())
}

impl Workflow {
    /// The approved commit of a manual task that is published and paused at no gate.
    pub(super) async fn published_step(&self, group: &Row) -> HostResult<Option<Commit>> {
        Ok(match &self.step {
            Step::Approved(commit)
                if self.stepped(group)
                    && self.gate.is_none()
                    && !self.draft_needs_body_update(commit)
                    && publish::already_published(group.id, commit).await? =>
            {
                Some(commit.clone())
            }
            _ => None,
        })
    }
}

// ---- edits ----

pub(crate) fn step_in_flight() -> Refusal {
    Refusal::conflict(
        "tasks.step_in_flight",
        "Review and publication lock the brief. Objectives require an idle workflow with no pending retry. Retry at the next gate.",
    )
}

/// A gate releases the brief for editing unless a publication operation is still in flight.
pub(crate) async fn check_brief_edit(task: &Row) -> HostResult<()> {
    let Some(workflow) = store::workflow(task.id).await? else {
        return Ok(());
    };
    let reviewing_or_publishing = match &workflow.step {
        Step::Agent(active) => active.candidate.is_some(),
        Step::Approved(_) => true,
        Step::Checking { .. } | Step::InteractiveIdle { .. } => false,
    };
    if workflow.publish_operation.is_some() || (workflow.gate.is_none() && reviewing_or_publishing)
    {
        return Err(step_in_flight());
    }
    Ok(())
}

/// Sending objectives, even alongside a brief, requires a quiet workflow under the task lock.
pub(crate) async fn check_objective_edit(task: &Row) -> HostResult<()> {
    let workflow = store::workflow(task.id).await?.ok_or_else(step_in_flight)?;
    // An automatic retry goes out with the text it was scheduled with.
    if !workflow.quiet()
        || crate::retries::failed_turn_waits(task.id).await?
        || crate::retries::pending_stalled_turn(task.id).await?
    {
        return Err(step_in_flight());
    }
    Ok(())
}

/// The commands and IDs a check and its receipts cover.
fn checked_parts(items: Option<&[TaskObjective]>) -> Vec<(&str, Option<&str>, Option<&str>)> {
    items
        .unwrap_or_default()
        .iter()
        .map(|item| {
            (
                item.id.as_str(),
                item.verify_command.as_deref(),
                item.directory.as_deref(),
            )
        })
        .collect()
}

/// Record the edit in its transaction, even before the first turn has been queued.
pub(crate) async fn edited(before: &Row, now: &Row) -> HostResult<()> {
    let brief_changed = before.brief != now.brief;
    let objectives_changed = before.objectives != now.objectives;
    if !brief_changed && !objectives_changed {
        return Ok(());
    }
    let mut workflow = store::workflow(now.id).await?;
    let subject = Subject {
        gate: workflow
            .as_ref()
            .and_then(|w| w.gate.as_ref())
            .map(|gate| gate.kind),
        ..Subject::default()
    };
    if brief_changed {
        interventions::record(now.id, Kind::BriefEdit, subject).await?;
    }
    if objectives_changed {
        interventions::record(now.id, Kind::ObjectiveEdit, subject).await?;
    }
    let Some(workflow) = &mut workflow else {
        return Ok(());
    };
    if let Some(gate) = &mut workflow.gate {
        gate.idle_since = Utc::now();
        gate.check_outdated |=
            checked_parts(before.objectives.as_deref()) != checked_parts(now.objectives.as_deref());
    } else if !matches!(
        &workflow.step,
        Step::Agent(active) if active.candidate.is_none()
            && !active.correcting
            && matches!(
                &active.turn,
                Turn::Pending {
                    prompt: Some(prompt),
                    ..
                } if prompt != super::failed_turn::CONTINUE_PROMPT
            )
    ) {
        // Sent turns keep their text. Corrections, failed-turn continuations and interactive follow-ups stay as queued.
        return Ok(());
    }
    Box::pin(render(now, workflow)).await?;
    store::save(now.id, workflow).await
}

/// Writes the prompt of the pending turn again from its instruction and the records of today.
async fn render(group: &Row, workflow: &mut Workflow) -> HostResult<()> {
    let Some(instruction) = workflow.instruction.clone() else {
        return Ok(());
    };
    let candidate = match &workflow.step {
        Step::Agent(active)
            if !active.correcting
                && matches!(
                    &active.turn,
                    Turn::Pending { prompt, .. }
                        if prompt.as_deref() != Some(super::failed_turn::CONTINUE_PROMPT)
                ) =>
        {
            active.candidate.clone()
        }
        _ => return Ok(()),
    };
    let check = match &candidate {
        Some(commit) => task_checks::observation(group.id, group.id, commit).await?,
        None => None,
    };
    let approved = match &candidate {
        Some(_) => prior_approved(group.id, workflow).await?,
        None => None,
    };
    let facts = Box::pin(context::gather(
        group,
        candidate.as_ref(),
        Pins {
            prior_approved: approved.as_ref(),
            check: check.as_ref(),
            ..workflow.pins()
        },
    ))
    .await?;
    let role = if candidate.is_some() {
        Role::Reviewer
    } else {
        Role::Implementer
    };
    let instruction = super::with_guidance(instruction, role, &workflow.review.guidance);
    let text = prompt(group, &instruction, &facts);
    if let Step::Agent(ActiveAgent {
        turn: Turn::Pending { prompt, .. },
        ..
    }) = &mut workflow.step
    {
        *prompt = Some(text);
    }
    Ok(())
}

// ---- task:step ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Implement,
    Review,
    Publish,
}

/// The validated body of `task:step`.
#[derive(Debug, Clone)]
pub(crate) struct StepInput {
    action: Action,
    guidance: Option<String>,
    override_reason: Option<String>,
}

impl StepInput {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| crate::validation("Send a JSON object with an action."))?;
        let map = value
            .as_object()
            .ok_or_else(|| crate::validation("body: must be a JSON object"))?;
        let mut e = crate::validation::Errors::default();
        for key in map.keys() {
            if !matches!(key.as_str(), "action" | "guidance" | "override_reason") {
                e.add(key.clone(), "is not a task:step field");
            }
        }
        let action = match map.get("action").and_then(Value::as_str) {
            Some("implement") => Some(Action::Implement),
            Some("review") => Some(Action::Review),
            Some("publish") => Some(Action::Publish),
            _ => {
                e.add("action", "must be implement, review or publish");
                None
            }
        };
        let mut text = |key: &str| {
            map.get(key)
                .filter(|value| !value.is_null())
                .and_then(|_| e.required_text(map, "", key, TEXT_MAX))
                .map(|text| text.trim().to_owned())
        };
        let guidance = text("guidance");
        let override_reason = text("override_reason");
        if guidance.is_some() && action.is_some_and(|action| action != Action::Implement) {
            e.add("guidance", "is taken only with action implement");
        }
        e.finish()?;
        Ok(Self {
            action: action.unwrap_or_else(|| unreachable!("a missing action added an error")),
            guidance,
            override_reason,
        })
    }
}

/// The output of a `tasks.step` Operation.
#[derive(Debug, Serialize)]
pub(crate) struct StepOutcome {
    task_id: i64,
    gate: GateKind,
    action: Action,
    candidate_commit: Option<Commit>,
    /// The step published over the reviewer's open findings.
    overrides_review: bool,
}

/// Whether the reviewer's approval carries a publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Approval {
    /// It does, or the step publishes nothing.
    Stands,
    /// The caller publishes over the review.
    Overridden,
}

struct Plan {
    workflow: Workflow,
    gate: Box<Gate>,
    approval: Approval,
}

pub(crate) fn require_manual(task: &Row) -> HostResult<()> {
    if task.mode.is_manual() {
        return Ok(());
    }
    Err(Refusal::conflict(
        "tasks.not_manual",
        "This command applies only to a manual task (mode: manual).",
    ))
}

/// Reads and checks everything a step needs, under the task lock. It changes nothing.
async fn plan(host: &dyn Host, task: &Row, input: &StepInput) -> HostResult<Plan> {
    require_manual(task)?;
    if input.action == Action::Implement {
        crate::lifecycle::require_owner(task)?;
    }
    let not_paused = || {
        Refusal::conflict(
            "tasks.not_at_gate",
            "The task is not paused at a gate. Read its manual_gate again.",
        )
    };
    if !tasks::status_of(task)?.active() || task.merged_at.is_some() {
        return Err(not_paused());
    }
    let mut workflow = store::workflow(task.id).await?.ok_or_else(not_paused)?;
    let gate = workflow.gate.take().ok_or_else(not_paused)?;
    if wake::running(host, task.id).await?.is_some() || tasks_store::wake_requested(task.id).await?
    {
        return Err(Refusal::conflict(
            "tasks.instance_waking",
            "The task instance is being woken; nothing was recorded. Send the same step again once it is awake.",
        ));
    }
    if matches!(
        (gate.kind, input.action),
        (GateKind::ImplementFinished, Action::Review) | (GateKind::ReviewFinished, Action::Publish)
    ) && !gate.checked()
    {
        return Err(Refusal::conflict(
            "tasks.check_not_passed",
            if gate.check_outdated {
                "The objectives changed after the check of this commit. Use action implement for a commit checked against them."
            } else {
                "The check of this commit did not pass. Use action implement to repair it."
            },
        ));
    }
    if (gate.kind, input.action) == (GateKind::ReviewFinished, Action::Publish)
        && !gate.reviewed_for(task.objectives.as_deref())?
    {
        return Err(Refusal::conflict(
            "tasks.review_outdated",
            "The objectives changed after the review of this commit. Use action implement for a commit reviewed against them.",
        ));
    }
    if !gate
        .actions(task.objectives.as_deref())?
        .contains(&input.action)
    {
        let message = match (gate.kind, input.action) {
            (GateKind::ImplementFinished, Action::Publish) if gate.checked() =>
                "Every new candidate commit requires an independent review before publishing. Use action review first.".into(),
            (GateKind::ImplementFinished, Action::Publish) =>
                "Every new candidate commit requires an independent review before publishing. Pass the check and use action review first.".into(),
            _ => format!(
                "The task is paused at {}, which does not take this action.",
                gate.kind
            ),
        };
        return Err(Refusal::conflict("tasks.step_not_allowed", message));
    }
    let mut approval = Approval::Stands;
    if input.action == Action::Publish {
        let commit = gate.candidate.as_ref().ok_or_else(super::stale_check)?;
        if crate::merge::approval(task.id, commit).await?.is_none() {
            if input.override_reason.is_none() {
                return Err(Refusal::new(
                    422,
                    "tasks.override_required",
                    "override_reason: is required to publish a commit the reviewer did not approve",
                ));
            }
            approval = Approval::Overridden;
        }
    }
    Ok(Plan {
        workflow,
        gate,
        approval,
    })
}

pub(crate) async fn check_step(host: &dyn Host, task: &Row, input: &StepInput) -> HostResult<()> {
    plan(host, task, input).await.map(drop)
}

/// Takes one step from the task's gate, under the task lock: the turn or publication the gate held goes out, or a new
/// implementer turn replaces it. A sleeping task instance wakes first, and the end of the wake carries on.
pub(crate) async fn step(
    host: &Arc<dyn Host>,
    task: i64,
    input: StepInput,
) -> HostResult<StepOutcome> {
    let outcome = Box::pin(tasks::transaction(async {
        let group = tasks::find(task).await?;
        let Plan {
            mut workflow,
            gate,
            approval,
        } = plan(&**host, &group, &input).await?;
        record_step(&group, &gate, &input, approval).await?;
        match input.action {
            Action::Implement => implement(&group, &mut workflow, &gate, &input).await?,
            Action::Review => {
                tasks_progress(task, &workflow, TaskStatus::Reviewing).await?;
            }
            Action::Publish if approval == Approval::Overridden => {
                workflow.preserve_pr_body = false;
                let commit = gate.candidate.clone().ok_or_else(super::stale_check)?;
                let overriding_draft = publish::already_published(task, &commit).await?
                    && !publish::ready_publication(task).await?;
                if let Step::Agent(active) = &workflow.step {
                    store::state(active.id, AgentState::Done).await?;
                }
                Box::pin(super::accept(&group, &mut workflow, commit.clone())).await?;
                if overriding_draft
                    && matches!(&workflow.step, Step::Approved(head) if *head == commit)
                {
                    let items = crate::objective::require(group.objectives.as_deref())?;
                    workflow.review.draft = Some(super::Draft {
                        head: commit,
                        needs_evidence: crate::objective::needs_hosted_ci(items),
                        ci: None,
                        reviewed: true,
                        rejection: None,
                        ready: false,
                        update_body: true,
                    });
                }
            }
            Action::Publish => {}
        }
        store::save(task, &workflow).await?;
        changed(task).await?;
        Ok(StepOutcome {
            task_id: task,
            gate: gate.kind,
            action: input.action,
            candidate_commit: gate.candidate,
            overrides_review: approval == Approval::Overridden,
        })
    }))
    .await?;
    if input.action == Action::Publish {
        publish::schedule(Arc::clone(host), task);
    } else {
        super::resume(host, task).await?;
    }
    Ok(outcome)
}

async fn tasks_progress(task: i64, workflow: &Workflow, status: TaskStatus) -> HostResult<()> {
    if let Step::Agent(active) = &workflow.step {
        store::state(active.id, AgentState::Working).await?;
    }
    store::progress(task, status).await
}

/// Keeps what the step changed in the course autopilot would have taken.
async fn record_step(
    group: &Row,
    gate: &Gate,
    input: &StepInput,
    approval: Approval,
) -> HostResult<()> {
    let task = group.id;
    let subject = Subject {
        gate: Some(gate.kind),
        reason: input.override_reason.as_deref(),
        commit: gate.candidate.as_ref(),
        ..Subject::default()
    };
    if let Some(guidance) = &input.guidance {
        interventions::record(
            task,
            Kind::Guidance,
            Subject {
                reason: Some(guidance),
                ..subject
            },
        )
        .await?;
    }
    if approval == Approval::Overridden {
        let objectives = super::carry::digest(group.objectives.as_deref().unwrap_or_default())?;
        return interventions::record(
            task,
            Kind::ReviewOverride,
            Subject {
                handoff: gate.review.as_ref().map(|review| review.handoff),
                objectives: Some(&objectives),
                ..subject
            },
        )
        .await;
    }
    let extra_turn = input.action == Action::Implement
        && match gate.kind {
            GateKind::ImplementFinished => gate.check.as_ref().is_some_and(CheckOutcome::clean),
            GateKind::ReviewFinished => gate.review.as_ref().is_some_and(|review| review.approved),
            GateKind::PostPublishAttention => false,
        };
    if extra_turn {
        interventions::record(task, Kind::ExtraTurn, subject).await?;
    } else if input.override_reason.is_some() {
        interventions::record(task, Kind::StepOverride, subject).await?;
    }
    Ok(())
}

/// The implementer turn the gate held, or a new one in place of the review or publication it held, with the guidance.
async fn implement(
    group: &Row,
    workflow: &mut Workflow,
    gate: &Gate,
    input: &StepInput,
) -> HostResult<()> {
    // The caller's step is the correction that begins the next review loop.
    if workflow.review.history.stop().is_some() {
        workflow.review.history.begin_loop();
        workflow.conflict_prior_approved = false;
    }
    if let Some(guidance) = &input.guidance {
        workflow.review.guide(guidance);
    }
    if matches!(&workflow.step, Step::Agent(active) if active.candidate.is_none()) {
        if workflow.instruction.is_some() {
            Box::pin(render(group, workflow)).await?;
        } else if input.guidance.is_some() {
            workflow.guide_pending();
        }
        return tasks_progress(group.id, workflow, TaskStatus::Running).await;
    }
    let commit = gate.candidate.as_ref().ok_or_else(super::stale_check)?;
    let done = if gate.kind == GateKind::ReviewFinished {
        "was checked and approved"
    } else if gate.check.as_ref().is_some_and(CheckOutcome::unconfigured) {
        "was verified without a Project check"
    } else {
        "passed its check"
    };
    let instruction = format!(
        "Commit {} {done}. The task's caller looked at it and asks for more work before it goes on. Read the task again: its brief or objectives may have changed. Keep the existing work and deliver a new commit.",
        commit.as_str()
    );
    Box::pin(queue_repair(group, workflow, instruction)).await
}

/// `task:park`: what must hold before its Operation starts.
pub(crate) async fn check_park(host: &dyn Host, task: &Row) -> HostResult<i64> {
    Ok(park_target(host, task).await?.id)
}

/// Admission and the park worker check the same conditions under the task lock.
pub(crate) async fn park_target(
    host: &dyn Host,
    task: &Row,
) -> HostResult<orbit_extension::InstanceFacts> {
    require_manual(task)?;
    let busy = || {
        Refusal::conflict(
            "tasks.step_in_flight",
            "A turn, check, publication or wake of the task is under way. Park it once that ends.",
        )
    };
    let status = tasks::status_of(task)?;
    let instance = tasks_store::task_instance(task.id)
        .await?
        .and_then(|binding| binding.instance_id);
    let (true, Some(instance)) = (status.active() && task.merged_at.is_none(), instance) else {
        return Err(Refusal::conflict(
            "tasks.instance_unavailable",
            "The task has no task instance to park.",
        ));
    };
    if wake::running(host, task.id).await?.is_some()
        || tasks_store::teardown(task.id).await?.is_some()
        || crate::retries::failed_turn_waits(task.id).await?
        || crate::retries::pending_stalled_turn(task.id).await?
        || task.attention.as_ref().is_some_and(|attention| {
            matches!(
                attention.reason,
                AttentionReason::AgentQuestion | AttentionReason::Approval
            )
        })
        || !parks(host, task.id, ParkReason::Asked).await?
    {
        return Err(busy());
    }
    let wake_requested = tasks_store::wake_requested(task.id).await?;
    let facts = host.instance(instance).await?.ok_or_else(|| {
        Refusal::conflict(
            "tasks.instance_unavailable",
            "The task has no task instance to park.",
        )
    })?;
    if facts.busy {
        return Err(busy());
    }
    if wake_requested {
        if !paused(task.id).await? || !matches!(facts.power.as_str(), "asleep" | "awake") {
            return Err(busy());
        }
    } else if facts.power != "awake" {
        return Err(Refusal::conflict(
            "tasks.instance_asleep",
            "The task instance is asleep already.",
        ));
    }
    Ok(facts)
}

/// Records that the caller parked the task and marks its current gate explicitly parked so it releases its owner's slot
/// until woken again.
pub(crate) async fn record_park(task: i64, reason: Option<&str>) -> HostResult<()> {
    let mut workflow = store::workflow(task).await?;
    let gate_kind = workflow
        .as_ref()
        .and_then(|workflow| workflow.gate.as_ref())
        .map(|gate| gate.kind);
    if let Some(workflow) = &mut workflow
        && let Some(gate) = &mut workflow.gate
        && !gate.parked_by_user
    {
        gate.parked_by_user = true;
        store::save(task, workflow).await?;
    }
    let subject = Subject {
        gate: gate_kind,
        reason,
        ..Subject::default()
    };
    interventions::record(task, Kind::ManualPark, subject).await
}

/// The validated body of `task:park`: an optional reason.
pub(crate) fn parse_park(body: &[u8]) -> HostResult<Option<String>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| crate::validation("Send an empty body or a JSON object with a reason."))?;
    let map = value
        .as_object()
        .ok_or_else(|| crate::validation("body: must be a JSON object"))?;
    let mut e = crate::validation::Errors::default();
    for key in map.keys() {
        if key != "reason" {
            e.add(key.clone(), "is not a task:park field");
        }
    }
    let reason = map
        .get("reason")
        .filter(|value| !value.is_null())
        .and_then(|_| e.required_text(map, "", "reason", TEXT_MAX));
    e.finish()?;
    Ok(reason)
}
