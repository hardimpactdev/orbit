//! WebSocket apps and the registry Reverb loads them from: one epoch and a revision that
//! every app change advances (Orbit's `websocket_registry` and `websocket_apps`).

use chrono::{DateTime, Utc};
use laravel::db::Row;

use super::{Encrypted, Result, encrypt, sql, time, ts};
use serde::Serialize;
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

/// The listener a container has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// The one on this node.
    To(String),
    None,
    /// It has one, and no record tells which. Nobody is let in for it ([`unresolved_listeners`]).
    Unresolved,
}

/// Records which listener the `side` of an attached Instance has now. Nothing for an Instance that attaches no app.
pub async fn bind(instance_id: i64, side: Side, binding: &Binding) -> Result<()> {
    let update = match side {
        Side::Web => {
            "UPDATE websocket_app_targets SET listener_node = (SELECT id FROM nodes WHERE name = ?2) WHERE instance_id = ?1"
        }
        Side::Worker => {
            "UPDATE websocket_app_targets SET worker_listener_node = (SELECT id FROM nodes WHERE name = ?2) WHERE instance_id = ?1"
        }
    };
    let listener = match binding {
        Binding::To(node) => Some(node.as_str()),
        Binding::None | Binding::Unresolved => None,
    };
    crate::db::transaction(async |_| {
        let attached = sql(update)?
            .bind(instance_id)
            .bind(listener)
            .update()
            .await?;
        sql("DELETE FROM websocket_unresolved_listeners WHERE instance_id = ?1 AND side = ?2")?
            .bind(instance_id)
            .bind(side.as_str())
            .delete()
            .await?;
        if attached > 0 && *binding == Binding::Unresolved {
            unresolve(instance_id, side).await?;
        }
        Ok(())
    })
    .await
}

async fn unresolve(instance_id: i64, side: Side) -> Result<()> {
    sql("INSERT INTO websocket_unresolved_listeners (instance_id, side) VALUES (?1, ?2) ON CONFLICT DO NOTHING")?
        .bind(instance_id)
        .bind(side.as_str())
        .statement()
        .await
        .map(drop)
}

/// Records that the `side` of an Instance may have `binding` by now, or still the one it had: that one stays on record, and the
/// side is unresolved unless they are the same.
pub async fn doubt(instance_id: i64, side: Side, binding: &Binding) -> Result<()> {
    crate::db::transaction(async |_| {
        let recorded = match side {
            Side::Web => "SELECT n.name FROM websocket_app_targets t LEFT JOIN nodes n ON n.id = t.listener_node WHERE t.instance_id = ?1",
            Side::Worker => "SELECT n.name FROM websocket_app_targets t LEFT JOIN nodes n ON n.id = t.worker_listener_node WHERE t.instance_id = ?1",
        };
        let recorded = sql(recorded)?.bind(instance_id).scalar::<Option<String>>().await?;
        let recorded = recorded.map(|node| node.map_or(Binding::None, Binding::To));
        if recorded.is_some_and(|recorded| recorded != *binding) {
            unresolve(instance_id, side).await?;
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
}

/// Every side whose listener is unresolved. The next deploy of the Instance, or change of its attachments, that succeeds settles
/// it. Until then a listener whose removal failed may have a consumer that its node would close out under strict access.
pub async fn unresolved_listeners() -> Result<Vec<UnresolvedListener>> {
    sql("SELECT u.instance_id, u.side, n.name FROM websocket_unresolved_listeners u JOIN instances i ON i.id = u.instance_id
         JOIN nodes n ON n.id = CASE u.side WHEN 'web' THEN i.node ELSE i.worker_node END ORDER BY 1, 2")?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(UnresolvedListener {
                instance_id: r.try_get(0)?,
                side: r.try_get(1)?,
                consumer: r.try_get(2)?,
            })
        })
        .collect()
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

/// Records the listener configuration and its time.
pub async fn record_node(r: &NodeRecord) -> Result<()> {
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
