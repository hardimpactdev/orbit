//! WebSocket apps and the registry Reverb loads them from: one epoch and a revision that
//! every app change advances (Orbit's `websocket_registry` and `websocket_apps`).

use chrono::{DateTime, Utc};
use laravel::db::Row;

use super::{Encrypted, Result, encrypt, held_paths, sql, time, ts};
use crate::firewall::exposures::Opening;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The public name of the app reserved for Orbit's control plane, outside the Project app registry.
pub const HUB_APP: &str = "hub";

/// The name its row keeps. A Hub that was rolled back knows the reserved app by it alone: under another one it would
/// publish the app's secret to every websocket node, and let an Instance attach it.
const STORED_HUB_APP: &str = "gateway";

/// The public name of the app row `a`. An earlier Hub reserved `gateway` alone, so a Project app may already be called
/// [`HUB_APP`]. It keeps the name, and the reserved app then stays [`STORED_HUB_APP`] in public too, so no two apps share
/// one. Asked of the rows each time: a Hub that was rolled back may make such an app later.
macro_rules! public_name {
    () => {
        "iif(a.name = 'gateway' AND NOT EXISTS (SELECT 1 FROM websocket_apps WHERE name = 'hub'), 'hub', a.name)"
    };
}

/// The columns [`row`] reads, of the app row `a`.
macro_rules! columns {
    () => {
        concat!(
            "a.id, ",
            public_name!(),
            ", a.app_id, a.key, a.secret, a.credential_generation, a.created_at, a.revision, a.name"
        )
    };
}

/// Whether no Project app may be created as `name`: both names mean the reserved app.
#[must_use]
pub fn is_reserved(name: &str) -> bool {
    [HUB_APP, STORED_HUB_APP].contains(&name)
}

/// Orbit's limit on apps in one registry.
pub const APP_LIMIT: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct App {
    pub id: i64,
    /// The public name (`public_name!`).
    pub name: String,
    /// Whether this is Orbit's own app. Its name does not say so: a Project app may be called [`HUB_APP`] too.
    #[serde(skip)]
    pub reserved: bool,
    pub app_id: String,
    pub key: String,
    /// Encrypted with `APP_KEY`; never shown.
    #[serde(skip)]
    pub secret: Encrypted<String>,
    pub credential_generation: i64,
    pub created_at: DateTime<Utc>,
    /// The registry revision of the app's last change.
    pub revision: i64,
}

fn row(r: &Row) -> Result<App> {
    Ok(App {
        id: r.try_get(0)?,
        name: r.try_get(1)?,
        reserved: r.try_get::<String>(8)? == STORED_HUB_APP,
        app_id: r.try_get(2)?,
        key: r.try_get(3)?,
        secret: r.try_get::<Encrypted<String>>(4)?,
        credential_generation: r.try_get(5)?,
        created_at: time(r, 6)?,
        revision: r.try_get(7)?,
    })
}

/// The registry version: epoch and revision.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub epoch: String,
    pub revision: i64,
}

pub async fn version() -> Result<Version> {
    sql("SELECT epoch, revision FROM websocket_registry WHERE id = 1")?
        .select_one()
        .await?
        .as_ref()
        .map(|r| {
            Ok::<_, laravel::Error>(Version {
                epoch: r.try_get(0)?,
                revision: r.try_get(1)?,
            })
        })
        .transpose()?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

#[derive(Debug, PartialEq)]
pub enum CreateRefused {
    NameTaken,
    Limit,
}

/// Checks the registry limits while the caller holds the registry lock. A name is taken by the row that has it.
pub async fn check_create(name: &str) -> Result<std::result::Result<(), CreateRefused>> {
    let taken = sql("SELECT 1 FROM websocket_apps WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?;
    if taken.is_some() {
        return Ok(Err(CreateRefused::NameTaken));
    }
    let count: i64 = sql("SELECT COUNT(*) FROM websocket_apps")?
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))?;
    if count >= APP_LIMIT {
        return Ok(Err(CreateRefused::Limit));
    }
    Ok(Ok(()))
}

