//! Pulls task agent metrics: at workflow checkpoints (an agent's turn ends, a subtask is approved or the task
//! completes), in the stall watchdog's probe and, while a turn runs, about every [`REFRESH_PERIOD`]. Reads return what
//! the last of them stored and never reach Conn.
//!
//! Every reading keeps the time it was asked for, so one that arrives late never replaces a newer one, whoever took it.

use chrono::{DateTime, Utc};
use futures::{TryStreamExt as _, stream::FuturesUnordered};
use orbit_extension::{Host, HostResult};
use orbit_proto::{
    conn::{LineDiff, Usage},
    rpc::TaskMetrics,
};

use crate::{
    counts, pricing, store as tasks_store, tasks,
    workflow::{Agent, store},
};

/// Time between two readings of a running turn.
pub(crate) const REFRESH_PERIOD: std::time::Duration = std::time::Duration::from_secs(20);

/// The most agents Conn is asked about at once.
pub(crate) const CONCURRENT_READS: usize = 8;

/// What Conn answered about one conversation. A part it did not answer is `None` and keeps what is stored.
pub(crate) struct Reading {
    pub asked_at: DateTime<Utc>,
    /// The commit the line diff compares the checkout with, when one was named.
    pub base: Option<String>,
    pub usage: Option<Usage>,
    pub line_diff: Option<LineDiff>,
}

/// Pulls and stores the metrics of `agents` of `task` at a workflow checkpoint. Returns whether the task's card shows
/// other tokens or lines now: the caller publishes it.
pub(crate) async fn refresh(
    host: &dyn Host,
    task: i64,
    instance: u64,
    agents: &[Agent],
) -> HostResult<bool> {
    let (base, _) = tasks_store::actual_base(task).await?;
    let mut changed = false;
    for batch in agents.chunks(CONCURRENT_READS) {
        let mut pending = FuturesUnordered::new();
        for agent in batch {
            pending.push(pull(host, task, instance, base.as_deref(), agent));
        }
        while let Some(pulled) = pending.try_next().await? {
            changed |= pulled.is_some_and(|pulled| pulled.changed);
        }
    }
    Ok(changed)
}

/// [`refresh`] of the one agent whose run ended, with what Conn answered: the watchdog measures the rest of the turn
/// against it. `None` when Conn answered nothing.
pub(crate) async fn checkpoint(
    host: &dyn Host,
    task: i64,
    instance: u64,
    agent: &Agent,
) -> HostResult<Option<Pulled>> {
    let (base, _) = tasks_store::actual_base(task).await?;
    pull(host, task, instance, base.as_deref(), agent).await
}

/// A stored reading, and whether the task's card shows other tokens or lines since.
pub(crate) struct Pulled {
    pub reading: Reading,
    pub changed: bool,
}

async fn pull(
    host: &dyn Host,
    task: i64,
    instance: u64,
    base: Option<&str>,
    agent: &Agent,
) -> HostResult<Option<Pulled>> {
    let Some((environment, thread)) = agent
        .environment_id
        .as_deref()
        .zip(agent.conversation_id.as_deref())
    else {
        return Ok(None);
    };
    let conversation = (environment, thread);
    let Some(reading) = read(host, instance, conversation, base).await? else {
        return Ok(None);
    };
    let changed = tasks::transaction(save(host, task, agent.id, conversation, &reading)).await?;
    Ok(Some(Pulled { reading, changed }))
}

/// Asks Conn about one conversation, given as its environment and thread, comparing its checkout with `base`. `None`
/// when Conn answered neither metric: that is never an error of the turn.
pub(crate) async fn read(
    host: &dyn Host,
    instance: u64,
    (environment, thread): (&str, &str),
    base: Option<&str>,
) -> HostResult<Option<Reading>> {
    let asked_at = Utc::now();
    let reply = host
        .task_metrics(
            environment,
            TaskMetrics {
                instance_id: instance,
                thread_id: thread.to_owned(),
                run_id: None,
                base_commit: base.map(str::to_owned),
            },
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            tracing::debug!(
                thread,
                code = error.code,
                "Could not pull task agent metrics"
            );
            return Ok(None);
        }
    };
    let mut usage = reply.usage.ok().filter(|usage| usage.thread_id == thread);
    let line_diff = reply.line_diff.ok().filter(|diff| diff.thread_id == thread);
    if usage.is_none() || line_diff.is_none() {
        tracing::debug!(thread, "Conn did not return both task agent metrics");
    }
    if let Some(usage) = &mut usage {
        pricing::estimate_missing(usage, asked_at).await?;
    }
    Ok((usage.is_some() || line_diff.is_some()).then_some(Reading {
        asked_at,
        base: base.map(str::to_owned),
        usage,
        line_diff,
    }))
}

/// Stores `reading` of `agent`'s conversation unless it is stale or late. Returns whether the card of `task` shows other
/// tokens or lines now. The event counters expect the models of the usage from now on. Called inside a transaction.
pub(crate) async fn save(
    host: &dyn Host,
    task: i64,
    agent: i64,
    conversation: (&str, &str),
    reading: &Reading,
) -> HostResult<bool> {
    let before = tasks_store::card::metrics(task).await?;
    store::save_metrics(
        agent,
        conversation,
        reading.usage.as_ref(),
        reading.line_diff.as_ref(),
        reading.asked_at,
    )
    .await?;
    if let Some(usage) = &reading.usage {
        host.expect_task_models(&counts::models(usage)).await?;
    }
    Ok(tasks_store::card::metrics(task).await? != before)
}
