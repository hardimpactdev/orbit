//! The agent turns the owner of a task was told (`task_owner_turns`), until each one's end reached it.
//!
//! Conn wakes the owner for the end of a turn it attached. It reads the agent's thread for that, and nobody can once the
//! task instance sleeps or is gone. So the Hub brings the result of every turn that ended before, from the history it read
//! while the instance was awake ([`crate::capture`]). Conn takes the first result it gets for a run.
//!
//! A result needs a confirmed end. The Hub decided its own turns. A run that the owner's message started in the agent's
//! thread, or the agent's background work, it knows only from Conn: [`confirm`] asks while the instance is awake.

use orbit_extension::{Host, HostResult, TaskTurnStatus};
use orbit_hub_operations::turn_failure::TurnFailureReason;
use orbit_proto::conn::{DeliveredAgent, FinishedAgent, ThreadActivity, TurnEnd, is_later_run};
use tokio::time::Instant;

use crate::{
    store::{self, sql},
    turn_failures,
};

/// The most characters of an agent's reply that a result brings.
const MAX_REPLY_CHARS: usize = 32_000;

const UNREAD: &str =
    "The turn ended, but its last reply could not be read while its task instance was awake.";

/// One row of the ledger.
struct Turn {
    agent: DeliveredAgent,
    sequence: i64,
    /// The Hub brought its result, or woke the owner for its end.
    over: bool,
    /// How Conn said it ended, for a run that the Hub sent no prompt.
    ended: Option<TurnEnd>,
}

pub(super) async fn known(task: i64, run: &str) -> HostResult<bool> {
    Ok(
        sql("SELECT 1 FROM task_owner_turns WHERE task_id = ?1 AND run_id = ?2")?
            .bind(task)
            .bind(run)
            .scalar::<i64>()
            .await
            .map_err(store::Error::from)?
            .is_some(),
    )
}

/// The owner is told `agent`'s turn by event `sequence`.
pub(super) async fn tell(task: i64, agent: &DeliveredAgent, sequence: i64) -> HostResult<()> {
    let text = serde_json::to_string(agent)
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    sql("INSERT INTO task_owner_turns (task_id, run_id, agent, sequence) VALUES (?1, ?2, ?3, ?4)")?
        .bind(task)
        .bind(&agent.run_id)
        .bind(text)
        .bind(sequence)
        .statement()
        .await
        .map_err(store::Error::from)?;
    Ok(())
}

/// The task changed its owner: what the earlier one was told says nothing about the next.
pub(super) async fn forget(task: i64) -> HostResult<()> {
    sql("DELETE FROM task_owner_turns WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await
        .map_err(store::Error::from)?;
    Ok(())
}

/// Conn confirmed run `run` in its answer to event `sequence`. An answer to an event from before this ownership confirms
/// nothing of it. Nothing takes a confirmation back: the subagent is there, whatever Conn could not tell later.
pub(super) async fn attached(task: i64, run: &str, sequence: u64) -> HostResult<()> {
    sql("UPDATE task_owner_turns SET attached = 1 WHERE task_id = ?1 AND run_id = ?2 AND sequence <= ?3")?
        .bind(task)
        .bind(run)
        .bind(i64::try_from(sequence).unwrap_or(i64::MAX))
        .statement()
        .await
        .map_err(store::Error::from)?;
    Ok(())
}

/// The Hub woke the owner for the end of run `run` itself.
pub(super) async fn woken(task: i64, run: &str) -> HostResult<()> {
    sql("UPDATE task_owner_turns SET woken = 1 WHERE task_id = ?1 AND run_id = ?2")?
        .bind(task)
        .bind(run)
        .statement()
        .await
        .map_err(store::Error::from)?;
    Ok(())
}

/// The ledger, oldest turn first.
async fn all(task: i64) -> HostResult<Vec<Turn>> {
    let invalid = |error: serde_json::Error| {
        crate::database_error(laravel::Error::msg(format!("owner turn: {error}")))
    };
    sql(
        "SELECT agent, sequence, finished OR woken, ended FROM task_owner_turns
         WHERE task_id = ?1 ORDER BY sequence, rowid",
    )?
    .bind(task)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|row| {
        let agent: String = row.try_get(0).map_err(store::Error::from)?;
        let ended: Option<String> = row.try_get(3).map_err(store::Error::from)?;
        Ok(Turn {
            agent: serde_json::from_str(&agent).map_err(invalid)?,
            sequence: row.try_get(1).map_err(store::Error::from)?,
            over: row.try_get(2).map_err(store::Error::from)?,
            ended: ended
                .map(|ended| serde_json::from_value(serde_json::Value::String(ended)))
                .transpose()
                .map_err(invalid)?,
        })
    })
    .collect()
}

