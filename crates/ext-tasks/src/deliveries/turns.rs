//! The agent turns the owner of a task was told (`task_owner_turns`), until each one's end reached it.
//!
//! Conn wakes the owner for the end of a turn it attached. It reads the agent's thread for that, and nobody can once the
//! task instance sleeps. So the Hub brings the result of every turn that ended before the sleep, from the history it read
//! while the instance was awake ([`crate::capture`]). Conn takes the first result it gets, for a run it follows.

use orbit_extension::HostResult;
use orbit_hub_operations::turn_failure::TurnFailureReason;
use orbit_proto::conn::{DeliveredAgent, FinishedAgent, TurnEnd, is_later_run};

use crate::{
    store::{self, sql},
    turn_failures,
};

/// The most characters of an agent's reply that a result brings.
const MAX_REPLY_CHARS: usize = 32_000;

const UNREAD: &str = "The turn ended, but its last reply could not be read before the task instance went to sleep. Read the agent's thread with conn_thread_read once the instance is awake.";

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

/// The turns the owner was told, oldest first, each with its event and whether the Hub brought its result.
async fn all(task: i64) -> HostResult<Vec<(DeliveredAgent, i64, bool)>> {
    sql("SELECT agent, sequence, finished FROM task_owner_turns WHERE task_id = ?1 ORDER BY sequence, rowid")?
        .bind(task)
        .select()
        .await
        .map_err(store::Error::from)?
        .iter()
        .map(|row| {
            let agent = serde_json::from_str(&row.try_get::<String>(0).map_err(store::Error::from)?)
                .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
            Ok((
                agent,
                row.try_get(1).map_err(store::Error::from)?,
                row.try_get(2).map_err(store::Error::from)?,
            ))
        })
        .collect()
}

/// Adds the runs that answered in an agent's thread after the owner was told its turn and that no prompt of the Hub
/// started: a message of the owner did, which Conn tracks as a follow-up, or the agent's own background work.
async fn add_own_runs(task: i64, running: Option<&str>) -> HostResult<()> {
    let told = all(task).await?;
    for (at, (agent, _, _)) in told.iter().enumerate() {
        let same = |other: &DeliveredAgent| {
            other.environment_id == agent.environment_id && other.thread_id == agent.thread_id
        };
        let first = told.iter().position(|(other, _, _)| same(other)) == Some(at);
        let busy = told
            .iter()
            .any(|(other, _, _)| same(other) && running == Some(other.run_id.as_str()));
        if !first || busy {
            continue;
        }
        let Some((newest, sequence, _)) = told.iter().rfind(|(other, _, _)| same(other)) else {
            continue;
        };
        for run in answered(task, agent).await? {
            if is_later_run(&run, &agent.run_id) && !known(task, &run).await? {
                let own = DeliveredAgent {
                    run_id: run,
                    ..newest.clone()
                };
                tell(task, &own, *sequence).await?;
            }
        }
    }
    Ok(())
}

/// The results of the turns that ended before the task instance went to sleep and that the Hub did not bring yet, oldest
/// first. `running` is the run that did not end. A run Orbit gave up is left out: it can go on once the instance wakes,
/// and its `turn_failed` wakes the owner.
pub(super) async fn take_results(
    task: i64,
    running: Option<&str>,
) -> HostResult<Vec<FinishedAgent>> {
    add_own_runs(task, running).await?;
    let mut results = Vec::new();
    for (agent, _, finished) in all(task).await? {
        if finished
            || running == Some(agent.run_id.as_str())
            || turn_failures::given_up(task, &agent.run_id).await?
        {
            continue;
        }
        let result = result(task, agent).await?;
        sql("UPDATE task_owner_turns SET finished = 1 WHERE task_id = ?1 AND run_id = ?2")?
            .bind(task)
            .bind(&result.agent.run_id)
            .statement()
            .await
            .map_err(store::Error::from)?;
        results.push(result);
    }
    Ok(results)
}

async fn result(task: i64, agent: DeliveredAgent) -> HostResult<FinishedAgent> {
    let reply = reply(task, &agent).await?;
    let (status, summary) = match turn_failures::ended_badly(task, &agent.run_id).await? {
        None => (TurnEnd::Completed, reply.unwrap_or_else(|| UNREAD.into())),
        Some(reason) => {
            let (status, what) = if reason == TurnFailureReason::Stopped {
                (TurnEnd::Interrupted, "was stopped".to_owned())
            } else {
                (TurnEnd::Failed, format!("failed ({})", reason.as_str()))
            };
            let last = reply.map_or_else(String::new, |reply| {
                format!("\n\nThe last thing it said:\n{reply}")
            });
            (status, format!("The agent's run {what}.{last}"))
        }
    };
    Ok(FinishedAgent {
        agent,
        status,
        summary,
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
