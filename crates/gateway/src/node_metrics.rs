//! Typed node resource reads from the observer's KV report or a sealed agent call.

use async_nats::jetstream;
use orbit_extension::{HostResult, MetricsRead, Refusal};
use orbit_proto::{
    kv,
    metrics::NodeMetrics,
    rpc::{self, Call, SampleNodeMetrics},
    state::NodeState,
};

use crate::{AppState, api::ApiError, db, operations::call_timeout};

pub(crate) async fn read(
    state: &AppState,
    node: &str,
    read: MetricsRead,
) -> HostResult<NodeMetrics> {
    let record = db::get_node(node)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| Refusal::new(404, "not_found", format!("Node {node} not found.")))?;
    let offline = || Refusal::new(503, "node.offline", format!("Node {node} is offline."));
    if record.nats_key.is_none() || !state.presence.of(&record).is_online() {
        return Err(offline());
    }
    let unavailable = || {
        Refusal::new(
            503,
            "node.metrics_unavailable",
            format!("Node {node} metrics are unavailable."),
        )
    };
    let wait = call_timeout(SampleNodeMetrics::KIND);
    match read {
        MetricsRead::Recorded => {
            let sample = tokio::time::timeout(wait, recorded(state, node))
                .await
                .map_err(|_| unavailable())?
                .map_err(|error| {
                    tracing::warn!(%node, %error, "read metrics from node state");
                    unavailable()
                })?;
            sample.ok_or_else(|| {
                Refusal::new(
                    422,
                    "node.metrics_unavailable",
                    format!("Node {node} has no recorded metrics snapshot yet."),
                )
            })
        }
        MetricsRead::Live => {
            let recipient = record.seal_key.ok_or_else(offline)?;
            let call = SampleNodeMetrics {};
            let answer = state.bus.call_answer(node, &recipient, &call, wait);
            match tokio::time::timeout(wait, answer).await {
                Ok(Ok(rpc::Answer::Ok(sample))) => Ok(sample),
                Ok(Err(rpc::CallError::NoResponders)) => Err(offline()),
                _ => Err(unavailable()),
            }
        }
    }
}

async fn recorded(state: &AppState, node: &str) -> anyhow::Result<Option<NodeMetrics>> {
    let js = jetstream::new(state.nats.clone());
    let bucket = js
        .get_key_value(&kv::node_state_bucket(&state.subject_prefix))
        .await?;
    let Some(value) = bucket.get(node).await? else {
        return Ok(None);
    };
    let report: NodeState = serde_json::from_slice(&value)?;
    anyhow::ensure!(report.node == node, "node state does not match its key");
    Ok(report.metrics)
}

#[cfg(test)]
mod tests;
