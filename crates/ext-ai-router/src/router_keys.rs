//! Each node's own client key at `CLIProxyAPI`. Removing a node, or revoking its key at the router, stops that node only.
//!
//! A key is recorded before the router gets it, so no key exists at the router that the Hub does not know. A node that
//! leaves keeps its row without a name until the router has deleted the key, so an unreachable router delays the deletion
//! and never the node's removal.

use laravel::crypt::Encrypted;
use orbit_extension::{Host, HostResult, Refusal, Secret};

use crate::{
    collector::{Config, FetchError, Management, random_key, router_origin},
    lifecycle::{database_error, encrypt},
    node_access::runs_instances,
    runtime::load_config,
};

/// One change of the router's key list at a time in this Hub.
const LOCK_KEY: &str = "router-keys";

/// The AI router as one node uses it.
#[derive(Debug)]
pub(crate) struct NodeRouter {
    pub(crate) url: String,
    pub(crate) key: Secret,
}

struct Row {
    id: i64,
    node: Option<String>,
    key: Secret,
}

async fn rows(host: &dyn Host) -> HostResult<Vec<Row>> {
    host.database()?
        .query("SELECT id, node, router_key FROM ai_router_node_keys ORDER BY id")
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| {
            let key: Encrypted<String> = row.try_get(2).map_err(database_error)?;
            Ok(Row {
                id: row.try_get(0).map_err(database_error)?,
                node: row.try_get(1).map_err(database_error)?,
                key: Secret::new(key.into_inner()),
            })
        })
        .collect()
}

/// The node's router and key, once the router accepts the key.
pub(crate) async fn registered(host: &dyn Host, node: &str) -> HostResult<Option<NodeRouter>> {
    let row = host
        .database()?
        .query(
            "SELECT s.router_url, k.router_key FROM ai_router_node_keys k, ai_router_setups s
             WHERE k.node = ?1 AND k.registered = 1 AND s.id = 1",
        )
        .bind(node)
        .select_one()
        .await
        .map_err(database_error)?;
    row.map(|row| {
        let url: String = row.try_get(0).map_err(database_error)?;
        let key: Encrypted<String> = row.try_get(1).map_err(database_error)?;
        Ok(NodeRouter {
            url: router_origin(&url).to_owned(),
            key: Secret::new(key.into_inner()),
        })
    })
    .transpose()
}

/// Creates the node's key when it has none, unless the setup was destroyed meanwhile. Answers the nodes whose key the
/// router accepts from now on.
pub(crate) async fn ensure(host: &dyn Host, node: &str) -> HostResult<Vec<String>> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    if registered(host, node).await?.is_some() {
        return Ok(Vec::new());
    }
    let key = random_key("orbit-node").map_err(|_| unavailable())?;
    host.database()?
        .query(
            "INSERT OR IGNORE INTO ai_router_node_keys (node, router_key, created_at)
             SELECT ?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE EXISTS (SELECT 1 FROM ai_router_setups)",
        )
        .bind(node)
        .bind(encrypt(key.expose().to_owned()).await?)
        .statement()
        .await
        .map_err(database_error)?;
    settle(host).await
}

/// Takes the key from a node that no longer runs Instances, as deleting a node's record does by itself.
async fn retire(host: &dyn Host, node: &str) -> HostResult<()> {
    host.database()?
        .query("UPDATE ai_router_node_keys SET node = NULL, registered = 0 WHERE node = ?1")
        .bind(node)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

/// Makes the router's key list hold the key of every node that runs Instances, and none of a node that left. It also
/// puts back a key someone removed at the router. Answers the nodes whose key the router accepts from now on.
pub(crate) async fn reconcile(host: &dyn Host) -> HostResult<Vec<String>> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    for row in rows(host).await? {
        let Some(name) = row.node else { continue };
        // A Mac keeps its key between two task clones. A Linux node that gave up its role runs no Instance again.
        let holds = host
            .node(&name)
            .await?
            .is_some_and(|node| node.platform == "macos" || runs_instances(&node));
        if !holds {
            retire(host, &name).await?;
        }
    }
    settle(host).await
}

/// Writes the recorded keys to the router, then records that it has them. While the extension is off it only ends the
/// keys of nodes that left. Answers the nodes whose key the router accepts from now on. Called with the lock held.
async fn settle(host: &dyn Host) -> HostResult<Vec<String>> {
    let (mut held, retired): (Vec<_>, Vec<_>) = rows(host)
        .await?
        .into_iter()
        .partition(|row| row.node.is_some());
    if !host.extension_enabled(crate::SLUG).await? {
        held.clear();
    }
    if held.is_empty() && retired.is_empty() {
        return Ok(Vec::new());
    }
    let config = load_config(host).await?.ok_or_else(unavailable)?;
    let secrets = |rows: &[Row]| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>();
    change(&config, &secrets(&held), &secrets(&retired)).await?;
    let db = host.database()?;
    for row in retired {
        db.query("DELETE FROM ai_router_node_keys WHERE id = ?1 AND node IS NULL")
            .bind(row.id)
            .statement()
            .await
            .map_err(database_error)?;
    }
    let mut accepted = Vec::new();
    for row in held {
        let first = db
            .query(
                "UPDATE ai_router_node_keys SET registered = 1
                 WHERE id = ?1 AND node IS NOT NULL AND registered = 0",
            )
            .bind(row.id)
            .update()
            .await
            .map_err(database_error)?;
        if first > 0 {
            accepted.extend(row.node);
        }
    }
    Ok(accepted)
}

/// Runs `replace`, which gives up the present setup, and forgets every node key with it in one transaction, so no node
/// ever gets one router's address with another's key. Then it ends the keys at the router `previous` names. One that does
/// not answer keeps them until its operator removes them: the Hub can no longer reach it.
pub(crate) async fn leave(
    host: &dyn Host,
    previous: Option<&Config>,
    replace: impl Future<Output = HostResult<()>> + Send,
) -> HostResult<()> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let keys: Vec<Secret> = match previous {
        Some(_) => rows(host).await?.into_iter().map(|row| row.key).collect(),
        None => Vec::new(),
    };
    orbit_extension::transaction(database_error, async {
        replace.await?;
        host.database()?
            .query("DELETE FROM ai_router_node_keys")
            .statement()
            .await
            .map_err(database_error)?;
        Ok(())
    })
    .await?;
    if let Some(previous) = previous
        && !keys.is_empty()
        && change(previous, &[], &keys).await.is_err()
    {
        tracing::warn!(
            keys = keys.len(),
            "the previous AI router did not delete its node keys; remove its orbit-node keys there"
        );
    }
    Ok(())
}

async fn change(config: &Config, add: &[Secret], remove: &[Secret]) -> HostResult<()> {
    let changed = async {
        Management::new(config)?
            .change_client_keys(add, remove)
            .await
    };
    changed.await.map_err(|error: FetchError| {
        tracing::warn!(?error, "CLIProxyAPI node keys could not be changed");
        unavailable()
    })
}

fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.node_keys_unavailable",
        "CLIProxyAPI could not change the nodes' keys.",
    )
}
