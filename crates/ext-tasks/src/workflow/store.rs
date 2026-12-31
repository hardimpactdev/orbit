use chrono::{DateTime, Utc};
use orbit_extension::{AcceptedTaskTurn, HostResult, Refusal};
use orbit_proto::{
    conn::{LineDiff, Usage},
    instance_check::{Commit, MergeRound},
    rpc::DeliveryEvidence,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use uuid::Uuid;

use super::{Agent, AgentState, Role, Step, Workflow};
use crate::{
    model::{AttentionReason, TaskStatus},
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

fn strip_manual_managed_draft(workflow: &mut Workflow, task_mode: &str) {
    if task_mode != "autopilot" {
        workflow.review.delivery = None;
        workflow.review.draft = None;
        workflow.review.restore = None;
    }
}

pub(super) async fn workflow(task: i64) -> HostResult<Option<Workflow>> {
    let Some(row) = sql("SELECT w.state, t.task_mode
         FROM task_workflows w
         JOIN tasks t ON t.id = w.task_id
         WHERE w.task_id = ?1")?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    let text: String = row.try_get(0).map_err(crate::database_error)?;
    let mode: String = row.try_get(1).map_err(crate::database_error)?;
    let mut workflow = Workflow::decode(&text).map_err(invalid_record)?;
    strip_manual_managed_draft(&mut workflow, &mode);
    // Rarely needed, and every step of the workflow holds this future.
    Box::pin(recover_history(task, &mut workflow)).await?;
    Ok(Some(workflow))
}

/// Builds the review history of a workflow saved before it was kept, from the review handoffs since the task's last
/// approval. The saved count proves nothing about the open loop once an approval bounds it: it left out reviews that red
/// CI or a conflict took along, and it went on past an approval that red CI sent back. Without an approval it still says
/// how many handoffs are gone. A receipt that is gone or unreadable leaves its findings unknown, never empty.
async fn recover_history(task: i64, workflow: &mut Workflow) -> HostResult<()> {
    if std::mem::replace(&mut workflow.keeps_history, true) {
        return Ok(());
    }
    let counted = usize::from(std::mem::take(&mut workflow.review.legacy_count));
    if matches!(workflow.step, Step::Approved(_)) {
        return Ok(());
    }
    let rows = sql(
        "SELECT h.id, h.commit_sha, h.receipt FROM task_handoffs h
         WHERE h.task_id = ?1 AND h.kind = 'review'
           AND CASE WHEN json_valid(h.receipt) THEN coalesce(json_extract(h.receipt, '$.verdict'), '') ELSE '' END <> 'blocked'
         ORDER BY h.id",
    )?
    .bind(task)
    .select()
    .await
    .map_err(crate::database_error)?;
    // One review runs at a time, also when an earlier version kept a fix-up on a subtask, so the order is the loop's.
    let mut open = Vec::new();
    let mut bounded = false;
    for row in &rows {
        let handoff: i64 = row.try_get(0).map_err(crate::database_error)?;
        let commit: String = row.try_get(1).map_err(crate::database_error)?;
        let text: String = row.try_get(2).map_err(crate::database_error)?;
        let review = serde_json::from_str::<Review>(&text).ok();
        if matches!(review, Some(Review::Approved { .. })) {
            open.clear();
            bounded = true;
        } else {
            open.push((handoff, Commit::parse(&commit), review));
        }
    }
    // The last rejected commit has a review of its own, unless an approval of it went back for red CI.
    if let Some(rejected) = &workflow.review.rejected
        && !open
            .iter()
            .any(|(_, commit, _)| commit.as_ref() == Some(rejected))
    {
        let approved = match find_review(task, rejected, None).await? {
            Some((_, review)) => Some(review),
            None => super::carry::verdict(task, rejected).await?,
        }
        .is_some_and(|review| matches!(review, Review::Approved { .. }));
        if approved {
            bounded = true;
        } else {
            open.push((0, Some(rejected.clone()), None));
        }
    }
    let history = &mut workflow.review.history;
    if !bounded {
        history.spend(counted.saturating_sub(open.len()));
    }
    for (handoff, commit, review) in open {
        match review {
            Some(review) => history.reconcile(handoff, &review),
            None => history.lose(handoff, commit),
        }
    }
    Ok(())
}

/// The readable workflows of `tasks`, in one query, for read views only. A state that no longer decodes, such as
/// malformed JSON or an invalid time, is logged and left out, so one bad row never fails a whole `task:list` page or
/// `task:show`. The workflow itself still refuses it through [`workflow`].
pub(super) async fn workflows(tasks: &[i64]) -> HostResult<Vec<(i64, Workflow)>> {
    let ids = serde_json::to_string(tasks).map_err(invalid_record)?;
    let rows = sql("SELECT w.task_id, w.state, t.task_mode
         FROM task_workflows w
         JOIN tasks t ON t.id = w.task_id
         WHERE w.task_id IN (SELECT value FROM json_each(?1))")?
    .bind(ids)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut workflows = Vec::with_capacity(rows.len());
    for row in &rows {
        let task: i64 = row.try_get(0).map_err(crate::database_error)?;
        let state: String = row.try_get(1).map_err(crate::database_error)?;
        let mode: String = row.try_get(2).map_err(crate::database_error)?;
        match Workflow::decode(&state) {
            Ok(mut workflow) => {
                strip_manual_managed_draft(&mut workflow, &mode);
                workflows.push((task, workflow));
            }
            Err(error) => {
                tracing::warn!(task_id = task, %error, "Skipping an unreadable task workflow state");
            }
        }
    }
    Ok(workflows)
}

/// The Operations of `ids` that still run, in one query, for read views only.
pub(super) async fn running_operations(
    ids: &[String],
) -> HostResult<std::collections::HashSet<String>> {
    let ids = serde_json::to_string(ids).map_err(invalid_record)?;
    sql("SELECT id FROM operations WHERE id IN (SELECT value FROM json_each(?1)) AND status IN ('queued', 'running')")?
        .bind(ids)
        .select()
        .await
        .map_err(crate::database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(crate::database_error))
        .collect()
}

/// Saves `workflow`. A manual task that pauses at gates is saved as [`super::ManualStep`] describes.
pub(super) async fn save(task: i64, workflow: &Workflow) -> HostResult<()> {
    let mut state = serde_json::to_value(workflow).map_err(invalid_record)?;
    if workflow.interactive.is_none()
        && let Some(implementer) = manual_implementer(task).await?
    {
        state["manual"] = json!({
            "step": state["step"].take(),
            "publish_operation": state["publish_operation"].take(),
        });
        state["step"] = json!({"InteractiveIdle": {"agent_id": implementer}});
        state["interactive"] = json!({"turns": 0});
    }
    sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)
         ON CONFLICT (task_id) DO UPDATE SET state = excluded.state")?
    .bind(task)
    .bind(state.to_string())
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// The implementer of `task` when it is manual.
async fn manual_implementer(task: i64) -> HostResult<Option<i64>> {
    sql(
        "SELECT a.id FROM tasks t JOIN task_agents a ON a.task_id = t.id AND a.role = 'implementer'
         WHERE t.id = ?1 AND t.task_mode = 'manual' ORDER BY a.id DESC LIMIT 1",
    )?
    .bind(task)
    .scalar::<i64>()
    .await
    .map_err(crate::database_error)
}

pub(super) async fn agent_for(task: i64, role: Role) -> HostResult<i64> {
    let project = crate::tasks::find(task).await?.project_id;
    // A queued agent can still be waiting for a wake. Its provisional choice
    // becomes a concrete launch selection only when roles::freeze records the request.
    let (selection, _) = crate::roles::effective(task, project, role).await?;
    sql("INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'idle', ?8)
            ON CONFLICT (task_id, scope_id, role) DO UPDATE SET state = 'idle', attention_reason = NULL, attention_message = NULL
            RETURNING id")?
        .bind(task)
        .bind(task)
        .bind(role.as_str())
        .bind("per_task_group")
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
/// earlier attempt, and changes neither. A reply asked for (`asked_at`) before the stored one was is late and changes
/// neither. Called inside a transaction.
pub(crate) async fn save_metrics(
    agent: i64,
    (environment, conversation): (&str, &str),
    usage: Option<&Usage>,
    diff: Option<&LineDiff>,
    asked_at: DateTime<Utc>,
) -> HostResult<()> {
    let usage = usage.map(encode).transpose()?;
    let diff = diff.map(encode).transpose()?;
    crate::conversations::save_metrics(
        agent,
        environment,
        conversation,
        usage.as_deref(),
        diff.as_deref(),
        asked_at,
    )
    .await?;
    sql(
        "UPDATE task_agents SET usage = coalesce(?4, usage), line_diff = coalesce(?5, line_diff)
         WHERE id = ?1 AND environment_id = ?2 AND conversation_id = ?3
           AND NOT EXISTS (SELECT 1 FROM task_agent_conversations
                           WHERE agent_id = ?1 AND environment_id = ?2 AND conversation_id = ?3
                             AND metrics_updated_at > ?6)",
    )?
    .bind(agent)
    .bind(environment)
    .bind(conversation)
    .bind(usage)
    .bind(diff)
    .bind(ts(asked_at))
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

/// The attention one of the task's agents still holds, with that agent, the most recently created agent's first.
pub(super) async fn agent_attention(
    task: i64,
) -> HostResult<Option<(i64, AttentionReason, Option<String>)>> {
    let Some(row) = sql(
        "SELECT id, attention_reason, attention_message FROM task_agents
         WHERE task_id = ?1 AND attention_reason IS NOT NULL ORDER BY id DESC LIMIT 1",
    )?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    let reason: String = row.try_get(1).map_err(crate::database_error)?;
    Ok(Some((
        row.try_get(0).map_err(crate::database_error)?,
        AttentionReason::stored(&reason),
        row.try_get(2).map_err(crate::database_error)?,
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

pub(crate) async fn progress(task: i64, status: TaskStatus) -> HostResult<()> {
    sql(
        "UPDATE tasks SET status=?2, started_at=coalesce(started_at,?3), updated_at=?3
         WHERE id=?1 AND parent_id IS NULL",
    )?
    .bind(task)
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

/// Exactly delivery `handoff` of `commit` in `task`. `None` when no such delivery is kept or it cannot be read.
pub(super) async fn delivery(
    task: i64,
    handoff: i64,
    commit: &Commit,
) -> HostResult<Option<Delivery>> {
    Ok(named_delivery(task, handoff, commit)
        .await?
        .map(|(_, delivery)| delivery))
}

/// [`delivery`] with the handoff ID its receipt is named after.
pub(super) async fn named_delivery(
    task: i64,
    handoff: i64,
    commit: &Commit,
) -> HostResult<Option<(String, Delivery)>> {
    let row = sql("SELECT run_id, receipt FROM task_handoffs
         WHERE id = ?1 AND task_id = ?2 AND kind = 'delivery' AND commit_sha = ?3")?
    .bind(handoff)
    .bind(task)
    .bind(commit.as_str())
    .select_one()
    .await
    .map_err(crate::database_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: String = row.try_get(0).map_err(crate::database_error)?;
    let text: String = row.try_get(1).map_err(crate::database_error)?;
    Ok(serde_json::from_str(&text)
        .ok()
        .map(|delivery| (id, delivery)))
}

/// The files a review of `commit` may read: those of the delivery whose check the review follows. `None` when it has none.
pub(super) async fn review_evidence(
    task: i64,
    commit: &Commit,
) -> HostResult<Option<DeliveryEvidence>> {
    let Some(check) = crate::task_checks::observation(task, task, commit).await? else {
        return Ok(None);
    };
    Ok(named_delivery(task, check.handoff, commit)
        .await?
        .and_then(|(id, delivery)| {
            Some(DeliveryEvidence {
                delivery: Uuid::parse_str(&id).ok()?,
                digest: delivery.attachments_digest()?,
            })
        }))
}

/// The assumptions of exactly delivery `handoff` of `commit`, as lines to show. None when that delivery recorded none.
pub(super) async fn assumptions(
    task: i64,
    handoff: i64,
    commit: &Commit,
) -> HostResult<Vec<String>> {
    Ok(delivery(task, handoff, commit)
        .await?
        .map_or_default(|delivery| delivery.assumption_lines()))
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
    let mut group = crate::tasks::find(task).await?;
    let items = group
        .objectives
        .as_mut()
        .ok_or_else(|| invalid_record("missing task objectives"))?;
    match receipt {
        Receipt::Delivery(delivery) => delivery.validate_objectives(items),
        Receipt::Review(review) => review.validate_objectives(items),
    }
    .map_err(invalid_record)?;
    let (kind, commit, json) = receipt.encoded()?;
    // What a review assessed, so its approval is never carried past other objectives or another base.
    let (assessed, base) = match receipt {
        Receipt::Review(_) => {
            let round = workflow(task).await?.and_then(|saved| saved.merge_round);
            (
                Some(super::carry::digest(items)?),
                review_base(task, round.as_ref()).await?,
            )
        }
        Receipt::Delivery(_) => (None, None),
    };
    let id = sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at, objectives_sha256, assessed_base)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id")?
        .bind(task)
        .bind(work)
        .bind(agent)
        .bind(run)
        .bind(kind)
        .bind(commit.as_str())
        .bind(json)
        .bind(ts(Utc::now()))
        .bind(assessed)
        .bind(base.as_ref().map(Commit::as_str))
        .scalar::<i64>()
        .await.map_err(crate::database_error)?
        .ok_or_else(|| invalid_record("missing handoff ID"))?;
    if matches!(receipt, Receipt::Delivery(_)) {
        // Coverage was exact. Persist progress in the handoff transaction, never on a review.
        for item in items.iter_mut() {
            item.checked = true;
        }
        sql("UPDATE tasks SET objectives = ?2 WHERE id = ?1")?
            .bind(task)
            .bind(crate::store::objectives_text(Some(items)))
            .update()
            .await
            .map_err(crate::database_error)?;
    }
    Ok(id)
}

/// The latest verdict on `commit` in this piece of work: an approval or a change request. A blocked review is no
/// verdict on the commit, so it is skipped. A head without its own review answers the approval carried to it, if any.
pub(super) async fn review(task: i64, commit: &Commit) -> HostResult<Review> {
    review_at(task, commit, None).await
}

/// A saved draft rejection belongs to its exact handoff, even across a restart.
pub(super) async fn review_at(
    task: i64,
    commit: &Commit,
    handoff: Option<i64>,
) -> HostResult<Review> {
    verdict_at(task, commit, handoff)
        .await
        .map(|(_, review)| review)
}

/// [`review_at`] with the handoff of the review itself. A carried approval has none on this commit.
pub(super) async fn verdict_at(
    task: i64,
    commit: &Commit,
    handoff: Option<i64>,
) -> HostResult<(Option<i64>, Review)> {
    if let Some((id, review)) = find_review(task, commit, handoff).await? {
        return Ok((Some(id), review));
    }
    if handoff.is_none()
        && let Some(review) = super::carry::verdict(task, commit).await?
    {
        return Ok((None, review));
    }
    Err(missing_review())
}

async fn find_review(
    task: i64,
    commit: &Commit,
    handoff: Option<i64>,
) -> HostResult<Option<(i64, Review)>> {
    sql("SELECT h.id, h.receipt FROM task_handoffs h
                    LEFT JOIN task_workflows w ON w.task_id=h.task_id
                    WHERE h.task_id=?1 AND h.kind='review' AND h.commit_sha=?2 AND (?3 IS NULL OR h.id=?3)
                      AND coalesce(json_extract(w.state,'$.review.migrated')=json_array(h.work_id,h.id), h.work_id=h.task_id)
                      AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'
                    ORDER BY h.id DESC LIMIT 1")?
    .bind(task)
    .bind(commit.as_str())
    .bind(handoff)
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| {
        let text: String = row.try_get(1).map_err(crate::database_error)?;
        Ok((
            row.try_get(0).map_err(crate::database_error)?,
            serde_json::from_str(&text).map_err(invalid_record)?,
        ))
    })
    .transpose()
}

/// A bound task keeps its actual runner even if its Project changes placement.
pub(crate) async fn provisioned_runner(task: i64) -> HostResult<Option<crate::runner::Runner>> {
    Ok(checkout(task).await?.and_then(|copy| copy.runner))
}

/// The base a reviewer compares the whole task with: the pinned one of a conflict round, otherwise the starting commit.
pub(super) async fn review_base(
    task: i64,
    round: Option<&MergeRound>,
) -> HostResult<Option<Commit>> {
    match round {
        Some(round) => Ok(Some(round.base.clone())),
        None => Ok(checkout(task).await?.and_then(|copy| copy.base)),
    }
}

/// The task Instance's checkout as the Hub records it: its branch, the commit it started from, its effective
/// root (the Instance's, else its Project's), and the macOS node and `VMPal` template it was cloned on, which a Linux
/// Instance does not have. `None` before the task has an Instance.
pub(super) async fn checkout(task: i64) -> HostResult<Option<super::context::Checkout>> {
    sql(
        "SELECT i.branch, i.starting_commit, COALESCE(i.root, p.root), i.node, (SELECT name FROM nodes WHERE id = i.node), v.template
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
                row.try_get(5).map_err(crate::database_error)?,
            ),
        })
    })
    .transpose()
}

pub(crate) fn invalid_record(error: impl std::fmt::Display) -> Refusal {
    crate::database_error(laravel::Error::msg(error.to_string()))
}

fn missing_review() -> Refusal {
    invalid_record("missing review receipt for the checked commit")
}

fn missing_agent() -> Refusal {
    invalid_record("missing task agent")
}
