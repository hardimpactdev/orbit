//! What the agents measure of the managed database servers ([`orbit_proto::database_servers`]): the Hub tells each node which servers run
//! there and what Orbit logs in with, and reads the sizes that it reports.

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use orbit_hub_core::asks::{DENIED, Failure, Refusal};
use orbit_hub_core::node_requests::NodeRequests;
use orbit_hub_core::ready::ReadySubscribers;
use orbit_proto::ask;
use orbit_proto::database_servers::{self as wire, Servers};
use serde::Serialize;

use crate::AppState;
use crate::db::{
    self,
    databases::{self as ddb, Database, Server},
};

/// The active servers on the node called `name`, each with its password sealed to that node. `None` for a node that has no seal key yet.
async fn servers(name: &str) -> db::Result<Option<Servers>> {
    let node = db::get_node(name).await?;
    let Some(recipient) = node.and_then(|node| node.seal_key) else {
        return Ok(None);
    };
    let mut found = Servers::default();
    for server in ddb::list_servers_on_node(name).await? {
        let address = server.address.as_deref().and_then(|at| at.parse().ok());
        let (Some(address), Ok(port), "active") =
            (address, u16::try_from(server.port), &*server.status)
        else {
            continue;
        };
        let Some(password) = ddb::admin_password(server.id).await? else {
            continue;
        };
        let sealed = orbit_proto::seal::seal(&recipient, password.as_str().as_bytes());
        // Valkey tells nothing of a single database.
        let databases = if server.driver == "redis" {
            Vec::new()
        } else {
            ddb::list_databases(Some(server.id), None, 10_000).await?
        };
        let databases = databases.into_iter().filter(|one| one.status == "active");
        found.servers.push(wire::Server {
            id: server.id,
            slug: server.slug,
            driver: server.driver,
            address,
            port,
            sealed_password: sealed
                .map_err(|_| laravel::Error::msg("the node's seal key cannot be used"))?,
            databases: databases
                .map(|one| wire::Database {
                    id: one.id,
                    name: one.database,
                })
                .collect(),
        });
    }
    Ok(Some(found))
}

/// Answers the nodes over NATS from now on.
///
/// # Errors
/// NATS refused the subscription.
pub async fn register(state: &AppState, ready: &mut ReadySubscribers) -> anyhow::Result<()> {
    let pattern = wire::subject(&state.subject_prefix, "*");
    let mut requests = NodeRequests::subscribe(&state.nats, pattern).await?;
    ready.listen("database servers", async move {
        requests
            .serve(4, |request| async move {
                let servers = servers(&request.node).await;
                let servers = servers.map_err(|error| anyhow::anyhow!("{error}"))?;
                match servers {
                    Some(servers) => request.reply.json(&servers).await,
                    None => anyhow::bail!("node {} has no seal key", request.node),
                }
            })
            .await;
    });
    Ok(())
}

/// Answers the nodes over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    state
        .asks
        .on(ask::DATABASE_SERVERS, async |node: String, _: Bytes| {
            let servers = servers(&node).await?;
            servers.ok_or_else(|| Failure::from(Refusal::new(DENIED, "the node has no seal key")))
        });
}

/// Why the size of a database is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unknown {
    /// The server was not asked yet.
    Pending,
    /// The server does not tell it.
    NotTold,
    /// The node's agent does not measure it, or never reported.
    Unavailable,
}

/// How large a database is, as its server last said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Size {
    bytes: Option<u64>,
    observed_at: Option<DateTime<Utc>>,
    reason: Option<Unknown>,
}

/// The size of `database` from the newest report of the node that `server` runs on.
pub(crate) fn size(state: &AppState, server: Option<&Server>, database: &Database) -> Size {
    let unknown = |reason| Size {
        bytes: None,
        observed_at: None,
        reason: Some(reason),
    };
    if database.driver == "redis" {
        return unknown(Unknown::NotTold);
    }
    let report = server.and_then(|server| state.node_states.newest(&server.node));
    let sizes = report.as_ref().map(|(report, _)| &report.database_sizes);
    match sizes {
        None | Some(None) => unknown(Unknown::Unavailable),
        Some(Some(sizes)) => match sizes.get(&database.id) {
            None => unknown(Unknown::Pending),
            Some(size) => Size {
                bytes: Some(size.bytes),
                observed_at: Some(size.observed_at),
                reason: None,
            },
        },
    }
}

#[cfg(test)]
mod tests;