/// An agent's thread as Conn told it before its history was read: what had ended then is whole in that history.
pub(crate) struct Thread {
    /// The first turn there that this owner was told, and the newest, with its event.
    first: String,
    newest: DeliveredAgent,
    sequence: i64,
    activity: ThreadActivity,
}

async fn activity(
    host: &dyn Host,
    instance: i64,
    agent: &DeliveredAgent,
    run: &str,
    deadline: Instant,
) -> Option<ThreadActivity> {
    let asked = host.task_turn_status(instance, &agent.environment_id, &agent.thread_id, run, None);
    match tokio::time::timeout_at(deadline, asked).await {
        Ok(Ok(TaskTurnStatus::Active {
            activity: Some(activity),
            ..
        })) => Some(*activity),
        _ => None,
    }
}

/// Asks Conn how each thread stands in which the owner of `task` was told a turn. Called while the task instance is awake,
/// before its history is read. A thread that Conn does not tell about is left out, so nothing of it is confirmed.
pub(crate) async fn threads(
    host: &dyn Host,
    task: i64,
    instance: i64,
    deadline: Instant,
) -> HostResult<Vec<Thread>> {
    let mut threads: Vec<(String, DeliveredAgent, i64)> = Vec::new();
    for turn in all(task).await? {
        let known = threads.iter_mut().find(|(_, agent, _)| {
            agent.environment_id == turn.agent.environment_id
                && agent.thread_id == turn.agent.thread_id
        });
        match known {
            Some((_, newest, sequence)) => (*newest, *sequence) = (turn.agent, turn.sequence),
            None => threads.push((turn.agent.run_id.clone(), turn.agent, turn.sequence)),
        }
    }
    let mut told = Vec::new();
    for (first, newest, sequence) in threads {
        if let Some(activity) = activity(host, instance, &newest, &newest.run_id, deadline).await {
            told.push(Thread {
                first,
                newest,
                sequence,
                activity,
            });
        }
    }
    Ok(told)
}

/// Whether `run` was over when Conn told `activity`: an earlier run than the one at work, or any while none is.
fn was_over(run: &str, activity: &ThreadActivity) -> bool {
    match (&activity.active_run_id, &activity.latest_run_id) {
        (Some(active), _) => is_later_run(active, run),
        (None, Some(latest)) => {
            !activity.live_run() && (latest == run || is_later_run(latest, run))
        }
        (None, None) => false,
    }
}

/// Adds the runs of `threads` that the Hub sent no prompt and whose end Conn confirms. Called once the history was read.
/// A run that goes on, or that Conn does not tell about, is left for the next time the instance is awake.
pub(crate) async fn confirm(
    host: &dyn Host,
    task: i64,
    instance: i64,
    threads: Vec<Thread>,
    deadline: Instant,
) -> HostResult<()> {
    for thread in threads {
        for run in answered(task, &thread.newest).await? {
            if !is_later_run(&run, &thread.first)
                || !was_over(&run, &thread.activity)
                || known(task, &run).await?
            {
                continue;
            }
            let Some(ended) = activity(host, instance, &thread.newest, &run, deadline)
                .await
                .and_then(|activity| activity.run)
                .filter(|state| state.run_id == run)
                .and_then(|state| match state.status.as_str() {
                    "completed" => Some("completed"),
                    "failed" => Some("failed"),
                    "interrupted" | "cancelled" | "rolled_back" => Some("interrupted"),
                    _ => None,
                })
            else {
                continue;
            };
            let agent = DeliveredAgent {
                run_id: run,
                ..thread.newest.clone()
            };
            tell(task, &agent, thread.sequence).await?;
            sql("UPDATE task_owner_turns SET ended = ?3 WHERE task_id = ?1 AND run_id = ?2")?
                .bind(task)
                .bind(&agent.run_id)
                .bind(ended)
                .statement()
                .await
                .map_err(store::Error::from)?;
        }
    }
    Ok(())
}