/// Stores a published app at its reserved registry revision.
pub async fn insert(
    name: &str,
    app: &orbit_proto::websocket_apps::App,
    now: DateTime<Utc>,
    version: &Version,
) -> Result<()> {
    sql("INSERT INTO websocket_apps (name, app_id, key, secret, credential_generation, created_at, revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
        .bind(name)
        .bind(&app.app_id)
        .bind(&app.key)
        .bind(&encrypt(app.secret.clone()).await?)
        .bind(app.credential_generation)
        .bind(ts(now))
        .bind(version.revision)
        .update()
        .await?;
    Ok(())
}

/// Removes the row after the KV purge has been acknowledged.
pub async fn remove(name: &str) -> Result<bool> {
    Ok(sql("DELETE FROM websocket_apps WHERE name = ?1")?
        .bind(name)
        .update()
        .await?
        != 0)
}

/// Seeds a registry app directly in database fixtures.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn create(
    name: &str,
    app_id: &str,
    key: &str,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<std::result::Result<Version, CreateRefused>> {
    crate::db::transaction(async |_| {
        if let Err(refused) = check_create(name).await? {
            return Ok(Err(refused));
        }
        let v = advance().await?;
        let app = orbit_proto::websocket_apps::App {
            app_id: app_id.to_owned(),
            key: key.to_owned(),
            secret: secret.to_owned(),
            credential_generation: 1,
        };
        insert(name, &app, now, &v).await?;
        Ok(Ok(v))
    })
    .await
}

/// Removes an app directly in database fixtures.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn delete(name: &str) -> Result<Option<Version>> {
    crate::db::transaction(async |_| {
        if !remove(name).await? {
            return Ok(None);
        }
        advance().await.map(Some)
    })
    .await
}

/// Stores the new credentials and all attached environments inside the caller's transaction.
pub async fn rotate(
    app: &App,
    version: &Version,
    instance_ids: &[i64],
    values: &serde_json::Map<String, Value>,
) -> Result<()> {
    sql(
        "UPDATE websocket_apps SET secret = ?2, key = ?3, credential_generation = ?4, revision = ?5
         WHERE id = ?1",
    )?
    .bind(app.id)
    .bind(&app.secret)
    .bind(&app.key)
    .bind(app.credential_generation)
    .bind(version.revision)
    .update()
    .await?;
    for id in instance_ids {
        for (key, value) in values {
            super::instances::put_environment(*id, key, value).await?;
        }
    }
    Ok(())
}

/// Reserves a revision before publishing. Failed writes leave a gap so a retry never reuses a
/// revision that an agent might already have loaded after an ambiguous acknowledgement.
pub async fn advance() -> Result<Version> {
    sql("UPDATE websocket_registry SET revision = revision + 1 WHERE id = 1")?
        .update()
        .await?;
    version().await
}

/// The app with the public `name`. [`STORED_HUB_APP`] always finds the reserved app.
pub async fn get(name: &str) -> Result<Option<App>> {
    sql(concat!(
        "SELECT ",
        columns!(),
        " FROM websocket_apps a WHERE a.name = ?1 OR ",
        public_name!(),
        " = ?1"
    ))?
    .bind(name)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Apps by public name, after `after`.
pub async fn list(after: Option<&str>, limit: usize) -> Result<Vec<App>> {
    sql(concat!(
        "SELECT ",
        columns!(),
        " FROM websocket_apps a WHERE ?1 IS NULL OR ",
        public_name!(),
        " > ?1 ORDER BY 2 LIMIT ?2"
    ))?
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// An attachment or rotation may still be writing the old listener.
pub async fn binding_change_running() -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
        AND kind IN ('instance.websocket_add', 'websocket.app_rotate'))",
    )?
    .scalar()
    .await?
    .unwrap_or(false))
}

