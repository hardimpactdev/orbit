//! Pulls task agent metrics only when a caller or a workflow transition asks for them.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use chrono::Utc;
use futures::{TryStreamExt as _, stream::FuturesUnordered};
use orbit_extension::{Host, HostResult};
use orbit_proto::rpc::TaskMetrics;
use tokio::time::Instant;

use crate::{
    pricing,
    workflow::{Agent, store},
};

const FRESH_FOR: Duration = Duration::from_secs(10);
type ThreadKey = (i64, String, String);
static FRESH: LazyLock<Mutex<HashMap<ThreadKey, Instant>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Copy)]
pub(crate) enum Pull {
    Inspect,
    Checkpoint,
}

/// Callers hold the task group lock so an inspection cannot overwrite a final pull.
pub(crate) async fn refresh(
    host: &dyn Host,
    instance: u64,
    agents: &[Agent],
    reason: Pull,
) -> HostResult<()> {
    for batch in agents.chunks(8) {
        let mut pending = FuturesUnordered::new();
        for agent in batch {
            if matches!(reason, Pull::Checkpoint) || agent.scope_status.active() {
                pending.push(pull(host, instance, agent, reason));
            }
        }
        while pending.try_next().await?.is_some() {}
    }
    Ok(())
}

async fn pull(host: &dyn Host, instance: u64, agent: &Agent, reason: Pull) -> HostResult<()> {
    let Some((environment, thread)) = agent
        .environment_id
        .as_ref()
        .zip(agent.conversation_id.as_ref())
    else {
        return Ok(());
    };
    let key = (agent.id, environment.clone(), thread.clone());
    {
        let mut freshness = FRESH.lock().expect("metrics freshness lock");
        freshness.retain(|_, time| time.elapsed() < FRESH_FOR);
        if matches!(reason, Pull::Inspect) && freshness.contains_key(&key) {
            return Ok(());
        }
        freshness.remove(&key);
    }

    let reply = host
        .task_metrics(
            environment,
            TaskMetrics {
                instance_id: instance,
                thread_id: thread.clone(),
            },
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            tracing::debug!(
                agent = agent.id,
                code = error.code,
                "Could not pull task agent metrics"
            );
            return Ok(());
        }
    };
    let mut usage = reply.usage.ok().filter(|usage| &usage.thread_id == thread);
    let line_diff = reply
        .line_diff
        .ok()
        .filter(|diff| &diff.thread_id == thread);
    if usage.is_none() || line_diff.is_none() {
        tracing::debug!(
            agent = agent.id,
            "Conn did not return both task agent metrics"
        );
    }
    if let Some(usage) = &mut usage {
        pricing::estimate_missing(usage, Utc::now()).await?;
    }
    if usage.is_some() || line_diff.is_some() {
        store::save_metrics(agent.id, usage.as_ref(), line_diff.as_ref()).await?;
    }
    if usage.is_some() && line_diff.is_some() {
        FRESH
            .lock()
            .expect("metrics freshness lock")
            .insert(key, Instant::now());
    }
    Ok(())
}
