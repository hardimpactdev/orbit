use chrono::Utc;
use orbit_extension::{AcceptedTaskTurn, HostResult, Refusal};
use orbit_proto::{
    conn::{LineDiff, Usage},
    instance_check::Commit,
};
use serde::{Serialize, de::DeserializeOwned};

use super::{Agent, AgentState, Role, Workflow};
use crate::{
    model::{AgentScope, AttentionReason, TaskStatus},
    receipt::{Delivery, Review},
    store::{sql, ts},
};

pub(super) async fn group_for_instance(instance: i64) -> HostResult<Option<i64>> {
    sql("SELECT task_id FROM task_instances WHERE instance_id = ?1")?
        .bind(instance)
        .scalar()
        .await
        .map_err(crate::database_error)
}

pub(super) async fn active_workflows() -> HostResult<Vec<i64>> {
    sql(
        "SELECT w.task_id FROM task_workflows w JOIN tasks t ON t.id = w.task_id
         WHERE t.status IN ('running', 'reviewing', 'waiting_for_review')",
    )?
    .select()
    .await
    .map_err(crate::database_error)?
    .iter()
    .map(|r| r.try_get(0).map_err(crate::database_error))
    .collect()
}

pub(super) async fn workflow(task: i64) -> HostResult<Option<Workflow>> {
    sql("SELECT state FROM task_workflows WHERE task_id = ?1")?
        .bind(task)
        .scalar::<String>()
        .await
        .map_err(crate::database_error)?
        .map(|text| Workflow::decode(&text).map_err(invalid_record))
        .transpose()
}

/// The readable workflows of `tasks`, in one query, for read views only. A state that no longer decodes, such as
/// malformed JSON or an invalid time, is logged and left out, so one bad row never fails a whole `task:list` page or
/// `task:show`. The workflow itself still refuses it through [`workflow`].
pub(super) async fn workflows(tasks: &[i64]) -> HostResult<Vec<(i64, Workflow)>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let ids = serde_json::to_string(tasks).map_err(invalid_record)?;
    let rows = sql(
        "SELECT task_id, state FROM task_workflows WHERE task_id IN (SELECT value FROM json_each(?1))",
    )?
    .bind(ids)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut workflows = Vec::with_capacity(rows.len());
    for row in &rows {
        let task: i64 = row.try_get(0).map_err(crate::database_error)?;
        let state: String = row.try_get(1).map_err(crate::database_error)?;
        match Workflow::decode(&state) {
            Ok(workflow) => workflows.push((task, workflow)),
            Err(error) => {
                tracing::warn!(task_id = task, %error, "Skipping an unreadable task workflow state");
            }
        }
    }
    Ok(workflows)
}

pub(super) async fn save(task: i64, workflow: &Workflow) -> HostResult<()> {
    sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)
         ON CONFLICT (task_id) DO UPDATE SET state = excluded.state")?
    .bind(task)
    .bind(serde_json::to_string(workflow).map_err(invalid_record)?)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

