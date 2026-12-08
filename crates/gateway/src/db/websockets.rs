//! WebSocket apps and the registry Reverb loads them from: one epoch and a revision that
//! every app change advances (Orbit's `websocket_registry` and `websocket_apps`).

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Encrypted, Result, encrypt, sql, time, ts};
use serde::Serialize;
use serde_json::Value;

/// Reserved for Orbit's control plane, outside the Project app registry.
pub const GATEWAY_APP: &str = "gateway";

/// Orbit's limit on apps in one registry.
pub const APP_LIMIT: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct App {
    pub id: i64,
    pub name: String,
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

fn row(r: &AnyRow) -> Result<App> {
    Ok(App {
        id: r.try_get(0)?,
        name: r.try_get(1)?,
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

/// Checks the registry limits while the caller holds the registry lock.
pub(crate) async fn check_create(name: &str) -> Result<std::result::Result<(), CreateRefused>> {
    if get(name).await?.is_some() {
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
pub(crate) async fn insert(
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
pub(crate) async fn remove(name: &str) -> Result<bool> {
    Ok(sql("DELETE FROM websocket_apps WHERE name = ?1")?
        .bind(name)
        .update()
        .await?
        != 0)
}

/// Seeds a registry app directly in database fixtures.
#[cfg(test)]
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
#[cfg(test)]
pub async fn delete(name: &str) -> Result<Option<Version>> {
    crate::db::transaction(async |_| {
        if !remove(name).await? {
            return Ok(None);
        }
        advance().await.map(Some)
    })
    .await
}

/// What a rotation changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Rotated {
    pub version: Version,
    pub credential_generation: i64,
    /// The Instances whose stored keys now hold the new secret.
    pub instance_ids: Vec<i64>,
}

/// Orbit's `rotate` registry change, in one transaction: the app takes `secret` and its next credential generation,
/// each attached Instance stores `values` (the app's keys with the new secret), and the revision advances. None when
/// the app is gone.
pub async fn rotate(
    app: i64,
    key: &str,
    secret: &str,
    values: &serde_json::Map<String, Value>,
) -> Result<Option<Rotated>> {
    crate::db::transaction(async |_| {
        let changed = sql("UPDATE websocket_apps SET secret = ?2, key = ?3, credential_generation = credential_generation + 1
                           WHERE id = ?1")?
        .bind(app)
        .bind(&encrypt(secret.to_owned()).await?)
        .bind(key)
        .update()
        .await?;
        if changed == 0 {
            return Ok(None);
        }
        let credential_generation: i64 =
            sql("SELECT credential_generation FROM websocket_apps WHERE id = ?1")?
                .bind(app)
                .scalar()
                .await?
                .ok_or_else(|| laravel::Error::msg("query returned no row"))?;
        let instance_ids = attached_instance_ids(app).await?;
        for id in &instance_ids {
            for (key, value) in values {
                super::instances::put_environment(*id, key, value).await?;
            }
        }
        let version = advance().await?;
        sql("UPDATE websocket_apps SET revision = ?2 WHERE id = ?1")?
            .bind(app)
            .bind(version.revision)
            .update()
            .await?;
        Ok(Some(Rotated {
            version,
            credential_generation,
            instance_ids,
        }))
    })
    .await
}

/// Reserves a revision before publishing. Failed writes leave a gap so a retry never reuses a
/// revision that an agent might already have loaded after an ambiguous acknowledgement.
pub(crate) async fn advance() -> Result<Version> {
    sql("UPDATE websocket_registry SET revision = revision + 1 WHERE id = 1")?
        .update()
        .await?;
    version().await
}

pub async fn get(name: &str) -> Result<Option<App>> {
    sql("SELECT id, name, app_id, key, secret, credential_generation, created_at, revision FROM websocket_apps WHERE name = ?1")?.bind(name).select_one().await?.as_ref().map(row).transpose()
}

/// Apps by name, after `after`.
pub async fn list(after: Option<&str>, limit: usize) -> Result<Vec<App>> {
    sql("SELECT id, name, app_id, key, secret, credential_generation, created_at, revision FROM websocket_apps WHERE ?1 IS NULL OR name > ?1 ORDER BY name LIMIT ?2")?.bind(after).bind(limit as i64).select().await?.iter().map(row).collect()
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
    sql(
        "SELECT a.id, a.name, a.app_id, a.key, a.secret, a.credential_generation, a.created_at, a.revision
         FROM websocket_app_targets t JOIN websocket_apps a ON a.id = t.websocket_app_id
         WHERE t.instance_id = ?1",
    )?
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

/// Read the version and page in one transaction so a client can detect a change between pages.
pub async fn snapshot_page(
    after: Option<&str>,
    limit: usize,
) -> Result<orbit_proto::websocket_apps::Page> {
    crate::db::transaction(async |_| {
        let v = version().await?;
        let rows = sql("SELECT id, name, app_id, key, secret, credential_generation, created_at, revision
                        FROM websocket_apps WHERE name <> ?3 AND (?1 IS NULL OR app_id > ?1) ORDER BY app_id LIMIT ?2")?
            .bind(after).bind((limit + 1) as i64).bind(GATEWAY_APP).select().await?;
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

fn node_row(r: &AnyRow) -> Result<NodeRecord> {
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
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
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
    sql("SELECT w.node, w.epoch, w.revision, w.address, w.bridge_address, w.applied_at
         FROM websocket_nodes w JOIN node_roles r ON r.node = w.node AND r.role = 'websocket' AND r.status = 'active'
         ORDER BY w.node")?
        .select()
        .await?
        .iter()
        .map(node_row)
        .collect()
}

/// The nodes where the websocket role is active, by name.
pub async fn role_holders() -> Result<Vec<String>> {
    sql("SELECT node FROM node_roles WHERE role = 'websocket' AND status = 'active' ORDER BY node")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// The configured listener for `node`, regardless of its role status.
pub async fn node_record(node: &str) -> Result<Option<NodeRecord>> {
    sql(
        "SELECT node, epoch, revision, address, bridge_address, applied_at
         FROM websocket_nodes WHERE node = ?1",
    )?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(node_row)
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::app::testing)]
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
}
