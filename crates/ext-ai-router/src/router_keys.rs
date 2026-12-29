//! Each node's own client key at `CLIProxyAPI`. Removing a node, or revoking its key at the router, stops that node only.
//!
//! A key is recorded before the router gets it, so no key exists at the router that the Hub does not know. It belongs to one
//! node identity: a node that gets new NATS credentials gets a new key, and the old one ends. A key that ended keeps its row
//! without a node until the router has deleted it, so an unreachable router delays the deletion and never the node's
//! removal. The same holds for a router the Hub leaves: its keys stay recorded with the way to reach it.
//!
//! The Hub's own client key is its operator's. The Hub lists
//! it only when a node key closes a router that was open to everyone, or when the setup replaces a listed one
//! ([`succeed_own`]). It never puts back one that is missing: it may be revoked.

use std::collections::BTreeMap;

use laravel::crypt::Encrypted;
use orbit_extension::{CleanupExposure, Host, HostResult, Refusal, Secret};

use crate::{
    collector::{Config, FetchError, Management, random_key, router_endpoint, router_origin},
    lifecycle::{database_error, encrypt},
    node_access::holds_key,
    runtime::load_config,
};

/// One change of the router's key list at a time in this Hub.
const LOCK_KEY: &str = "router-keys";

/// The AI router as one node uses it.
#[derive(Debug)]
pub(crate) struct NodeRouter {
    pub(crate) url: String,
    pub(crate) key: Secret,
    /// The seal key of the node the router key was made for.
    pub(crate) recipient: String,
}

/// The nodes whose keys changed.
#[derive(Debug, Default)]
pub(crate) struct Settled {
    /// The router accepts their key from now on.
    pub(crate) accepted: Vec<String>,
    /// They lost their key and are still there.
    pub(crate) retired: Vec<String>,
}

struct Row {
    id: i64,
    node: Option<String>,
    key: Secret,
    /// The node still has the identity the key was made for.
    current: bool,
}

/// The keys at the router of the present setup.
async fn rows(host: &dyn Host) -> HostResult<Vec<Row>> {
    host.database()?
        .query(
            "SELECT k.id, (SELECT name FROM nodes WHERE id = k.node), k.router_key, n.nats_key IS k.nats_key
             FROM ai_router_node_keys k LEFT JOIN nodes n ON n.id = k.node
             WHERE k.router_url IS NULL ORDER BY k.id",
        )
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
                current: row.try_get(3).map_err(database_error)?,
            })
        })
        .collect()
}

/// The node's router and key, once the router accepts the key and the node reported the seal key to send it with. None for
/// a key that was made for the node's earlier identity.
pub(crate) async fn registered(host: &dyn Host, node: &str) -> HostResult<Option<NodeRouter>> {
    let row = host
        .database()?
        .query(
            "SELECT s.router_url, k.router_key, n.seal_key
             FROM ai_router_node_keys k JOIN nodes n ON n.id = k.node AND n.nats_key = k.nats_key,
                  ai_router_setups s
             WHERE k.node = (SELECT id FROM nodes WHERE name = ?1) AND k.registered = 1 AND n.seal_key IS NOT NULL AND s.id = 1",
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
            recipient: row.try_get(2).map_err(database_error)?,
        })
    })
    .transpose()
}

/// Creates the key of a node that has none for its present identity, unless the setup was destroyed meanwhile.
pub(crate) async fn ensure(host: &dyn Host, node: &str) -> HostResult<Settled> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    if registered(host, node).await?.is_some() {
        return Ok(Settled::default());
    }
    for row in rows(host).await? {
        if row.node.as_deref() == Some(node) && !row.current {
            retire(host, row.id).await?;
        }
    }
    let key = random_key("orbit-node").map_err(|_| unavailable())?;
    host.database()?
        .query(
            "INSERT OR IGNORE INTO ai_router_node_keys (node, nats_key, router_key, created_at)
             SELECT id, nats_key, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now') FROM nodes
             WHERE name = ?1 AND nats_key IS NOT NULL AND EXISTS (SELECT 1 FROM ai_router_setups)",
        )
        .bind(node)
        .bind(encrypt(key.expose().to_owned()).await?)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(Settled {
        accepted: settle(host).await?,
        retired: Vec::new(),
    })
}