pub(super) async fn agent_for(
    task: i64,
    work: i64,
    role: Role,
    scope: AgentScope,
) -> HostResult<i64> {
    let scope_id = match scope {
        AgentScope::PerSubtask => work,
        AgentScope::PerTaskGroup => task,
    };
    let project = crate::tasks::find(task).await?.project_id;
    // A queued agent can still be waiting for a wake. Its provisional choice
    // becomes a concrete launch selection only when roles::freeze records the request.
    let (selection, _) = crate::roles::effective(task, project, role).await?;
    sql("INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'idle', ?8)
            ON CONFLICT (task_id, scope_id, role) DO UPDATE SET state = 'idle', attention_reason = NULL, attention_message = NULL
            RETURNING id")?
        .bind(task)
        .bind(scope_id)
        .bind(role.as_str())
        .bind(scope.as_str())
        .bind(&selection.provider)
        .bind(&selection.model)
        .bind(selection.effort.as_deref().unwrap_or_default())
        .bind(ts(Utc::now()))
        .scalar::<i64>()
        .await.map_err(crate::database_error)?
        .ok_or_else(missing_agent)
}

pub(super) async fn agent(id: i64) -> HostResult<Agent> {
    let rows = sql("SELECT a.id, a.scope_id, a.role, a.scope, a.provider, a.model, a.effort, a.state,
                           a.environment_id, a.conversation_id, a.created_at, a.usage, a.line_diff, t.status,
                a.attention_reason, a.attention_message
                    FROM task_agents a JOIN tasks t ON t.id = a.scope_id WHERE a.id = ?1")?
        .bind(id)
        .select_one()
        .await.map_err(crate::database_error)?
        .ok_or_else(missing_agent)?;
    Agent::from_row(&rows)
}

pub(crate) async fn agents(task: i64, work: Option<i64>) -> HostResult<Vec<Agent>> {
    sql(
        "SELECT a.id, a.scope_id, a.role, a.scope, a.provider, a.model, a.effort, a.state,
                a.environment_id, a.conversation_id, a.created_at, a.usage, a.line_diff, t.status,
                a.attention_reason, a.attention_message
         FROM task_agents a JOIN tasks t ON t.id = a.scope_id
         WHERE a.task_id = ?1 AND (?2 IS NULL OR a.scope_id = ?2 OR a.scope = 'per_task_group')
         ORDER BY a.id",
    )?
    .bind(task)
    .bind(work)
    .select()
    .await
    .map_err(crate::database_error)?
    .iter()
    .map(Agent::from_row)
    .collect()
}

/// Stores the metrics Conn reported for exactly `agent`'s conversation `conversation` on `environment`, on the agent's
/// row and on that conversation's own record. A reply about a conversation the agent no longer holds is stale, from an
/// earlier attempt, and changes neither.
pub(crate) async fn save_metrics(
    agent: i64,
    (environment, conversation): (&str, &str),
    usage: Option<&Usage>,
    diff: Option<&LineDiff>,
) -> HostResult<()> {
    let usage = usage.map(encode).transpose()?;
    let diff = diff.map(encode).transpose()?;
    crate::conversations::save_metrics(
        agent,
        environment,
        conversation,
        usage.as_deref(),
        diff.as_deref(),
    )
    .await?;
    sql(
        "UPDATE task_agents SET usage = coalesce(?4, usage), line_diff = coalesce(?5, line_diff)
         WHERE id = ?1 AND environment_id = ?2 AND conversation_id = ?3",
    )?
    .bind(agent)
    .bind(environment)
    .bind(conversation)
    .bind(usage)
    .bind(diff)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

pub(crate) fn metric<T: DeserializeOwned>(
    row: &laravel::db::Row,
    column: usize,
) -> HostResult<Option<T>> {
    row.try_get::<Option<String>>(column)
        .map_err(crate::database_error)?
        .map(|text| serde_json::from_str(&text).map_err(invalid_record))
        .transpose()
}

/// Records `agent`'s accepted turn: its current conversation, and that conversation's lasting record.
pub(super) async fn accept(agent: i64, accepted: &AcceptedTaskTurn) -> HostResult<()> {
    sql("UPDATE task_agents SET state = 'working', attention_reason = NULL, attention_message = NULL, environment_id = ?2, conversation_id = ?3 WHERE id = ?1")?
        .bind(agent)
        .bind(&accepted.environment_id)
        .bind(&accepted.thread_id)
        .statement()
        .await.map_err(crate::database_error)?;
    crate::conversations::accept(agent, &accepted.environment_id, &accepted.thread_id).await
}

/// Sets the selection an agent without a conversation launches with. No turn ran on its earlier selection.
pub(crate) async fn relaunch_selection(
    agent: i64,
    selection: &crate::roles::Selection,
) -> HostResult<()> {
    sql(
        "UPDATE task_agents SET provider = ?2, model = ?3, effort = ?4
         WHERE id = ?1 AND conversation_id IS NULL",
    )?
    .bind(agent)
    .bind(&selection.provider)
    .bind(&selection.model)
    .bind(selection.effort.as_deref().unwrap_or_default())
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Starts the agent's next turn in a new Conn conversation. Its earlier conversation stays in the task's history.
pub(super) async fn new_conversation(agent: i64) -> HostResult<()> {
    sql("UPDATE task_agents SET environment_id = NULL, conversation_id = NULL, usage = NULL, line_diff = NULL
         WHERE id = ?1")?
    .bind(agent)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Sets the agent's state. The agent no longer holds an attention reason: [`attend`] sets one with its state.
pub(super) async fn state(agent: i64, state: AgentState) -> HostResult<()> {
    sql("UPDATE task_agents SET state = ?2, attention_reason = NULL, attention_message = NULL WHERE id = ?1")?
        .bind(agent)
        .bind(state.as_str())
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// Sets the agent's state with the attention reason it holds and its safe plain-language message.
pub(super) async fn attend(
    agent: i64,
    state: AgentState,
    reason: AttentionReason,
    message: Option<&str>,
) -> HostResult<()> {
    sql("UPDATE task_agents SET state = ?2, attention_reason = ?3, attention_message = ?4 WHERE id = ?1")?
        .bind(agent)
        .bind(state.as_str())
        .bind(reason.as_str())
        .bind(message)
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// The attention one of the task's agents still holds, the most recently created agent's first.
pub(super) async fn agent_attention(
    task: i64,
) -> HostResult<Option<(AttentionReason, Option<String>)>> {
    let Some(row) = sql("SELECT attention_reason, attention_message FROM task_agents
         WHERE task_id = ?1 AND attention_reason IS NOT NULL ORDER BY id DESC LIMIT 1")?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    let reason: String = row.try_get(0).map_err(crate::database_error)?;
    let reason = reason.parse().map_err(invalid_record)?;
    Ok(Some((
        reason,
        row.try_get(1).map_err(crate::database_error)?,
    )))
}

pub(crate) async fn stop(task: i64) -> HostResult<()> {
    sql("DELETE FROM task_workflows WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await
        .map_err(crate::database_error)?;
    sql("UPDATE task_agents SET state = 'stopped', attention_reason = NULL, attention_message = NULL WHERE task_id = ?1
         AND state IN ('idle', 'working', 'asking_for_input', 'awaiting_approval')")?
    .bind(task)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

pub(super) async fn progress(task: i64, work: i64, status: TaskStatus) -> HostResult<()> {
    sql("UPDATE tasks
         SET status = ?3, started_at = coalesce(started_at, ?4), updated_at = ?4,
             ended_at = CASE WHEN id = ?2 AND ?3 = 'completed' THEN ?4 ELSE ended_at END
         WHERE id = ?1 OR id = ?2")?
    .bind(task)
    .bind(work)
    .bind(status.as_str())
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

pub(super) enum Receipt<'a> {
    Delivery(&'a Delivery),
    Review(&'a Review),
}

impl Receipt<'_> {
    fn encoded(&self) -> HostResult<(&str, &Commit, String)> {
        let (kind, commit, json) = match self {
            Self::Delivery(receipt) => ("delivery", &receipt.candidate_commit, encode(receipt)?),
            Self::Review(receipt) => ("review", receipt.commit(), encode(receipt)?),
        };
        Ok((kind, commit, json))
    }
}

fn encode(receipt: &impl Serialize) -> HostResult<String> {
    serde_json::to_string(receipt).map_err(invalid_record)
}

/// Whether `task` already has any recorded delivery or review handoff row.
pub(super) async fn has_handoffs(task: i64) -> HostResult<bool> {
    Ok(
        sql("SELECT EXISTS(SELECT 1 FROM task_handoffs WHERE task_id = ?1)")?
            .bind(task)
            .scalar::<i64>()
            .await
            .map_err(crate::database_error)?
            .unwrap_or(0)
            != 0,
    )
}

pub(super) async fn handoff(
    task: i64,
    work: i64,
    agent: i64,
    run: &str,
    receipt: Receipt<'_>,
) -> HostResult<i64> {
    // Check the saved task again at the write boundary, including explicit recovery.
    let mut items = crate::tasks::find(task)
        .await?
        .objectives
        .unwrap_or_default();
    match receipt {
        Receipt::Delivery(delivery) => delivery.validate_objectives(&items),
        Receipt::Review(review) => review.validate_objectives(&items),
    }
    .map_err(invalid_record)?;
    let (kind, commit, json) = receipt.encoded()?;
    let id = sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id")?
        .bind(task)
        .bind(work)
        .bind(agent)
        .bind(run)
        .bind(kind)
        .bind(commit.as_str())
        .bind(json)
        .bind(ts(Utc::now()))
        .scalar::<i64>()
        .await.map_err(crate::database_error)?
        .ok_or_else(|| invalid_record("missing handoff ID"))?;
    if matches!(receipt, Receipt::Delivery(_)) && !items.is_empty() {
        // Coverage was exact. Persist progress in the handoff transaction, never on a review.
        for item in &mut items {
            item.checked = true;
        }
        sql("UPDATE tasks SET objectives = ?2 WHERE id = ?1")?
            .bind(task)
            .bind(crate::store::objectives_text(Some(&items)))
            .update()
            .await
            .map_err(crate::database_error)?;
    }
    Ok(id)
}

/// The latest verdict on `commit` in this piece of work: an approval or a change request. A blocked review is no
/// verdict on the commit, so it is skipped.
pub(super) async fn review(task: i64, work: i64, commit: &Commit) -> HostResult<Review> {
    let text = sql("SELECT receipt FROM task_handoffs
                    WHERE task_id = ?1 AND work_id = ?2 AND kind = 'review' AND commit_sha = ?3
                      AND coalesce(json_extract(receipt, '$.verdict'), '') <> 'blocked'
                    ORDER BY id DESC LIMIT 1")?
    .bind(task)
    .bind(work)
    .bind(commit.as_str())
    .scalar::<String>()
    .await
    .map_err(crate::database_error)?
    .ok_or_else(|| invalid_record("missing review receipt for the checked commit"))?;
    serde_json::from_str(&text).map_err(invalid_record)
}

/// The latest approved commit of each piece of work in task `task`, oldest approval first.
pub(super) async fn approvals(task: i64) -> HostResult<Vec<(i64, Commit)>> {
    let rows = sql("SELECT work_id, commit_sha FROM task_handoffs
                    WHERE task_id = ?1 AND kind = 'review' AND json_extract(receipt, '$.verdict') = 'approved'
                    ORDER BY id")?
    .bind(task)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut approvals: Vec<(i64, Commit)> = Vec::new();
    for row in &rows {
        let work: i64 = row.try_get(0).map_err(crate::database_error)?;
        let sha: String = row.try_get(1).map_err(crate::database_error)?;
        let commit =
            Commit::parse(&sha).ok_or_else(|| invalid_record("invalid approved commit"))?;
        approvals.retain(|(other, _)| *other != work);
        approvals.push((work, commit));
    }
    Ok(approvals)
}

/// A bound task keeps its actual runner even if its Project changes placement.
pub(crate) async fn provisioned_runner(task: i64) -> HostResult<Option<crate::runner::Runner>> {
    Ok(checkout(task).await?.and_then(|copy| copy.runner))
}

/// The task Instance's checkout as the Gateway records it: its branch, the commit it started from, its effective
/// root (the Instance's, else its Project's), and the macOS node and `VMPal` template it was cloned on, which a Linux
/// Instance does not have. `None` before the task has an Instance.
pub(super) async fn checkout(task: i64) -> HostResult<Option<super::context::Checkout>> {
    sql(
        "SELECT i.branch, i.starting_commit, COALESCE(i.root, p.root), i.node, v.template
         FROM task_instances t JOIN instances i ON i.id = t.instance_id
         LEFT JOIN projects p ON p.id = i.project_id
         LEFT JOIN instance_vm_templates v ON v.instance_id = i.id
         WHERE t.task_id = ?1",
    )?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| {
        let starting: Option<String> = row.try_get(1).map_err(crate::database_error)?;
        Ok(super::context::Checkout {
            branch: row.try_get(0).map_err(crate::database_error)?,
            base: starting.as_deref().and_then(Commit::parse),
            root: row.try_get(2).map_err(crate::database_error)?,
            runner: crate::runner::Runner::from_columns(
                row.try_get(3).map_err(crate::database_error)?,
                row.try_get(4).map_err(crate::database_error)?,
            ),
        })
    })
    .transpose()
}

pub(crate) fn invalid_record(error: impl std::fmt::Display) -> Refusal {
    crate::database_error(laravel::Error::msg(error.to_string()))
}

fn missing_agent() -> Refusal {
    invalid_record("missing task agent")
}
