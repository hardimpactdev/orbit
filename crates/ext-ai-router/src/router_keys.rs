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

/// The node's router and key, creating the key when it has none.
pub(crate) async fn ensure(host: &dyn Host, node: &str) -> HostResult<NodeRouter> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    if let Some(router) = registered(host, node).await? {
        return Ok(router);
    }
    let key = random_key("orbit-node").map_err(|_| unavailable())?;
    host.database()?
        .query(
            "INSERT OR IGNORE INTO ai_router_node_keys (node, router_key, created_at)
             VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(node)
        .bind(encrypt(key.expose().to_owned()).await?)
        .statement()
        .await
        .map_err(database_error)?;
    settle(host).await?;
    registered(host, node).await?.ok_or_else(unavailable)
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
/// puts back a key someone removed at the router.
pub(crate) async fn reconcile(host: &dyn Host) -> HostResult<()> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let rows = rows(host).await?;
    if rows.is_empty() {
        return Ok(());
    }
    for row in rows {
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

/// Writes the recorded keys to the router, then records that it has them. Called with the lock held.
async fn settle(host: &dyn Host) -> HostResult<()> {
    let rows = rows(host).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let config = load_config(host).await?.ok_or_else(unavailable)?;
    let (held, retired): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.node.is_some());
    let secrets = |rows: &[Row]| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>();
    change(&config, &secrets(&held), &secrets(&retired)).await?;
    let db = host.database()?;
    for (statement, rows) in [
        (
            "UPDATE ai_router_node_keys SET registered = 1 WHERE id = ?1 AND node IS NOT NULL",
            held,
        ),
        (
            "DELETE FROM ai_router_node_keys WHERE id = ?1 AND node IS NULL",
            retired,
        ),
    ] {
        for row in rows {
            db.query(statement)
                .bind(row.id)
                .statement()
                .await
                .map_err(database_error)?;
        }
    }
    Ok(())
}

/// Runs `replace`, which gives up the router `previous` names, and then ends every node key there. No key is made or
/// checked meanwhile, so none of them reaches the next router. A previous router that does not answer keeps the keys
/// until its operator removes them: the Hub can no longer reach it.
pub(crate) async fn leave(
    host: &dyn Host,
    previous: &Config,
    replace: impl Future<Output = HostResult<()>>,
) -> HostResult<()> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let keys: Vec<Secret> = rows(host).await?.into_iter().map(|row| row.key).collect();
    replace.await?;
    if keys.is_empty() {
        return Ok(());
    }
    host.database()?
        .query("DELETE FROM ai_router_node_keys")
        .statement()
        .await
        .map_err(database_error)?;
    if change(previous, &[], &keys).await.is_err() {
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
