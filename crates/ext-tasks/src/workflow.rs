//! Receipt-driven transitions. A task group has one active step and one Wave 2 lock.

pub(crate) mod store;

use std::fmt::Write as _;
use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{
    Host, HostResult, OperationStatus, Refusal, ReviewedPullRequest,
    live::{self, Audience, LiveEvent, RecordId},
    task_merge::{FeedbackAdmission, GitHubFeedback},
};
use orbit_proto::{
    conn::{Event, LineDiff, Observation, Usage},
    instance_check::{Checked, Commit, MergeRound},
    rpc::{ModelOption, TaskTurnModel, TaskTurnTarget},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use self::store::Receipt;
use crate::{
    SLUG, check, feedback,
    metrics::{self, Pull},
    model::{AgentScope, AttentionReason, TaskOrchestration, TaskStatus},
    publish,
    receipt::{self, Delivery, Finding, Review, Verdict},
    relay,
    store::{self as tasks_store, Row},
    tasks,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Implementer,
    Reviewer,
}

pub(crate) fn required_models() -> Vec<&'static str> {
    let mut models = Vec::with_capacity(2);
    for role in [Role::Implementer, Role::Reviewer] {
        let model = role.profile().1;
        if !models.contains(&model) {
            models.push(model);
        }
    }
    models
}

impl Role {
    fn parse(value: &str) -> HostResult<Self> {
        match value {
            "implementer" => Ok(Self::Implementer),
            "reviewer" => Ok(Self::Reviewer),
            _ => Err(store::invalid_record("unknown task agent role")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Implementer => "implementer",
            Self::Reviewer => "reviewer",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Implementer => "Implementer agent",
            Self::Reviewer => "Reviewer agent",
        }
    }

    fn profile(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Implementer => ("claudeAgent", "claude-opus-5-5", "medium"),
            Self::Reviewer => ("claudeAgent", "claude-opus-5-5", "high"),
        }
    }