/// Ends a key, as deleting its node's record does by itself. The router deletes it when it is [settled](settle).
async fn retire(host: &dyn Host, id: i64) -> HostResult<()> {
    host.database()?
        .query("UPDATE ai_router_node_keys SET node = NULL, registered = 0 WHERE id = ?1")
        .bind(id)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

/// Makes the router's key list hold the key of every node that runs Instances, and none of a node that left or has another
/// identity now. It also puts back a key someone removed at the router.
pub(crate) async fn reconcile(host: &dyn Host) -> HostResult<Settled> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let mut retired = Vec::new();
    for row in rows(host).await? {
        let Some(name) = row.node else { continue };
        let node = host.node(&name).await?;
        if row.current && node.as_ref().is_some_and(holds_key) {
            continue;
        }
        retire(host, row.id).await?;
        retired.push(name);
    }
    Ok(Settled {
        accepted: settle(host).await?,
        retired,
    })
}

/// The Hub's own client key at the present router.
async fn own_key(host: &dyn Host) -> HostResult<Option<Secret>> {
    let row = host
        .database()?
        .query("SELECT client_key FROM ai_router_setups WHERE id = 1 AND client_key IS NOT NULL")
        .select_one()
        .await
        .map_err(database_error)?;
    row.map(|row| {
        let key: Encrypted<String> = row.try_get(0).map_err(database_error)?;
        Ok(Secret::new(key.into_inner()))
    })
    .transpose()
}

