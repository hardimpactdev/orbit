//! WebSocket apps and the registry Reverb loads them from: one epoch and a revision that
//! every app change advances (Orbit's `websocket_registry` and `websocket_apps`).

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Encrypted, Result, encrypt, sql, time, ts};
use serde::Serialize;
use serde_json::{Value, json};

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
    /// The registry revision of the app's last change (create or rotate): a node that confirmed it serves the app as
    /// stored.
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

/// Stores an app and advances the registry revision, in one transaction.
pub async fn create(
    name: &str,
    app_id: &str,
    key: &str,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<std::result::Result<Version, CreateRefused>> {
    laravel::db::transaction(async |_| {
        if get(name).await?.is_some() {
            return Ok(Err(CreateRefused::NameTaken));
        }
        let count: i64 = sql("SELECT COUNT(*) FROM websocket_apps")?.scalar().await?.ok_or_else(|| laravel::Error::msg("query returned no row"))?;
        if count >= APP_LIMIT {
            return Ok(Err(CreateRefused::Limit));
        }
        let v = advance().await?;
        sql("INSERT INTO websocket_apps (name, app_id, key, secret, credential_generation, created_at, revision)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)")?.bind(name).bind(app_id).bind(key).bind(&encrypt(secret.to_owned()).await?).bind(ts(now)).bind(v.revision).update().await?;
        Ok(Ok(v))
    })
    .await
}

/// Deletes an app and advances the registry revision. Returns None when the app is gone.
pub async fn delete(name: &str) -> Result<Option<Version>> {
    laravel::db::transaction(async |_| {
        if sql("DELETE FROM websocket_apps WHERE name = ?1")?
            .bind(name)
            .update()
            .await?
            == 0
        {
            return Ok(None);
        }
        let v = advance().await?;
        Ok(Some(v))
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
    secret: &str,
    values: &serde_json::Map<String, Value>,
) -> Result<Option<Rotated>> {
    laravel::db::transaction(async |_| {
        let changed = sql("UPDATE websocket_apps SET secret = ?2, credential_generation = credential_generation + 1
                           WHERE id = ?1")?
        .bind(app)
        .bind(&encrypt(secret.to_owned()).await?)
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

async fn advance() -> Result<Version> {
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

/// The whole registry as Reverb loads it, with secrets (Orbit's `WebSocketRegistry::snapshot`).
pub async fn snapshot() -> Result<Value> {
    laravel::db::transaction(async |_| {
        let v = version().await?;

        let apps = sql("SELECT id, name, app_id, key, secret, credential_generation, created_at, revision FROM websocket_apps ORDER BY app_id")?.select().await?
            .iter()
            .map(|a| {
                row(a).map(|a| {
                    json!({
                        "app_id": a.app_id, "key": a.key, "secret": a.secret.as_str(),
                        "credential_generation": a.credential_generation,
                        "allowed_origins": ["*"], "ping_interval": 60, "activity_timeout": 30,
                        "max_message_size": 10000, "max_connections": null,
                        "accept_client_events_from": "members", "rate_limiting": null, "options": {},
                    })
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"schema_version": 1, "epoch": v.epoch, "revision": v.revision, "apps": apps}))
    })
    .await
}

/// What one websocket node last applied: its registry revision and Reverb's listener for Instances.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeRecord {
    pub node: String,
    pub epoch: String,
    pub revision: i64,
    /// The node's private address the listener binds.
    pub address: String,
    /// The Instance bridge's address the listener also binds, when the node has the bridge.
    pub bridge_address: Option<String>,
    /// The root certificate of the authority that signed the listener's certificate (public).
    #[serde(skip)]
    pub certificate: String,
    pub applied_at: DateTime<Utc>,
}

fn node_row(r: &AnyRow) -> Result<NodeRecord> {
    Ok(NodeRecord {
        node: r.try_get(0)?,
        epoch: r.try_get(1)?,
        revision: r.try_get(2)?,
        address: r.try_get(3)?,
        bridge_address: r.try_get(4)?,
        certificate: r.try_get(5)?,
        applied_at: time(r, 6)?,
    })
}

/// Records what a node applied. A lower revision of the same epoch than the one recorded changes nothing, so a slow
/// answer never moves the record back.
pub async fn record_node(r: &NodeRecord) -> Result<()> {
    sql("INSERT INTO websocket_nodes (node, epoch, revision, address, bridge_address, certificate, applied_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (node) DO UPDATE SET epoch = excluded.epoch, revision = excluded.revision,
           address = excluded.address, bridge_address = excluded.bridge_address,
           certificate = excluded.certificate, applied_at = excluded.applied_at
         WHERE excluded.epoch <> websocket_nodes.epoch OR excluded.revision >= websocket_nodes.revision")?
        .bind(&r.node)
        .bind(&r.epoch)
        .bind(r.revision)
        .bind(&r.address)
        .bind(r.bridge_address.as_deref())
        .bind(&r.certificate)
        .bind(ts(r.applied_at))
        .update()
        .await?;
    Ok(())
}

/// The record of every node whose websocket role is active, by node name.
pub async fn node_records() -> Result<Vec<NodeRecord>> {
    sql("SELECT w.node, w.epoch, w.revision, w.address, w.bridge_address, w.certificate, w.applied_at
         FROM websocket_nodes w JOIN node_roles r ON r.node = w.node AND r.role = 'websocket' AND r.status = 'active'
         ORDER BY w.node")?
        .select()
        .await?
        .iter()
        .map(node_row)
        .collect()
}

/// Whether a record confirms `revision` of the registry `epoch`.
fn confirms(r: &NodeRecord, epoch: &str, revision: i64) -> bool {
    r.epoch == epoch && r.revision >= revision
}

/// The nodes with an active websocket role whose record confirms the current epoch at `revision` or later: the nodes
/// that serve every app change up to `revision`. An Instance's app is reached only through one of these.
pub async fn confirmed(revision: i64) -> Result<Vec<NodeRecord>> {
    let v = version().await?;
    let active = role_holders().await?;
    Ok(node_records()
        .await?
        .into_iter()
        .filter(|r| active.contains(&r.node) && confirms(r, &v.epoch, revision))
        .collect())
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

/// Whether `node` holds a `websocket_nodes` record confirming the current registry epoch and
/// revision, regardless of its `node_roles` status (used by `node.converge` to decide whether a
/// `websocket` role — active or failed — needs `websocket.registry_apply`).
pub async fn node_confirms_current(node: &str) -> Result<bool> {
    let v = version().await?;
    Ok(node_record(node)
        .await?
        .is_some_and(|r| confirms(&r, &v.epoch, v.revision)))
}

/// What `node` last applied, whatever its role status.
pub async fn node_record(node: &str) -> Result<Option<NodeRecord>> {
    sql(
        "SELECT node, epoch, revision, address, bridge_address, certificate, applied_at
         FROM websocket_nodes WHERE node = ?1",
    )?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(node_row)
    .transpose()
}

/// The nodes with an active websocket role that still owe the current revision: no record, another epoch, or a lower
/// revision. Each takes the registry when it is online ([`crate::api::websockets::catch_up`]).
pub async fn owing() -> Result<Vec<String>> {
    let v = version().await?;
    let records = node_records().await?;
    Ok(role_holders()
        .await?
        .into_iter()
        .filter(|n| {
            !records
                .iter()
                .any(|r| &r.node == n && confirms(r, &v.epoch, v.revision))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_record_never_moves_back_within_an_epoch() {
        crate::db::insert_node("ws", "10.0.0.7", &[], Utc::now())
            .await
            .unwrap();
        crate::db::set_role("ws", "websocket", "active", Utc::now())
            .await
            .unwrap();
        let mut r = NodeRecord {
            node: "ws".into(),
            epoch: "e1".into(),
            revision: 5,
            address: "10.0.0.7".into(),
            bridge_address: Some("10.253.0.1".into()),
            certificate: "PEM".into(),
            applied_at: Utc::now(),
        };
        record_node(&r).await.unwrap();
        r.revision = 4;
        record_node(&r).await.unwrap();
        assert_eq!(node_records().await.unwrap()[0].revision, 5);
        r.revision = 6;
        record_node(&r).await.unwrap();
        assert_eq!(node_records().await.unwrap()[0].revision, 6);
        // A new epoch starts over.
        r.epoch = "e2".into();
        r.revision = 1;
        record_node(&r).await.unwrap();
        let got = node_records().await.unwrap();
        assert_eq!((got[0].epoch.as_str(), got[0].revision), ("e2", 1));
    }

    /// A node's record counts only while its websocket role is active, and goes with the role, so no Instance is
    /// pointed at a listener that was removed or moved away.
    #[laravel::test(app = crate::app::testing)]
    async fn a_node_record_goes_with_its_websocket_role() {
        for name in ["a", "b"] {
            crate::db::insert_node(name, "10.0.0.7", &[], Utc::now())
                .await
                .unwrap();
            crate::db::set_role(name, "websocket", "active", Utc::now())
                .await
                .unwrap();
            record_node(&NodeRecord {
                node: name.into(),
                epoch: "e1".into(),
                revision: 1,
                address: "10.0.0.7".into(),
                bridge_address: None,
                certificate: "PEM".into(),
                applied_at: Utc::now(),
            })
            .await
            .unwrap();
        }
        let nodes = async || -> Vec<String> {
            node_records()
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.node)
                .collect()
        };
        assert_eq!(nodes().await, ["a", "b"]);
        crate::db::set_role("b", "websocket", "removing", Utc::now())
            .await
            .unwrap();
        assert_eq!(nodes().await, ["a"]);
        crate::db::delete_role("a", "websocket").await.unwrap();
        assert!(nodes().await.is_empty());
        let left: i64 = sql("SELECT COUNT(*) FROM websocket_nodes WHERE node = 'a'")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left, 0);
        // The only websocket node gone, an attach finds no listener.
        assert!(
            crate::operations::attach::listener_for("x", &node_records().await.unwrap()).is_none()
        );
    }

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
        let snap = snapshot().await.unwrap();
        assert_eq!(snap["revision"], 2);
        assert_eq!(snap["apps"][0]["secret"], "sec1");
        assert_eq!(snap["apps"][0]["accept_client_events_from"], "members");
        assert!(
            !serde_json::to_string(&get("app").await.unwrap())
                .unwrap()
                .contains("sec1")
        );
        assert_eq!(delete("app").await.unwrap().unwrap().revision, 3);
        assert!(delete("app").await.unwrap().is_none());
        assert_eq!(snapshot().await.unwrap()["apps"], json!([]));
    }
}