    fn scope(self, orchestration: TaskOrchestration) -> AgentScope {
        match self {
            Self::Implementer => orchestration.implementer_agent,
            Self::Reviewer => orchestration.reviewer_agent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentState {
    Working,
    AskingForInput,
    AwaitingApproval,
    Done,
    Failed,
}

impl AgentState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::AskingForInput => "asking_for_input",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Agent {
    pub(crate) id: i64,
    scope_id: i64,
    role: Role,
    scope: AgentScope,
    provider: String,
    model: String,
    effort: String,
    state: String,
    pub(crate) environment_id: Option<String>,
    pub(crate) conversation_id: Option<String>,
    created_at: String,
    usage: Option<Usage>,
    line_diff: Option<LineDiff>,
    pub(crate) scope_status: TaskStatus,
}

impl Agent {
    fn from_row(row: &laravel::db::Row) -> HostResult<Self> {
        use crate::database_error as db;
        Ok(Self {
            id: row.try_get(0).map_err(db)?,
            scope_id: row.try_get(1).map_err(db)?,
            role: Role::parse(&row.try_get::<String>(2).map_err(db)?)?,
            scope: row
                .try_get::<String>(3)
                .map_err(db)?
                .parse()
                .map_err(store::invalid_record)?,
            provider: row.try_get(4).map_err(db)?,
            model: row.try_get(5).map_err(db)?,
            effort: row.try_get(6).map_err(db)?,
            state: row.try_get(7).map_err(db)?,
            environment_id: row.try_get(8).map_err(db)?,
            conversation_id: row.try_get(9).map_err(db)?,
            created_at: row.try_get(10).map_err(db)?,
            usage: store::metric(row, 11)?,
            line_diff: store::metric(row, 12)?,
            scope_status: row
                .try_get::<String>(13)
                .map_err(db)?
                .parse()
                .map_err(store::invalid_record)?,
        })
    }

    fn view(&self, task: i64) -> Value {
        let conn = self
            .environment_id
            .as_ref()
            .zip(self.conversation_id.as_ref())
            .map(|(environment, conversation)| {
                json!({
                    "environment_id": environment,
                    "thread_id": conversation,
                    "link": format!("conn://thread/{environment}/{conversation}"),
                })
            });
        json!({
            "id": self.id,
            "role": self.role.as_str(),
            "scope": self.scope,
            "subtask_id": (self.scope_id != task).then_some(self.scope_id),
            "provider": self.provider,
            "model": self.model,
            "effort": self.effort,
            "state": self.state,
            "usage": self.usage,
            "line_diff": self.line_diff,
            "conn": conn,
            "created_at": self.created_at,
        })
    }

    fn target(&self, title: &str) -> TaskTurnTarget {
        if let Some(id) = &self.conversation_id {
            return TaskTurnTarget::Existing {
                thread_id: id.clone(),
            };
        }
        let option = match self.provider.as_str() {
            "codex" => "reasoningEffort",
            _ => "effort",
        };
        TaskTurnTarget::New {
            title: format!("{} · {title}", self.role.label()),
            model: TaskTurnModel {
                instance_id: self.provider.clone(),
                model: self.model.clone(),
                options: [(option.into(), ModelOption::Text(self.effort.clone()))].into(),
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Workflow {
    work: i64,
    orchestration: TaskOrchestration,
    #[serde(default)]
    check_failures: u8,
    #[serde(default)]
    checked_mode: Option<publish::Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge_round: Option<MergeRound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    feedback_base: Option<Commit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publish_operation: Option<Uuid>,
    step: Step,
}

#[derive(Debug, Serialize, Deserialize)]
enum Step {
    Agent(ActiveAgent),
    Checking {
        handoff: i64,
        commit: Commit,
        #[serde(default)]
        operation: Option<Uuid>,
    },
    Approved(Commit),
}

#[derive(Debug, Serialize, Deserialize)]
struct ActiveAgent {
    id: i64,
    candidate: Option<Commit>,
    nudged: bool,
    turn: Turn,
}

#[derive(Debug, Serialize, Deserialize)]
enum Turn {
    Pending {
        request_id: Uuid,
        prompt: String,
        event_id: Option<String>,
    },
    Accepted {
        run_id: String,
        requests: Vec<Request>,
        terminal: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    id: String,
    reason: AttentionReason,
}

#[derive(Debug)]
enum Transition {
    Ignore,
    Attention(AttentionReason),
    Resume,
    Nudge,
    Deliver(Delivery),
    Review(Review),
}

impl ActiveAgent {
    fn nudge(&mut self, prompt: String) {
        // Persist this ID with the decision so a retry submits the same Conn request.
        self.turn = Turn::Pending {
            request_id: Uuid::new_v4(),
            prompt,
            event_id: None,
        };
    }

    fn observe(&mut self, event: &Event) -> Transition {
        let Turn::Accepted {
            run_id,
            requests,
            terminal,
        } = &mut self.turn
        else {
            return Transition::Ignore;
        };
        match event {
            Event::Input {
                request_id,
                run_id: observed,
            }
            | Event::Approval {
                request_id,
                run_id: observed,
            } if !*terminal && observed.as_ref().is_none_or(|id| id == run_id) => {
                if requests.iter().any(|request| request.id == *request_id) {
                    return Transition::Ignore;
                }
                let reason = match event {
                    Event::Input { .. } => AttentionReason::AgentQuestion,
                    _ => AttentionReason::Approval,
                };
                requests.push(Request {
                    id: request_id.clone(),
                    reason,
                });
                Transition::Attention(reason)
            }
            Event::Cleared { request_id } if !*terminal => {
                let Some(index) = requests
                    .iter()
                    .position(|request| request.id == *request_id)
                else {
                    return Transition::Ignore;
                };
                requests.remove(index);
                requests.last().map_or(Transition::Resume, |request| {
                    Transition::Attention(request.reason)
                })
            }
            Event::TurnFailed {
                run_id: observed, ..
            } if !*terminal && observed == run_id => {
                *terminal = true;
                Transition::Attention(AttentionReason::TurnFailed)
            }
            Event::TurnFinished {
                run_id: observed,
                receipt: file,
            } if observed == run_id => {
                let valid = match &self.candidate {
                    None => receipt::read(file).map(Transition::Deliver),
                    Some(expected) => receipt::read::<Review>(file)
                        .filter(|review| &review.commit == expected)
                        .map(Transition::Review),
                };
                if let Some(valid) = valid {
                    return valid;
                }
                if *terminal {
                    return Transition::Ignore;
                }
                *terminal = true;
                if self.nudged {
                    Transition::Attention(AttentionReason::MissingReceipt)
                } else {
                    self.nudged = true;
                    Transition::Nudge
                }
            }
            _ => Transition::Ignore,
        }
    }
}

pub(crate) async fn list(host: &dyn Host, id: i64) -> HostResult<Value> {
    let task = tasks::find(id).await?;
    inspect(host, &task).await?;
    let group = task.parent_id.unwrap_or(task.id);
    let work = task.parent_id.map(|_| task.id);
    let records = store::agents(group, work).await?;
    Ok(json!(
        records
            .iter()
            .map(|record| record.view(group))
            .collect::<Vec<_>>()
    ))
}

pub(crate) async fn inspect(host: &dyn Host, task: &Row) -> HostResult<()> {
    if !tasks::status_of(task)?.active() {
        return Ok(());
    }
    let group = task.parent_id.unwrap_or(task.id);
    let _lock = match host.try_lock(SLUG, &group.to_string()) {
        Ok(lock) => lock,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    if tasks::status_of(&tasks::find(task.id).await?)?.active()
        && let Some(instance) = instance(group).await?
    {
        let agents = store::agents(group, task.parent_id.map(|_| task.id)).await?;
        metrics::refresh(host, instance, &agents, Pull::Inspect).await?;
    }
    Ok(())
}

async fn instance(group: i64) -> HostResult<Option<u64>> {
    Ok(tasks_store::task_instance(group)
        .await?
        .and_then(|binding| binding.instance_id)
        .and_then(|id| u64::try_from(id).ok()))
}

pub(crate) async fn complete(host: &dyn Host, group: i64, instance: u64) -> HostResult<()> {
    let agents = store::agents(group, None).await?;
    metrics::refresh(host, instance, &agents, Pull::Checkpoint).await
}

pub(crate) async fn changed(task: i64) -> HostResult<()> {
    live::publish(LiveEvent {
        kind: "task.updated",
        id: RecordId::Number(task),
        audience: Audience::Fleet,
        data: tasks::show(task).await?,
    })
    .await
}

pub(crate) async fn stop(task: i64) -> HostResult<()> {
    store::stop(task).await
}

async fn next_subtask(task: i64) -> HostResult<Option<Row>> {
    Ok(tasks_store::subtasks(task)
        .await?
        .into_iter()
        .find(|row| row.status == "todo"))
}

fn prompt(
    group: &Row,
    work: &Row,
    instruction: &str,
    project_instructions: Option<&str>,
) -> String {
    let mut prompt = format!("{instruction}\n\nTask: {}\n{}\n", group.title, group.brief);
    if work.id != group.id {
        let _ = write!(prompt, "\nSubtask: {}\n{}\n", work.title, work.brief);
    }
    if let Some(items) = work.deliverables.as_ref() {
        let _ = write!(prompt, "\nDeliverables:\n{}\n", json!(items));
    }
    if let Some(instructions) = project_instructions {
        let _ = write!(prompt, "\nProject instructions:\n{instructions}\n");
    }
    prompt.push_str("\nFollow ~/.orbit/receipt/SKILL.md and write your receipt with ~/.orbit/orbit-receipt before finishing.");
    prompt
}

async fn queue(
    group: &Row,
    work: &Row,
    orchestration: TaskOrchestration,
    role: Role,
    candidate: Option<Commit>,
    instruction: &str,
) -> HostResult<Workflow> {
    let id = store::agent_for(group.id, work.id, role, role.scope(orchestration)).await?;
    let project = tasks_store::project(group.project_id).await?;
    let prompt = prompt(
        group,
        work,
        instruction,
        project.as_ref().and_then(|p| p.instructions.as_deref()),
    );
    let step = Step::Agent(ActiveAgent {
        id,
        candidate,
        nudged: false,
        turn: Turn::Pending {
            request_id: Uuid::new_v4(),
            prompt,
            event_id: None,
        },
    });
    let status = match role {
        Role::Implementer => TaskStatus::Running,
        Role::Reviewer => TaskStatus::Reviewing,
    };
    store::progress(group.id, work.id, status).await?;
    Ok(Workflow {
        work: work.id,
        orchestration,
        check_failures: 0,
        checked_mode: None,
        merge_round: None,
        feedback_base: None,
        publish_operation: None,
        step,
    })
}

async fn prepare_start(task: i64) -> HostResult<bool> {
    match store::workflow(task).await? {
        None => {
            let group = tasks::find(task).await?;
            let subtask = next_subtask(task).await?;
            let work = subtask.as_ref().unwrap_or(&group);
            let settings = tasks_store::orchestration(group.project_id).await?;
            let workflow = queue(
                &group,
                work,
                settings,
                Role::Implementer,
                None,
                "Implement the requested work.",
            )
            .await?;
            store::save(task, &workflow).await?;
            Ok(true)
        }
        Some(mut workflow) => {
            let group = tasks::find(task).await?;
            // A terminal turn ended in Conn: it failed, or it ended twice without a receipt.
            let retry = group
                .attention
                .as_ref()
                .map(|attention| attention.reason)
                .filter(|reason| {
                    matches!(
                        reason,
                        AttentionReason::TurnFailed | AttentionReason::MissingReceipt
                    )
                });
            if let Some(reason) = retry
                && let Step::Agent(active) = &mut workflow.step
                && matches!(active.turn, Turn::Accepted { terminal: true, .. })
            {
                let work = tasks::find(workflow.work).await?;
                let project = tasks_store::project(group.project_id).await?;
                let previous = match reason {
                    AttentionReason::MissingReceipt => {
                        "Retry the previous turn, which ended without a valid receipt,"
                    }
                    _ => "Retry the previous failed turn",
                };
                let instruction = match &active.candidate {
                    Some(commit) => format!(
                        "{previous} and independently review checked commit {}.",
                        commit.as_str(),
                    ),
                    None => format!("{previous} and implement the requested work."),
                };
                active.nudged = false;
                active.turn = Turn::Pending {
                    request_id: Uuid::new_v4(),
                    prompt: prompt(
                        &group,
                        &work,
                        &instruction,
                        project.as_ref().and_then(|p| p.instructions.as_deref()),
                    ),
                    event_id: None,
                };
                store::state(active.id, AgentState::Working).await?;
                store::save(task, &workflow).await?;
                return Ok(true);
            }
            Ok(false)
        }
    }
}

pub(crate) async fn start(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    // The provisioning Operation owns the task lock until this handoff finishes.
    tasks::transaction(async {
        if prepare_start(task).await? {
            changed(task).await?;
        }
        Ok(())
    })
    .await?;
    if let Some(pending) = pending_check(task).await? {
        check::start(host, task, pending).await
    } else {
        dispatch(&**host, task).await
    }
}

pub(crate) async fn start_merge_round(
    host: &dyn Host,
    task: i64,
    round: MergeRound,
) -> HostResult<()> {
    let group = tasks::find(task).await?;
    let unavailable = || {
        Refusal::conflict(
            "tasks.merge_round_unavailable",
            "A merge round needs the current approved publication in an active task Instance.",
        )
    };
    let current = store::workflow(task).await?.ok_or_else(unavailable)?;
    if tasks::status_of(&group)? != TaskStatus::WaitingForReview
        || !matches!(&current.step, Step::Approved(commit) if *commit == round.head)
        || !publish::pull_request(task)
            .await?
            .is_some_and(|pr| pr.commit == round.head)
        || current
            .merge_round
            .as_ref()
            .is_some_and(|prior| prior.base == round.base)
    {
        return Err(unavailable());
    }
    let instance = tasks_store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
        .ok_or_else(unavailable)?;
    host.prepare_task_merge(instance, round.clone()).await?;
    let instruction = format!(
        concat!(
            "GitHub found a conflict with the default branch. The node fetched {} at {}. ",
            "Merge that exact commit into the current task branch, preserving the published head {}. ",
            "Resolve the conflicts, commit the merge, and write a delivery receipt for the new commit."
        ),
        round.base_branch,
        round.base.as_str(),
        round.head.as_str(),
    );
    tasks::transaction(async {
        let mut next = queue(
            &group,
            &group,
            current.orchestration,
            Role::Implementer,
            None,
            &instruction,
        )
        .await?;
        next.merge_round = Some(round);
        next.feedback_base = current.feedback_base;
        store::save(task, &next).await?;
        changed(task).await
    })
    .await?;
    dispatch(host, task).await
}

pub(crate) async fn repair_allows_merge(task: i64, commit: &Commit) -> HostResult<bool> {
    if feedback::pending(task).await? {
        return Ok(false);
    }
    Ok(store::workflow(task).await?.is_none_or(|workflow| {
        (workflow.merge_round.is_none() && workflow.feedback_base.is_none())
            || matches!(workflow.step, Step::Approved(approved) if approved == *commit)
    }))
}

pub(crate) async fn record_feedback(
    task: i64,
    input: GitHubFeedback,
) -> HostResult<FeedbackAdmission> {
    let Some(current) = store::workflow(task).await? else {
        return Ok(FeedbackAdmission::Ignored);
    };
    let group = tasks::find(task).await?;
    if !tasks::status_of(&group)?.active() {
        return Ok(FeedbackAdmission::Ignored);
    }
    if let Some(completed) = feedback::completed(task, input.source).await? {
        return Ok(if completed {
            FeedbackAdmission::Ignored
        } else {
            FeedbackAdmission::Pending
        });
    }
    tasks::transaction(async {
        let work = feedback::append(&group, &input).await?;
        if let Step::Approved(commit) = current.step {
            let mut next = queue_fixup(&group, &work, current.orchestration, commit).await?;
            next.merge_round = current.merge_round;
            store::save(task, &next).await?;
        }
        changed(task).await
    })
    .await?;
    Ok(FeedbackAdmission::Recorded)
}

pub(crate) async fn dispatch_feedback(host: &dyn Host, task: i64) -> HostResult<()> {
    if let Some(workflow) = store::workflow(task).await?
        && matches!(
            workflow.step,
            Step::Agent(ActiveAgent {
                turn: Turn::Pending { .. },
                ..
            })
        )
        && feedback::is_fixup(workflow.work).await?
    {
        dispatch(host, task).await?;
    }
    Ok(())
}

async fn queue_fixup(
    group: &Row,
    work: &Row,
    orchestration: TaskOrchestration,
    base: Commit,
) -> HostResult<Workflow> {
    let instruction = format!(
        "Address the trusted GitHub feedback in this subtask. Preserve the existing work and deliver a new commit after {}.",
        base.as_str(),
    );
    let mut next = queue(
        group,
        work,
        orchestration,
        Role::Implementer,
        None,
        &instruction,
    )
    .await?;
    next.feedback_base = Some(base);
    Ok(next)
}

async fn dispatch(host: &dyn Host, task: i64) -> HostResult<()> {
    let Some(mut workflow) = store::workflow(task).await? else {
        return Ok(());
    };
    let Step::Agent(active) = &mut workflow.step else {
        return Ok(());
    };
    let Turn::Pending {
        request_id, prompt, ..
    } = &active.turn
    else {
        return Ok(());
    };
    let agent_id = active.id;
    let agent = store::agent(agent_id).await?;
    let work = tasks::find(workflow.work).await?;
    let accepted = relay::turn(
        host,
        task,
        *request_id,
        agent.target(&work.title),
        prompt.clone(),
    )
    .await;
    if let Ok(accepted) = &accepted {
        active.turn = Turn::Accepted {
            run_id: accepted.run_id.clone(),
            requests: Vec::new(),
            terminal: false,
        };
    }
    tasks::transaction(async {
        match accepted {
            Ok(accepted) => {
                store::accept(agent_id, &accepted).await?;
                tasks_store::clear(task, Utc::now()).await?;
                store::save(task, &workflow).await?;
            }
            Err(error) => {
                tracing::warn!(task, code = error.code, "Could not start task agent turn");
                store::state(agent_id, AgentState::Failed).await?;
                tasks_store::flag(
                    task,
                    AttentionReason::TurnFailed,
                    Some("Conn did not acknowledge the agent prompt. Use task:start to retry it."),
                    Utc::now(),
                )
                .await?;
            }
        }
        changed(task).await
    })
    .await
}

pub(crate) async fn observe(host: Arc<dyn Host>, observation: &Observation) -> HostResult<()> {
    let Ok(instance) = i64::try_from(observation.instance_id) else {
        return Ok(());
    };
    if observation.delegated {
        return Ok(());
    }
    let Some(task) = store::group_for_instance(instance).await? else {
        return Ok(());
    };
    let _lock = host.lock(SLUG, &task.to_string()).await?;
    if store::group_for_instance(instance).await? != Some(task)
        || !host.extension_enabled(SLUG).await?
    {
        return Ok(());
    }
    let advanced = if let Some(turn) = prepare(task, observation).await? {
        if matches!(observation.event, Event::TurnFinished { .. }) {
            let work = turn.workflow.work;
            if work != task
                && matches!(&turn.transition, Transition::Review(review) if matches!(review.verdict, Verdict::Approved { .. }))
            {
                let agents = store::agents(task, Some(work)).await?;
                metrics::refresh(&*host, observation.instance_id, &agents, Pull::Checkpoint)
                    .await?;
            } else {
                metrics::refresh(
                    &*host,
                    observation.instance_id,
                    std::slice::from_ref(&turn.agent),
                    Pull::Checkpoint,
                )
                .await?;
            }
        }
        tasks::transaction(async {
            advance(task, observation, turn).await?;
            changed(task).await
        })
        .await?;
        true
    } else {
        false
    };
    let Some(workflow) = store::workflow(task).await? else {
        return Ok(());
    };
    if let Some(pending) = pending_check(task)
        .await?
        .filter(|pending| pending.operation.is_none())
    {
        check::start(&host, task, pending).await?;
    } else if matches!(&workflow.step, Step::Agent(ActiveAgent {
        turn: Turn::Pending { event_id: Some(id), .. },
        ..
    }) if id == &observation.event_id)
    {
        dispatch(&*host, task).await?;
    } else if advanced
        && let Some(commit) = workflow.publication_candidate()
        && !publish::already_published(task, commit).await?
    {
        publish::schedule(host, task);
    }
    Ok(())
}

struct ObservedTurn {
    workflow: Workflow,
    agent: Agent,
    transition: Transition,
}

async fn prepare(task: i64, observation: &Observation) -> HostResult<Option<ObservedTurn>> {
    let Some(mut workflow) = store::workflow(task).await? else {
        return Ok(None);
    };
    let Step::Agent(active) = &mut workflow.step else {
        return Ok(None);
    };
    let agent = store::agent(active.id).await?;
    if agent.conversation_id.as_deref() != Some(&observation.thread_id) {
        return Ok(None);
    }
    let transition = active.observe(&observation.event);
    Ok(
        (!matches!(transition, Transition::Ignore)).then_some(ObservedTurn {
            workflow,
            agent,
            transition,
        }),
    )
}

async fn advance(task: i64, observation: &Observation, turn: ObservedTurn) -> HostResult<()> {
    let ObservedTurn {
        mut workflow,
        agent,
        transition,
    } = turn;
    let Step::Agent(active) = &mut workflow.step else {
        return Err(store::invalid_record(
            "task observation has no active agent",
        ));
    };
    match transition {
        Transition::Ignore => return Ok(()),
        Transition::Attention(reason) => attention(task, active.id, reason).await?,
        Transition::Resume => {
            tasks_store::clear(task, Utc::now()).await?;
            store::state(active.id, AgentState::Working).await?;
        }
        Transition::Nudge => {
            let required = match agent.role {
                Role::Implementer => "delivery",
                Role::Reviewer => "review",
            };
            let commit = active.candidate.as_ref().map_or_else(String::new, |sha| {
                format!(" The review must name commit {}.", sha.as_str())
            });
            active.nudge(format!(
                "Your turn ended without a valid {required} receipt.{commit} Follow ~/.orbit/receipt/SKILL.md and write the receipt for this turn with ~/.orbit/orbit-receipt."
            ));
        }
        Transition::Deliver(receipt) => {
            let Event::TurnFinished { run_id, .. } = &observation.event else {
                return Ok(());
            };
            let handoff = store::handoff(
                task,
                workflow.work,
                active.id,
                run_id,
                Receipt::Delivery(&receipt),
            )
            .await?;
            finish_turn(task, active.id).await?;
            workflow.step = Step::Checking {
                handoff,
                commit: receipt.candidate_commit,
                operation: None,
            };
        }
        Transition::Review(receipt) => {
            let Event::TurnFinished { run_id, .. } = &observation.event else {
                return Ok(());
            };
            store::handoff(
                task,
                workflow.work,
                active.id,
                run_id,
                Receipt::Review(&receipt),
            )
            .await?;
            finish_turn(task, active.id).await?;
            apply_review(task, &mut workflow, receipt).await?;
        }
    }
    if let Step::Agent(ActiveAgent {
        turn: Turn::Pending { event_id, .. },
        ..
    }) = &mut workflow.step
    {
        *event_id = Some(observation.event_id.clone());
    }
    store::save(task, &workflow).await
}

async fn attention(task: i64, agent: i64, reason: AttentionReason) -> HostResult<()> {
    let (state, message) = match reason {
        AttentionReason::AgentQuestion => (
            AgentState::AskingForInput,
            "An agent has a question in Conn.",
        ),
        AttentionReason::Approval => (
            AgentState::AwaitingApproval,
            "An agent is waiting for approval in Conn.",
        ),
        AttentionReason::MissingReceipt => (
            AgentState::Failed,
            "The agent ended its turn without a valid receipt after one nudge.",
        ),
        AttentionReason::TurnFailed => (AgentState::Failed, "The agent turn failed in Conn."),
        AttentionReason::CheckFailed => (AgentState::Failed, "The Project check failed."),
        AttentionReason::PublishFailed => (AgentState::Failed, "The task publication failed."),
        AttentionReason::StartFailed => (AgentState::Failed, "The task start failed."),
    };
    store::state(agent, state).await?;
    tasks_store::flag(task, reason, Some(message), Utc::now()).await?;
    Ok(())
}

async fn finish_turn(task: i64, agent: i64) -> HostResult<()> {
    store::state(agent, AgentState::Done).await?;
    tasks_store::clear(task, Utc::now()).await?;
    Ok(())
}

fn findings_prompt(commit: &Commit, findings: &[Finding]) -> String {
    let mut prompt = format!(
        "Address the reviewer agent's blocking findings for {}:\n",
        commit.as_str()
    );
    for finding in findings {
        let _ = writeln!(
            prompt,
            "- [{}] {}",
            finding.category.as_str(),
            finding.description
        );
    }
    prompt
}

async fn apply_review(task: i64, workflow: &mut Workflow, receipt: Review) -> HostResult<()> {
    let group = tasks::find(task).await?;
    match receipt.verdict {
        Verdict::ChangesRequested { blocking_findings } => {
            let work = tasks::find(workflow.work).await?;
            let prompt = findings_prompt(&receipt.commit, &blocking_findings);
            let mut next = queue(
                &group,
                &work,
                workflow.orchestration,
                Role::Implementer,
                None,
                &prompt,
            )
            .await?;
            next.merge_round = workflow.merge_round.take();
            next.feedback_base = workflow.feedback_base.take();
            *workflow = next;
        }
        Verdict::Approved { .. } => {
            if workflow.work != group.id {
                store::progress(workflow.work, workflow.work, TaskStatus::Completed).await?;
            }
            if let Some(next) = next_subtask(task).await? {
                let mut next = if feedback::is_fixup(next.id).await? {
                    queue_fixup(&group, &next, workflow.orchestration, receipt.commit).await?
                } else {
                    let mut next = queue(
                        &group,
                        &next,
                        workflow.orchestration,
                        Role::Implementer,
                        None,
                        "Implement the requested work.",
                    )
                    .await?;
                    next.feedback_base = workflow.feedback_base.take();
                    next
                };
                next.merge_round = workflow.merge_round.take();
                *workflow = next;
            } else {
                store::progress(task, task, TaskStatus::WaitingForReview).await?;
                workflow.step = Step::Approved(receipt.commit);
            }
        }
    }
    Ok(())
}

impl Workflow {
    fn publication_candidate(&self) -> Option<&Commit> {
        match &self.step {
            Step::Approved(commit)
                if self.merge_round.is_some()
                    || self.feedback_base.is_some()
                    || self.checked_mode == Some(publish::Mode::PrWhenDone) =>
            {
                Some(commit)
            }
            _ => None,
        }
    }
}

pub(crate) async fn should_publish(task: i64) -> HostResult<bool> {
    let Some(workflow) = store::workflow(task)
        .await?
        .filter(|workflow| workflow.publication_candidate().is_some())
    else {
        return Ok(false);
    };
    Ok(workflow.merge_round.is_some()
        || workflow.feedback_base.is_some()
        || publish::mode(&tasks::find(task).await?).await? == publish::Mode::PrWhenDone)
}

pub(crate) async fn approved_review(task: i64) -> HostResult<Option<ReviewedPullRequest>> {
    let Some(Workflow {
        work,
        step: Step::Approved(commit),
        ..
    }) = store::workflow(task).await?
    else {
        return Ok(None);
    };
    let review = store::review(task, work, &commit).await?;
    match review {
        Review {
            commit: reviewed,
            verdict: Verdict::Approved { title, body, .. },
        } if reviewed == commit => Ok(Some(ReviewedPullRequest {
            commit,
            title,
            body,
        })),
        _ => Err(Refusal::conflict(
            "tasks.approval_unavailable",
            "The checked commit has no approved review receipt.",
        )),
    }
}

pub(crate) struct PendingCheck {
    pub handoff_id: i64,
    pub commit: Commit,
    pub operation: Option<Uuid>,
    pub merge_round: Option<MergeRound>,
    pub feedback_base: Option<Commit>,
}

pub(crate) async fn pending_check(task: i64) -> HostResult<Option<PendingCheck>> {
    Ok(match store::workflow(task).await? {
        Some(Workflow {
            step:
                Step::Checking {
                    handoff,
                    commit,
                    operation,
                },
            merge_round,
            feedback_base,
            ..
        }) => Some(PendingCheck {
            handoff_id: handoff,
            commit,
            operation,
            merge_round,
            feedback_base,
        }),
        _ => None,
    })
}

pub(crate) async fn record_check(task: i64, id: Uuid) -> HostResult<()> {
    let mut workflow = store::workflow(task).await?.ok_or_else(stale_check)?;
    let Step::Checking { operation, .. } = &mut workflow.step else {
        return Err(stale_check());
    };
    *operation = Some(id);
    store::save(task, &workflow).await
}

pub(crate) async fn record_publish(task: i64, operation: Option<Uuid>) -> HostResult<()> {
    let mut workflow = store::workflow(task)
        .await?
        .ok_or_else(|| store::invalid_record("missing approved task workflow"))?;
    workflow.publish_operation = operation;
    store::save(task, &workflow).await
}

/// What [`reconcile`] does for one active workflow.
#[derive(Debug, PartialEq, Eq)]
enum Recovery {
    /// Nothing is stuck.
    None,
    /// A prompt was saved but Conn never acknowledged it. Its request ID makes a resend idempotent.
    Dispatch,
    /// Work stopped without a result. Flag it unless the Operation still runs.
    Flag {
        operation: Option<Uuid>,
        reason: AttentionReason,
        message: &'static str,
    },
}

async fn recovery(task: i64, workflow: &Workflow, group: &Row) -> HostResult<Recovery> {
    let attention = group.attention.as_ref().map(|attention| attention.reason);
    let (operation, reason, message) = match &workflow.step {
        // A crash between the saved prompt and the Conn request leaves the turn pending forever.
        // A failed request already flags `TurnFailed` and waits for `task:start`.
        Step::Agent(ActiveAgent {
            turn: Turn::Pending { .. },
            ..
        }) if attention != Some(AttentionReason::TurnFailed) => return Ok(Recovery::Dispatch),
        Step::Checking { operation, .. } => (
            *operation,
            AttentionReason::CheckFailed,
            "The Project check did not finish. Use task:start to retry it.",
        ),
        Step::Approved(commit)
            if (workflow.publish_operation.is_some()
                || workflow.merge_round.is_some()
                || workflow.feedback_base.is_some()
                || (workflow.checked_mode == Some(publish::Mode::PrWhenDone)
                    && publish::mode(group).await? == publish::Mode::PrWhenDone))
                && !publish::already_published(task, commit).await? =>
        {
            (
                workflow.publish_operation,
                AttentionReason::PublishFailed,
                "Task publication did not finish. Use task:complete to retry it.",
            )
        }
        _ => return Ok(Recovery::None),
    };
    Ok(if attention == Some(reason) {
        Recovery::None
    } else {
        Recovery::Flag {
            operation,
            reason,
            message,
        }
    })
}

pub(crate) async fn reconcile(host: &dyn Host) -> HostResult<()> {
    for task in store::active_workflows().await? {
        let _lock = match host.try_lock(SLUG, &task.to_string()) {
            Ok(lock) => lock,
            Err(error) if error.code == "extension.busy" => continue,
            Err(error) => return Err(error),
        };
        let Some(workflow) = store::workflow(task).await? else {
            continue;
        };
        let group = tasks::find(task).await?;
        match recovery(task, &workflow, &group).await? {
            Recovery::None => {}
            Recovery::Dispatch => {
                tracing::info!(task, "Resending an unacknowledged task agent prompt");
                dispatch(host, task).await?;
            }
            Recovery::Flag {
                operation,
                reason,
                message,
            } => {
                if let Some(id) = operation
                    && host
                        .operation(id)
                        .await?
                        .is_some_and(|op| op.status == OperationStatus::Running)
                {
                    continue;
                }
                crate::flag_attention(task, reason, Some(message)).await?;
            }
        }
    }
    Ok(())
}

fn stale_check() -> Refusal {
    Refusal::conflict(
        "tasks.stale_check",
        "The checked commit is no longer the active candidate.",
    )
}

pub(crate) async fn check_finished(
    host: &dyn Host,
    task: i64,
    handoff: i64,
    commit: Commit,
    result: HostResult<Checked>,
) -> HostResult<()> {
    let _lock = host.lock(SLUG, &task.to_string()).await?;
    if !host.extension_enabled(SLUG).await? {
        return Err(Refusal::conflict(
            "extension.disabled",
            "Tasks is disabled.",
        ));
    }
    let failure = tasks::transaction(async {
        let workflow = checking(task, handoff, &commit).await?;
        let failure = match result {
            Ok(Checked { exit_code: 0, .. }) => {
                checked_delivery(task, workflow, commit).await?;
                None
            }
            Ok(checked) => {
                let message = format!("The Project check on {} exited with code {}.", commit.as_str(), checked.exit_code);
                // ADR 0223 gives the implementer three consecutive repair attempts per subtask.
                if workflow.check_failures < 3 {
                    let group = tasks::find(task).await?;
                    let work = tasks::find(workflow.work).await?;
                    let prompt = format!("{message}\n\nCheck output (tail):\n{}\n\nFix the failure and send a new delivery receipt.", checked.output);
                    let mut next = queue(&group, &work, workflow.orchestration, Role::Implementer, None, &prompt).await?;
                    next.check_failures = workflow.check_failures + 1;
                    next.merge_round = workflow.merge_round;
                    next.feedback_base = workflow.feedback_base;
                    store::save(task, &next).await?;
                } else {
                    check_attention(task, &message).await?;
                }
                Some(Refusal::conflict("tasks.check_failed", message))
            }
            Err(error) => {
                check_attention(task, &error.message).await?;
                Some(error)
            }
        };
        changed(task).await
            .map(|()| failure)
    }).await?;
    dispatch(host, task).await?;
    failure.map_or(Ok(()), Err)
}

async fn check_attention(task: i64, message: &str) -> HostResult<()> {
    tasks_store::flag(
        task,
        AttentionReason::CheckFailed,
        Some(message),
        Utc::now(),
    )
    .await?;
    Ok(())
}

async fn checking(task: i64, handoff: i64, commit: &Commit) -> HostResult<Workflow> {
    let workflow = store::workflow(task).await?.ok_or_else(stale_check)?;
    if !matches!(&workflow.step, Step::Checking { handoff: delivery, commit: candidate, .. }
        if *delivery == handoff && candidate == commit)
    {
        return Err(stale_check());
    }
    let group = tasks::find(task).await?;
    if tasks::status_of(&group)? != TaskStatus::Running {
        return Err(stale_check());
    }
    Ok(workflow)
}

async fn checked_delivery(task: i64, workflow: Workflow, commit: Commit) -> HostResult<()> {
    let group = tasks::find(task).await?;
    let work = tasks::find(workflow.work).await?;
    let instruction = format!(
        "Independently review checked commit {}. Use the review receipt to record your verdict.",
        commit.as_str()
    );
    let mut next = queue(
        &group,
        &work,
        workflow.orchestration,
        Role::Reviewer,
        Some(commit),
        &instruction,
    )
    .await?;
    next.checked_mode = Some(publish::mode(&group).await?);
    next.merge_round = workflow.merge_round;
    next.feedback_base = workflow.feedback_base;
    store::save(task, &next).await
}

#[cfg(test)]
mod tests;