/// Active Instances with an attached app, including sleeping development Instances.
pub async fn active_attached_instances() -> Result<Vec<i64>> {
    sql(
        "SELECT i.id FROM websocket_app_targets t JOIN instances i ON i.id = t.instance_id
         WHERE i.status = 'active' ORDER BY i.id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// The Instances that attach an app (`instance:websocket:add`), by id.
pub async fn attached_instance_ids(app: i64) -> Result<Vec<i64>> {
    sql("SELECT instance_id FROM websocket_app_targets WHERE websocket_app_id = ?1 ORDER BY instance_id")?
        .bind(app)
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// The app an Instance attaches; an Instance holds at most one.
pub async fn target(instance_id: i64) -> Result<Option<App>> {
    sql(concat!(
        "SELECT ",
        columns!(),
        " FROM websocket_app_targets t JOIN websocket_apps a ON a.id = t.websocket_app_id
         WHERE t.instance_id = ?1"
    ))?
    .bind(instance_id)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Records the Instance's app, replacing the one it held.
pub async fn set_target(instance_id: i64, app: i64, now: DateTime<Utc>) -> Result<()> {
    sql(
        "INSERT INTO websocket_app_targets (instance_id, websocket_app_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT (instance_id) DO UPDATE SET
             websocket_app_id = excluded.websocket_app_id, updated_at = excluded.updated_at",
    )?
    .bind(instance_id)
    .bind(app)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// One side of an Instance that reaches a listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// The Instance's own node.
    Web,
    /// Its worker node.
    Worker,
}

impl Side {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Worker => "worker",
        }
    }

    pub(super) fn named(name: &str) -> Result<Self> {
        let sides = [Self::Web, Self::Worker].into_iter();
        let mut named = sides.filter(|side| side.as_str() == name);
        named
            .next()
            .ok_or_else(|| laravel::Error::msg("a side of an Instance does not read"))
    }
}

/// The listener a container has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// The one on this node.
    To(String),
    None,
    /// It has one, and no record tells which ([`unresolved_listeners`]).
    Unresolved,
}

impl Binding {
    fn node(&self) -> Option<&str> {
        match self {
            Self::To(node) => Some(node),
            Self::None | Self::Unresolved => None,
        }
    }
}

/// Records which listener the `side` of an Instance has now, for certain: whatever was in doubt about it is settled, and the paths
/// that were kept for it go ([`doubt_keeping`]). One that is [unresolved](Binding::Unresolved) leaves the last certain one on
/// record beside the doubt. While the Instance has no attachment on record, as during its first one, the listener is kept beside
/// (`websocket_unattached_listeners`).
pub async fn bind(instance_id: i64, side: Side, binding: &Binding) -> Result<()> {
    if *binding == Binding::Unresolved {
        return unresolve(instance_id, side).await.map(drop);
    }
    crate::db::transaction(async |_| {
        record(instance_id, side, binding.node()).await?;
        held_paths::settle_listeners(instance_id, side).await
    })
    .await
}

/// Puts the listener on `node` on record for the `side`, or none, and takes the doubt back.
async fn record(instance_id: i64, side: Side, node: Option<&str>) -> Result<()> {
    let update = match side {
        Side::Web => {
            "UPDATE websocket_app_targets SET listener_node = (SELECT id FROM nodes WHERE name = ?2) WHERE instance_id = ?1"
        }
        Side::Worker => {
            "UPDATE websocket_app_targets SET worker_listener_node = (SELECT id FROM nodes WHERE name = ?2) WHERE instance_id = ?1"
        }
    };
    crate::db::transaction(async |_| {
        let attached = sql(update)?.bind(instance_id).bind(node).update().await?;
        for settled in [
            "DELETE FROM websocket_unattached_listeners WHERE instance_id = ?1 AND side = ?2",
            "DELETE FROM websocket_unresolved_listeners WHERE instance_id = ?1 AND side = ?2",
        ] {
            sql(settled)?
                .bind(instance_id)
                .bind(side.as_str())
                .delete()
                .await?;
        }
        match node {
            Some(node) if attached == 0 => sql(
                "INSERT INTO websocket_unattached_listeners (instance_id, side, listener_node)
                     SELECT ?1, ?2, id FROM nodes WHERE name = ?3",
            )?
            .bind(instance_id)
            .bind(side.as_str())
            .bind(node)
            .statement()
            .await
            .map(drop),
            _ => Ok(()),
        }
    })
    .await
}

/// Notes the Operation that put the side in doubt, unless it was in doubt before. Answers whether it was not.
async fn unresolve(instance_id: i64, side: Side) -> Result<bool> {
    let operation = crate::operations::current_operation().map(|id| id.to_string());
    sql("INSERT INTO websocket_unresolved_listeners (instance_id, side, operation_id) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING")?
        .bind(instance_id)
        .bind(side.as_str())
        .bind(operation)
        .update()
        .await
        .map(|raised| raised > 0)
}

/// Records, before an order is sent, that the `side` of an Instance may have `binding` from now on. What it had stays on
/// record, and the side is unresolved unless they are the same. So whatever becomes of the order or of this Hub, nobody takes
/// the former listener for certain. [`bind`] settles it, or [`keep`]. Answers whether the side was certain before.
pub async fn doubt(instance_id: i64, side: Side, binding: &Binding) -> Result<bool> {
    crate::db::transaction(async |_| {
        let recorded = last_listener(instance_id, side).await?;
        if recorded.map_or(Binding::None, Binding::To) == *binding {
            return Ok(false);
        }
        unresolve(instance_id, side).await
    })
    .await
}

/// What [`doubt_keeping`] recorded for one order, for when that order never started ([`Doubt::take_back`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Doubt {
    /// The side was certain before.
    raised: bool,
    /// The record that keeps the paths.
    kept: Option<i64>,
}

