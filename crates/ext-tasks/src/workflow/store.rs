use chrono::Utc;
use orbit_extension::{AcceptedTaskTurn, HostResult, Refusal};
use orbit_proto::instance_check::Commit;
use serde::Serialize;

use super::{Agent, AgentState, Role, Workflow};
use crate::{
    model::{AgentScope, TaskStatus},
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

pub(super) async fn workflow(task: i64) -> HostResult<Option<Workflow>> {
    sql("SELECT state FROM task_workflows WHERE task_id = ?1")?
        .bind(task)
        .scalar::<String>()
        .await
        .map_err(crate::database_error)?
        .map(|text| serde_json::from_str(&text).map_err(invalid_record))
        .transpose()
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
    let (provider, model, effort) = role.profile();
    sql("INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'idle', ?8)
            ON CONFLICT (task_id, scope_id, role) DO UPDATE SET state = 'idle'
            RETURNING id")?
        .bind(task)
        .bind(scope_id)
        .bind(role.as_str())
        .bind(scope.as_str())
        .bind(provider)
        .bind(model)
        .bind(effort)
        .bind(ts(Utc::now()))
        .scalar::<i64>()
        .await.map_err(crate::database_error)?
        .ok_or_else(missing_agent)
}

pub(super) async fn agent(id: i64) -> HostResult<Agent> {
    let rows = sql("SELECT id, scope_id, role, scope, provider, model, effort, state,
                           environment_id, conversation_id, created_at FROM task_agents WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await.map_err(crate::database_error)?
        .ok_or_else(missing_agent)?;
    Agent::from_row(&rows)
}

pub(crate) async fn agents(task: i64, work: Option<i64>) -> HostResult<Vec<Agent>> {
    sql("SELECT id, scope_id, role, scope, provider, model, effort, state,
                environment_id, conversation_id, created_at
         FROM task_agents WHERE task_id = ?1 AND (?2 IS NULL OR scope_id = ?2 OR scope = 'per_task_group')
         ORDER BY id")?
        .bind(task)
        .bind(work)
        .select()
        .await.map_err(crate::database_error)?
        .iter()
        .map(Agent::from_row)
        .collect()
}

pub(super) async fn accept(agent: i64, accepted: &AcceptedTaskTurn) -> HostResult<()> {
    sql("UPDATE task_agents SET state = 'working', environment_id = ?2, conversation_id = ?3 WHERE id = ?1")?
        .bind(agent)
        .bind(&accepted.environment_id)
        .bind(&accepted.thread_id)
        .statement()
        .await.map_err(crate::database_error)?;
    Ok(())
}

pub(super) async fn state(agent: i64, state: AgentState) -> HostResult<()> {
    sql("UPDATE task_agents SET state = ?2 WHERE id = ?1")?
        .bind(agent)
        .bind(state.as_str())
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

pub(crate) async fn stop(task: i64) -> HostResult<()> {
    sql("DELETE FROM task_workflows WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await
        .map_err(crate::database_error)?;
    sql("UPDATE task_agents SET state = 'stopped' WHERE task_id = ?1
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
            Self::Review(receipt) => ("review", &receipt.commit, encode(receipt)?),
        };
        Ok((kind, commit, json))
    }
}

fn encode(receipt: &impl Serialize) -> HostResult<String> {
    serde_json::to_string(receipt).map_err(invalid_record)
}

pub(super) async fn handoff(
    task: i64,
    work: i64,
    agent: i64,
    run: &str,
    receipt: Receipt<'_>,
) -> HostResult<i64> {
    let (kind, commit, json) = receipt.encoded()?;
    sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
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
        .ok_or_else(|| invalid_record("missing handoff ID"))
}

pub(super) fn invalid_record(error: impl std::fmt::Display) -> Refusal {
    crate::database_error(laravel::Error::msg(error.to_string()))
}

fn missing_agent() -> Refusal {
    invalid_record("missing task agent")
}