/// Writes the recorded keys to the router, then records that it has them. While the extension is off it
/// only ends the keys that ended here. Answers the nodes whose key the router accepts from now on. Called with the lock
/// held.
async fn settle(host: &dyn Host) -> HostResult<Vec<String>> {
    let (mut held, ended): (Vec<_>, Vec<_>) = rows(host)
        .await?
        .into_iter()
        .partition(|row| row.node.is_some());
    if !host.extension_enabled(crate::SLUG).await? {
        held.clear();
    }
    if held.is_empty() && ended.is_empty() {
        return Ok(Vec::new());
    }
    let config = load_config(host).await?.ok_or_else(unavailable)?;
    let own = own_key(host).await?;
    let secrets = |rows: &[Row]| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>();
    change(&config, &secrets(&held), &secrets(&ended), own.as_ref()).await?;
    let db = host.database()?;
    for row in ended {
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

/// Runs `replace`, which gives up the present setup, and takes every node key from its node in one transaction, so no node
/// ever gets one router's address with another's key. Each key stays recorded with the way to its router until
/// [`end_left`] has deleted it there. A setup the Hub cannot read has no `previous`, and its
/// keys go with it.
pub(crate) async fn leave(
    host: &dyn Host,
    previous: Option<&Config>,
    replace: impl Future<Output = HostResult<()>> + Send,
) -> HostResult<()> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let retire = if previous.is_some() {
        "UPDATE ai_router_node_keys SET node = NULL, registered = 0,
             router_url = (SELECT router_url FROM ai_router_setups WHERE id = 1),
             management_key = (SELECT management_key FROM ai_router_setups WHERE id = 1)
         WHERE router_url IS NULL"
    } else {
        "DELETE FROM ai_router_node_keys WHERE router_url IS NULL"
    };
    orbit_extension::transaction(database_error, async {
        host.database()?
            .query(retire)
            .statement()
            .await
            .map_err(database_error)?;
        replace.await
    })
    .await
}

/// A router the Hub left, with the keys it may still accept.
struct Left {
    config: Config,
    keys: Vec<(i64, Secret)>,
}

/// Deletes the node keys at the routers the Hub left. One that does not answer keeps its records for the next time, and
/// never holds up another.
pub(crate) async fn end_left(host: &dyn Host) -> HostResult<()> {
    let db = host.database()?;
    let rows = db
        .query(
            "SELECT id, router_key, router_url, management_key FROM ai_router_node_keys
             WHERE router_url IS NOT NULL ORDER BY id",
        )
        .select()
        .await
        .map_err(database_error)?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut routers: BTreeMap<String, Left> = BTreeMap::new();
    for row in &rows {
        let key: Encrypted<String> = row.try_get(1).map_err(database_error)?;
        let url: String = row.try_get(2).map_err(database_error)?;
        let management_key: Encrypted<String> = row.try_get(3).map_err(database_error)?;
        let origin = router_origin(&url).to_owned();
        let config = Config {
            url,
            management_key: Secret::new(management_key.into_inner()),
        };
        let left = routers.entry(origin).or_insert_with(|| Left {
            config: config.clone(),
            keys: Vec::new(),
        });
        // The way to it that was used last.
        left.config = config;
        left.keys.push((
            row.try_get(0).map_err(database_error)?,
            Secret::new(key.into_inner()),
        ));
    }
    // The Hub can be back at one of them, with a newer management key and its own client key.
    let mut own = None;
    if let Some(present) = load_config(host).await?
        && let Some(left) = routers.get_mut(router_origin(&present.url))
    {
        own = own_key(host)
            .await?
            .map(|key| (router_origin(&present.url).to_owned(), key));
        left.config = present;
    }
    let mut result = Ok(());
    for (origin, left) in routers {
        let keys: Vec<Secret> = left.keys.iter().map(|(_, key)| key.clone()).collect();
        let own = own
            .as_ref()
            .and_then(|(at, key)| (*at == origin).then_some(key));
        if let Err(error) = change(&left.config, &[], &keys, own).await {
            result = Err(error);
            continue;
        }
        for (id, _) in left.keys {
            db.query("DELETE FROM ai_router_node_keys WHERE id = ?1")
                .bind(id)
                .statement()
                .await
                .map_err(database_error)?;
        }
    }
    result
}

/// The ports the Hub needs until it has deleted every key that ended: of each router it left ([`end_left`]), and of the
/// present one ([`settle`]). It reads the records of the keys, never a key.
pub(crate) async fn cleanup_exposures(host: &dyn Host) -> HostResult<Vec<CleanupExposure>> {
    let rows = host
        .database()?
        .query(
            "SELECT router_url FROM ai_router_node_keys WHERE router_url IS NOT NULL
             UNION
             SELECT router_url FROM ai_router_setups WHERE id = 1 AND EXISTS
                 (SELECT 1 FROM ai_router_node_keys WHERE node IS NULL AND router_url IS NULL)",
        )
        .select()
        .await
        .map_err(database_error)?;
    let mut out = Vec::new();
    for row in &rows {
        let url: String = row.try_get(0).map_err(database_error)?;
        out.extend(router_endpoint(&url).map(|(node, port)| CleanupExposure {
            node,
            service: crate::SLUG,
            port,
        }));
    }
    Ok(out)
}

/// Runs `replace`, which saves a setup for the present router with the client key `new`. Where the router lists the client
/// key it replaces, the router takes `new` first, so the Hub always has one that works. The present key stays listed: the operator can have
/// given it to others.
///
/// Until the setup is saved, `new` is recorded as a key that ended. So whatever stops this half way, the next
/// [`reconcile`] deletes it at the router. A router that does not answer refuses the setup, which then changed nothing.
pub(crate) async fn succeed_own(
    host: &dyn Host,
    config: &Config,
    new: &Secret,
    replace: impl Future<Output = HostResult<()>> + Send,
) -> HostResult<()> {
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let Some(old) = own_key(host)
        .await?
        .filter(|old| old.expose() != new.expose())
    else {
        return replace.await;
    };
    let failed = |error: FetchError| {
        tracing::warn!(
            ?error,
            "the Hub's new client key could not be listed at CLIProxyAPI"
        );
        unavailable()
    };
    let router = Management::new(config).map_err(failed)?;
    let [old_listed, new_listed] = router.lists([&old, new]).await.map_err(failed)?;
    // An earlier attempt that stopped half way left its record, and maybe the key at the router.
    let mut recorded = recorded(host, new).await?;
    if recorded.is_empty() {
        if new_listed || !old_listed {
            return replace.await;
        }
        host.database()?
            .query(
                "INSERT INTO ai_router_node_keys (nats_key, router_key, created_at)
                 VALUES ('', ?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            )
            .bind(encrypt(new.expose().to_owned()).await?)
            .statement()
            .await
            .map_err(database_error)?;
        recorded = self::recorded(host, new).await?;
    }
    router.succeed_client_key(&old, new).await.map_err(failed)?;
    orbit_extension::transaction(database_error, async {
        replace.await?;
        for id in recorded {
            host.database()?
                .query("DELETE FROM ai_router_node_keys WHERE id = ?1")
                .bind(id)
                .statement()
                .await
                .map_err(database_error)?;
        }
        Ok(())
    })
    .await
}

/// The records of `key` as one that ended at the present router.
async fn recorded(host: &dyn Host, key: &Secret) -> HostResult<Vec<i64>> {
    let rows = rows(host).await?.into_iter();
    Ok(rows
        .filter(|row| row.node.is_none() && row.key.expose() == key.expose())
        .map(|row| row.id)
        .collect())
}

async fn change(
    config: &Config,
    add: &[Secret],
    remove: &[Secret],
    own: Option<&Secret>,
) -> HostResult<()> {
    let changed = async {
        Management::new(config)?
            .change_client_keys(add, remove, own)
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