/// [`doubt`], which also keeps `openings`, the ways of the side to every listener that it may have, while it is unresolved. They
/// outlive the running Operation: only [`bind`] ends them, or the Instance's removal.
pub async fn doubt_keeping(
    instance_id: i64,
    side: Side,
    binding: &Binding,
    openings: &[Opening],
) -> Result<Doubt> {
    crate::db::transaction(async |_| {
        let raised = doubt(instance_id, side, binding).await?;
        let kept = match crate::operations::running_operation() {
            Some(operation) if is_unresolved(instance_id, side).await? => {
                held_paths::keep_listeners(operation, instance_id, side, openings).await?
            }
            _ => None,
        };
        Ok(Doubt { raised, kept })
    })
    .await
}

impl Doubt {
    /// The order never reached the container of the `side`, so all is as it was before it. A doubt from before stays, with its
    /// paths, also one that an earlier order of the same Operation left.
    pub async fn take_back(self, instance_id: i64, side: Side) -> Result<()> {
        crate::db::transaction(async |_| {
            if let Some(kept) = self.kept {
                held_paths::abandon(kept).await?;
            }
            if self.raised {
                keep(instance_id, side).await?;
            }
            Ok(())
        })
        .await
    }
}

/// Whether nobody knows which listener the `side` of an Instance has.
pub async fn is_unresolved(instance_id: i64, side: Side) -> Result<bool> {
    let doubts = "SELECT EXISTS (SELECT 1 FROM websocket_unresolved_listeners WHERE instance_id = ?1 AND side = ?2)";
    let doubts = sql(doubts)?.bind(instance_id).bind(side.as_str());
    Ok(doubts.scalar().await?.unwrap_or(false))
}

/// The node of the listener that the `side` of an Instance was given last for certain.
pub async fn last_listener(instance_id: i64, side: Side) -> Result<Option<String>> {
    let recorded = match side {
        Side::Web => "SELECT n.name FROM nodes n WHERE n.id = COALESCE(
                          (SELECT listener_node FROM websocket_app_targets WHERE instance_id = ?1),
                          (SELECT listener_node FROM websocket_unattached_listeners WHERE instance_id = ?1 AND side = 'web'))",
        Side::Worker => "SELECT n.name FROM nodes n WHERE n.id = COALESCE(
                             (SELECT worker_listener_node FROM websocket_app_targets WHERE instance_id = ?1),
                             (SELECT listener_node FROM websocket_unattached_listeners WHERE instance_id = ?1 AND side = 'worker'))",
    };
    sql(recorded)?.bind(instance_id).scalar().await
}

/// [`last_listener`], when nothing put it in doubt since.
pub async fn settled_listener(instance_id: i64, side: Side) -> Result<Option<String>> {
    if is_unresolved(instance_id, side).await? {
        return Ok(None);
    }
    last_listener(instance_id, side).await
}