/// The results of the turns that ended before the task instance went and that did not reach the owner from the Hub yet,
/// oldest first. `running` is the turn that had not ended. A run Orbit gave up is left out: it can go on once the instance
/// wakes, and its `turn_failed` wakes the owner.
pub(super) async fn take_results(
    task: i64,
    running: Option<&str>,
) -> HostResult<Vec<FinishedAgent>> {
    let mut results = Vec::new();
    for turn in all(task).await? {
        let run = turn.agent.run_id.clone();
        if turn.over
            || (turn.ended.is_none() && running == Some(run.as_str()))
            || turn_failures::given_up(task, &run).await?
        {
            continue;
        }
        results.push(result(task, turn).await?);
        sql("UPDATE task_owner_turns SET finished = 1 WHERE task_id = ?1 AND run_id = ?2")?
            .bind(task)
            .bind(run)
            .statement()
            .await
            .map_err(store::Error::from)?;
    }
    Ok(results)
}

async fn result(task: i64, turn: Turn) -> HostResult<FinishedAgent> {
    let Turn { agent, ended, .. } = turn;
    let attach = ended.is_none();
    let reply = reply(task, &agent).await?;
    let failure = turn_failures::ended_badly(task, &agent.run_id).await?;
    let status = match (ended, failure) {
        (Some(ended), _) => ended,
        (None, None) => TurnEnd::Completed,
        (None, Some(TurnFailureReason::Stopped)) => TurnEnd::Interrupted,
        (None, Some(_)) => TurnEnd::Failed,
    };
    let what = match (status, failure) {
        (TurnEnd::Completed, _) => None,
        (TurnEnd::Interrupted, _) => Some("was stopped".to_owned()),
        (TurnEnd::Failed, Some(reason)) => Some(format!("failed ({})", reason.as_str())),
        (TurnEnd::Failed, None) => Some("failed".to_owned()),
    };
    let summary = match what {
        None => reply.unwrap_or_else(|| UNREAD.into()),
        Some(what) => {
            let last = reply.map_or_else(String::new, |reply| {
                format!("\n\nThe last thing it said:\n{reply}")
            });
            format!("The agent's run {what}.{last}")
        }
    };
    Ok(FinishedAgent {
        agent,
        status,
        summary,
        attach,
    })
}

/// The runs that said something in the history kept of `agent`'s conversation, oldest first.
async fn answered(task: i64, agent: &DeliveredAgent) -> HostResult<Vec<String>> {
    sql("SELECT item.value ->> '$.runId'
         FROM task_agent_conversations c
         JOIN task_agents a ON a.id = c.agent_id
         JOIN task_conversation_exports e ON e.conversation_id = c.id, json_each(e.messages) item
         WHERE a.task_id = ?1 AND c.environment_id = ?2 AND c.conversation_id = ?3
           AND item.value ->> '$.runId' IS NOT NULL AND item.value ->> '$.type' = 'assistant_message'
         GROUP BY 1 ORDER BY min(item.key)")?
    .bind(task)
    .bind(&agent.environment_id)
    .bind(&agent.thread_id)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|row| Ok(row.try_get(0).map_err(store::Error::from)?))
    .collect()
}

/// The last thing the run said, in the history kept of its conversation. That history is redacted already.
async fn reply(task: i64, agent: &DeliveredAgent) -> HostResult<Option<String>> {
    let text = sql("SELECT item.value ->> '$.text'
         FROM task_agent_conversations c
         JOIN task_agents a ON a.id = c.agent_id
         JOIN task_conversation_exports e ON e.conversation_id = c.id, json_each(e.messages) item
         WHERE a.task_id = ?1 AND c.environment_id = ?2 AND c.conversation_id = ?3
           AND item.value ->> '$.runId' = ?4 AND item.value ->> '$.type' = 'assistant_message'
           AND trim(coalesce(item.value ->> '$.text', '')) <> ''
         ORDER BY item.key DESC LIMIT 1")?
    .bind(task)
    .bind(&agent.environment_id)
    .bind(&agent.thread_id)
    .bind(&agent.run_id)
    .scalar::<String>()
    .await
    .map_err(store::Error::from)?;
    Ok(text.map(|text| {
        let text = orbit_redact::redact_credentials(&text);
        match text.char_indices().nth(MAX_REPLY_CHARS) {
            Some((end, _)) => format!(
                "{}\n\n(The reply is longer. Read the rest in the agent's thread.)",
                &text[..end]
            ),
            None => text,
        }
    }))
}
