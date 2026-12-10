//! Serves each node its Gateway-managed (adopted) Tools and Processes over Core NATS Request/Reply.

use futures::StreamExt as _;
use orbit_proto::{managed, subject};

use crate::{AppState, db};

/// Subscribes to `<prefix>.agent.*.managed` so agents can query their adopted inventory on connect.
///
/// # Errors
///
/// Returns an error if the NATS subscription or initial flush fails.
pub async fn start(state: &AppState) -> anyhow::Result<async_nats::Subscriber> {
    let requests = state
        .nats
        .subscribe(managed::subject(&state.subject_prefix, "*"))
        .await?;
    state.nats.flush().await?;
    Ok(requests)
}

/// Answers managed-inventory requests until the NATS subscription closes.
pub async fn serve(state: AppState, mut requests: async_nats::Subscriber) {
    while let Some(request) = requests.next().await {
        if let Err(error) = answer(&state, request).await {
            tracing::warn!(%error, "managed inventory request failed");
        }
    }
}

async fn answer(state: &AppState, request: async_nats::Message) -> anyhow::Result<()> {
    let Some(node) = request
        .subject
        .split('.')
        .nth(2)
        .filter(|n| orbit_proto::is_subject_token(n))
    else {
        return Ok(());
    };
    let Some(reply) = request
        .reply
        .filter(|reply| subject::own_inbox(node, reply))
    else {
        return Ok(());
    };
    let inv = inventory(node)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let payload = serde_json::to_vec(&inv)?;
    state.nats.publish(reply, payload.into()).await?;
    Ok(())
}

/// Builds the node's adopted/managed Tools and Processes from the Gateway database.
///
/// Only owned, non-core, non-removing Tools and node-scoped Processes are returned.
///
/// # Errors
///
/// Returns a database error if reading the node's tools or processes fails.
pub async fn inventory(node: &str) -> db::Result<managed::Inventory> {
    let tools = db::tools::list(node)
        .await?
        .into_iter()
        .filter(|t| t.owned && !t.is_core() && !t.is_removing())
        .map(|t| managed::Tool {
            id: t.id,
            manager: t.manager,
            package: t.package,
            display_name: t.display_name,
        })
        .collect();

    let mut processes = Vec::new();
    let mut after = None;
    loop {
        let page = db::processes::list_all(Some(node), after, 200).await?;
        let done = page.len() < 200;
        for p in page {
            after = Some(p.id);
            if p.instance_id.is_none() {
                processes.push(managed::Process {
                    id: p.id,
                    name: p.name,
                    runtime: p.runtime,
                });
            }
        }
        if done {
            break;
        }
    }

    Ok(managed::Inventory { tools, processes })
}