/// Records that another container serves `side` now, which came back with a listener of its own time that no record tells. The one on
/// record was the former container's, and lets nobody in any more. Paths that were kept for the side stay: nothing is certain yet.
pub async fn replaced(instance_id: i64, side: Side) -> Result<()> {
    crate::db::transaction(async |_| {
        record(instance_id, side, None).await?;
        unresolve(instance_id, side).await.map(drop)
    })
    .await
}

/// Takes back the doubt that the current Operation raised about `side` ([`doubt`]), once it is certain that the container did not
/// take the other listener. An earlier doubt stays.
pub async fn keep(instance_id: i64, side: Side) -> Result<()> {
    let Some(operation) = crate::operations::current_operation() else {
        return Ok(());
    };
    crate::db::transaction(async |_| {
        let taken_back = sql("DELETE FROM websocket_unresolved_listeners WHERE instance_id = ?1 AND side = ?2 AND operation_id = ?3")?
            .bind(instance_id)
            .bind(side.as_str())
            .bind(operation.to_string())
            .delete()
            .await?;
        if taken_back > 0 {
            held_paths::settle_listeners(instance_id, side).await?;
        }
        Ok(())
    })
    .await
}

/// One side of an Instance that has a listener nobody knows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnresolvedListener {
    pub instance_id: i64,
    /// `web` or `worker`.
    pub side: String,
    /// The node the side runs on.
    pub consumer: String,
    /// The Operation that raised the doubt still runs, and ends it when it succeeds.
    pub running: bool,
}

/// Every side whose listener is unresolved. The next deploy of the Instance, or change of its attachments, that succeeds settles
/// it. Until then a listener whose removal failed may have a consumer that its node would close out under strict access.
pub async fn unresolved_listeners() -> Result<Vec<UnresolvedListener>> {
    sql("SELECT u.instance_id, u.side, n.name,
                EXISTS (SELECT 1 FROM operations o WHERE o.id = u.operation_id AND o.status = 'running')
         FROM websocket_unresolved_listeners u JOIN instances i ON i.id = u.instance_id
         JOIN nodes n ON n.id = CASE u.side WHEN 'web' THEN i.node ELSE i.worker_node END ORDER BY 1, 2")?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(UnresolvedListener {
                instance_id: r.try_get(0)?,
                side: r.try_get(1)?,
                consumer: r.try_get(2)?,
                running: r.try_get::<i64>(3)? != 0,
            })
        })
        .collect()
}

/// Every node that runs a side of an Instance, with the node of the listener that the side was given last for certain. What a side
/// would get with its next change is no use of a listener, and neither is what it may have got.
pub async fn listener_uses() -> Result<std::collections::BTreeSet<(String, String)>> {
    sql("SELECT n.name, l.name FROM (
             SELECT i.node AS consumer, t.listener_node AS listener
             FROM websocket_app_targets t JOIN instances i ON i.id = t.instance_id
             UNION ALL
             SELECT i.worker_node, t.worker_listener_node
             FROM websocket_app_targets t JOIN instances i ON i.id = t.instance_id
             UNION ALL
             SELECT CASE u.side WHEN 'web' THEN i.node ELSE i.worker_node END, u.listener_node
             FROM websocket_unattached_listeners u JOIN instances i ON i.id = u.instance_id
         ) s JOIN nodes n ON n.id = s.consumer JOIN nodes l ON l.id = s.listener")?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Whether the Instance may have a listener that its attachments on record do not account for: a side is unresolved, or took one
/// with a first attachment that failed.
pub async fn unsettled(instance_id: i64) -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM websocket_unresolved_listeners WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM websocket_unattached_listeners WHERE instance_id = ?1)",
    )?
    .bind(instance_id)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// Removes the Instance's attachment of `app`. Returns false when it held another app or none.
pub async fn delete_target(instance_id: i64, app: i64) -> Result<bool> {
    let n =
        sql("DELETE FROM websocket_app_targets WHERE instance_id = ?1 AND websocket_app_id = ?2")?
            .bind(instance_id)
            .bind(app)
            .delete()
            .await?;
    Ok(n > 0)
}

