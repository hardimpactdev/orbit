//! Pulls task agent metrics at workflow checkpoints only: an agent's turn ends, a subtask is approved or the task
//! completes. Reads return what the last checkpoint stored and never reach Conn.

use chrono::Utc;
use futures::{TryStreamExt as _, stream::FuturesUnordered};
use orbit_extension::{Host, HostResult};
use orbit_proto::rpc::TaskMetrics;

use crate::{
    pricing,
    workflow::{Agent, store},
};

/// Pulls and stores the metrics of `agents` at a workflow checkpoint. Callers hold the task group lock.
pub(crate) async fn refresh(host: &dyn Host, instance: u64, agents: &[Agent]) -> HostResult<()> {
    for batch in agents.chunks(8) {
        let mut pending = FuturesUnordered::new();
        for agent in batch {
            pending.push(pull(host, instance, agent));
        }
        while pending.try_next().await?.is_some() {}
    }
    Ok(())
}

async fn pull(host: &dyn Host, instance: u64, agent: &Agent) -> HostResult<()> {
    let Some((environment, thread)) = agent
        .environment_id
        .as_ref()
        .zip(agent.conversation_id.as_ref())
    else {
        return Ok(());
    };
    let reply = host
        .task_metrics(
            environment,
            TaskMetrics {
                instance_id: instance,
                thread_id: thread.clone(),
                run_id: None,
                base_commit: None,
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
        store::save_metrics(
            agent.id,
            (environment, thread),
            usage.as_ref(),
            line_diff.as_ref(),
        )
        .await?;
    }
    Ok(())
}