impl App {
    pub fn registry_entry(&self) -> orbit_proto::websocket_apps::App {
        orbit_proto::websocket_apps::App {
            app_id: self.app_id.clone(),
            key: self.key.clone(),
            secret: self.secret.as_str().to_owned(),
            credential_generation: self.credential_generation,
        }
    }
}

#[cfg(test)]
async fn snapshot_page(
    after: Option<&str>,
    limit: usize,
) -> Result<orbit_proto::websocket_apps::Page> {
    crate::db::transaction(async |_| {
        let v = version().await?;
        let rows = sql(concat!("SELECT ", columns!(), " FROM websocket_apps a
                        WHERE a.name <> ?3 AND (?1 IS NULL OR a.app_id > ?1) ORDER BY a.app_id LIMIT ?2"))?
            .bind(after).bind((limit + 1) as i64).bind(STORED_HUB_APP).select().await?;
        let apps: Vec<_> = rows.iter().take(limit).map(|r| row(r).map(|a| a.registry_entry())).collect::<Result<_>>()?;
        let next = if rows.len() > limit { apps.last().map(|a| a.app_id.clone()) } else { None };
        Ok(orbit_proto::websocket_apps::Page { epoch: v.epoch, revision: v.revision, apps, next })
    }).await
}

/// A websocket node’s listener for Instances and the registry version when it was configured.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeRecord {
    pub node: String,
    pub epoch: String,
    pub revision: i64,
    /// The node's private address the listener binds.
    pub address: String,
    /// The Instance bridge's address the listener also binds, when the node has the bridge.
    pub bridge_address: Option<String>,
    pub applied_at: DateTime<Utc>,
}

fn node_row(r: &Row) -> Result<NodeRecord> {
    Ok(NodeRecord {
        node: r.try_get(0)?,
        epoch: r.try_get(1)?,
        revision: r.try_get(2)?,
        address: r.try_get(3)?,
        bridge_address: r.try_get(4)?,
        applied_at: time(r, 5)?,
    })
}

/// Records the listener configuration and its time. Reverb answered on that node, so its role counts as one that ran
/// (`node_roles_served`), also when a move to it fails before it is active: Instances may not come back from there.
pub async fn record_node(r: &NodeRecord) -> Result<()> {
    crate::db::transaction(async |_| {
        put_node(r).await?;
        sql("INSERT INTO node_roles_served (node, role)
             SELECT r.node, r.role FROM node_roles r JOIN nodes n ON n.id = r.node WHERE n.name = ?1 AND r.role = 'websocket'
             ON CONFLICT (node, role) DO NOTHING")?
            .bind(&r.node)
            .statement()
            .await
            .map(drop)
    })
    .await
}

async fn put_node(r: &NodeRecord) -> Result<()> {
    sql("INSERT INTO websocket_nodes (node, epoch, revision, address, bridge_address, applied_at)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (node) DO UPDATE SET epoch = excluded.epoch, revision = excluded.revision,
           address = excluded.address, bridge_address = excluded.bridge_address, applied_at = excluded.applied_at
         WHERE excluded.epoch <> websocket_nodes.epoch OR excluded.revision >= websocket_nodes.revision")?
        .bind(&r.node)
        .bind(&r.epoch)
        .bind(r.revision)
        .bind(&r.address)
        .bind(r.bridge_address.as_deref())
        .bind(ts(r.applied_at))
        .update()
        .await?;
    Ok(())
}

/// The record of every node whose websocket role is active, by node name.
pub async fn node_records() -> Result<Vec<NodeRecord>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = w.node), w.epoch, w.revision, w.address, w.bridge_address, w.applied_at
         FROM websocket_nodes w JOIN node_roles r ON r.node = w.node AND r.role = 'websocket' AND r.status = 'active'
         ORDER BY (SELECT name FROM nodes WHERE id = w.node)")?
        .select()
        .await?
        .iter()
        .map(node_row)
        .collect()
}

/// Every listener on record, also one that waits for its role: a relocation rebinds Instances to it before that.
pub async fn every_node_record() -> Result<Vec<NodeRecord>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node), epoch, revision, address, bridge_address, applied_at
         FROM websocket_nodes ORDER BY 1")?
    .select()
    .await?
    .iter()
    .map(node_row)
    .collect()
}

/// The nodes where the websocket role is active, by name.
pub async fn role_holders() -> Result<Vec<String>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node) FROM node_roles WHERE role = 'websocket' AND status = 'active' ORDER BY (SELECT name FROM nodes WHERE id = node)")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// The configured listener for `node`, regardless of its role status.
pub async fn node_record(node: &str) -> Result<Option<NodeRecord>> {
    sql(
        "SELECT (SELECT name FROM nodes WHERE id = node), epoch, revision, address, bridge_address, applied_at
         FROM websocket_nodes WHERE node = (SELECT id FROM nodes WHERE name = ?1)",
    )?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(node_row)
    .transpose()
}

/// Pending and failed installations still belong to the role. Removal cuts off new secrets.
pub async fn authorized(node: &str) -> crate::db::Result<bool> {
    Ok(crate::db::get_role(node, "websocket")
        .await?
        .is_some_and(|role| role.status != "removing"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::testing::testing)]
    async fn changes_advance_the_revision_and_the_snapshot_holds_secrets() {
        let start = version().await.unwrap();
        assert_eq!(start.revision, 1);
        assert_eq!(start.epoch.len(), 32);
        let v = create("app", "id1", "key1", "sec1", Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.revision, 2);
        assert_eq!(
            create("app", "id2", "key2", "sec2", Utc::now())
                .await
                .unwrap(),
            Err(CreateRefused::NameTaken)
        );
        let snap = snapshot_page(None, 128).await.unwrap();
        assert_eq!(snap.revision, 2);
        assert_eq!(snap.apps[0].secret, "sec1");
        assert!(
            !serde_json::to_string(&get("app").await.unwrap())
                .unwrap()
                .contains("sec1")
        );
        assert_eq!(delete("app").await.unwrap().unwrap().revision, 3);
        assert!(delete("app").await.unwrap().is_none());
        assert!(snapshot_page(None, 128).await.unwrap().apps.is_empty());
    }

    /// The reserved app is `hub` to callers and keeps the row name that every earlier Hub leaves out of the registry.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_reserved_app_keeps_the_row_an_earlier_hub_recognizes() {
        for name in ["gateway", "golf", "zulu"] {
            create(name, name, name, "secret", Utc::now())
                .await
                .unwrap()
                .unwrap();
        }
        let hub = get(HUB_APP).await.unwrap().unwrap();
        assert!(hub.reserved && hub.name == HUB_APP && hub.app_id == "gateway");
        assert!(is_reserved("hub") && is_reserved("gateway") && !is_reserved("golf"));
        // Pages follow the public names, so none is skipped.
        let first = list(None, 1).await.unwrap();
        assert_eq!(first[0].name, "golf");
        let rest = list(Some("golf"), 9).await.unwrap();
        assert_eq!(
            rest.iter().map(|app| app.name.as_str()).collect::<Vec<_>>(),
            ["hub", "zulu"]
        );
        // What the previous release publishes at start: every row that is not named `gateway`.
        let published = sql("SELECT app_id FROM websocket_apps WHERE name <> 'gateway' ORDER BY 1")
            .unwrap()
            .select()
            .await
            .unwrap()
            .iter()
            .map(|r| r.try_get::<String>(0).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(published, ["golf", "zulu"]);

        // A Project app that has the name `hub`, made before it was reserved or by a rolled back Hub, keeps it. Each of
        // the two is found by its own name, and pages of one leave neither out.
        create("hub", "project", "key", "secret", Utc::now())
            .await
            .unwrap()
            .unwrap();
        for (name, app_id, reserved) in [("hub", "project", false), ("gateway", "gateway", true)] {
            let app = get(name).await.unwrap().unwrap();
            assert_eq!(
                (app.name.as_str(), app.app_id.as_str(), app.reserved),
                (name, app_id, reserved)
            );
        }
        let (mut seen, mut after) = (Vec::new(), None);
        while let Some(app) = list(after.as_deref(), 1).await.unwrap().pop() {
            seen.push(app.name.clone());
            after = Some(app.name);
        }
        assert_eq!(seen, ["gateway", "golf", "hub", "zulu"]);
    }
}
