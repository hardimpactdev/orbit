//! WebSocket apps and the registry Reverb loads them from: one epoch and a revision that
//! every app change advances (Orbit's `websocket_registry` and `websocket_apps`).

use chrono::{DateTime, TimeDelta, Utc};
use laravel::db::AnyRow;

use super::{Encrypted, Result, encrypt, sql, time, ts};
use serde::Serialize;
use serde_json::{Value, json};

/// Orbit's limit on apps in one registry.
pub const APP_LIMIT: i64 = 10_000;

/// Seconds within which a Reverb runtime must have reported to count as serving the registry
/// (Orbit's `websocket_admission::RUNTIME_FRESH_SECONDS` and `ReadWebSocketApplyStatusAction`).
pub const RUNTIME_FRESH_SECONDS: i64 = 15;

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

/// Every websocket node's record, by node name.
pub async fn node_records() -> Result<Vec<NodeRecord>> {
    sql("SELECT node, epoch, revision, address, bridge_address, certificate, applied_at FROM websocket_nodes ORDER BY node")?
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

/// The nodes with an active websocket role that still owe the current revision: no node record
/// confirming `(epoch, revision)`, or a Reverb runtime report whose epoch or applied revision lags
/// behind the current registry. Each takes the registry when it is online
/// ([`crate::api::websockets::catch_up`]).
pub async fn owing() -> Result<Vec<String>> {
    let v = version().await?;
    let records = node_records().await?;
    let runtimes = runtime_records().await?;
    Ok(role_holders()
        .await?
        .into_iter()
        .filter(|n| {
            let record_ok = records
                .iter()
                .any(|r| &r.node == n && confirms(r, &v.epoch, v.revision));
            let runtime_behind = runtimes.iter().find(|r| &r.node == n).is_some_and(|rt| {
                rt.epoch.as_deref() != Some(v.epoch.as_str())
                    || rt.applied_revision.is_none_or(|rev| rev < v.revision)
            });
            !record_ok || runtime_behind
        })
        .collect())
}

/// The Reverb runtime state a websocket node last reported (Orbit's `websocket_runtimes`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RuntimeRecord {
    pub node: String,
    pub boot_id: Option<String>,
    pub epoch: Option<String>,
    pub applied_revision: Option<i64>,
    pub report_sequence: i64,
    pub state: Option<String>,
    pub error: Option<String>,
    pub app_count: Option<i64>,
    pub reported_at: Option<DateTime<Utc>>,
}

impl RuntimeRecord {
    /// Whether this runtime reported within [`RUNTIME_FRESH_SECONDS`] of `now`.
    pub fn is_fresh(&self, now: DateTime<Utc>) -> bool {
        self.reported_at
            .is_some_and(|at| now - at <= TimeDelta::seconds(RUNTIME_FRESH_SECONDS))
    }

    /// Whether this runtime is currently serving (fresh report and `state == "serving"`).
    pub fn is_serving(&self, now: DateTime<Utc>) -> bool {
        self.is_fresh(now) && self.state.as_deref() == Some("serving")
    }
}

fn runtime_row(r: &AnyRow) -> Result<RuntimeRecord> {
    let reported_at: Option<String> = r.try_get(8)?;
    let reported_at = reported_at
        .map(|s| {
            DateTime::parse_from_rfc3339(&s)
                .map(|t| t.with_timezone(&Utc))
                .map_err(|err| laravel::Error::msg(format!("parse reported_at {s}: {err}")))
        })
        .transpose()?;
    Ok(RuntimeRecord {
        node: r.try_get(0)?,
        boot_id: r.try_get(1)?,
        epoch: r.try_get(2)?,
        applied_revision: r.try_get(3)?,
        report_sequence: r.try_get(4)?,
        state: r.try_get(5)?,
        error: r.try_get(6)?,
        app_count: r.try_get(7)?,
        reported_at,
    })
}

/// Records a Reverb runtime report for a known node. Ignores unknown nodes and stale sequences or
/// regressed revisions within the same boot (ported from Orbit's `ReportWebSocketRuntimeAction`).
pub async fn record_runtime(r: &RuntimeRecord) -> Result<bool> {
    laravel::db::transaction(async |_| {
        let known = sql("SELECT 1 FROM nodes WHERE name = ?1")?
            .bind(&r.node)
            .scalar::<i64>()
            .await?
            .is_some();
        if !known {
            return Ok(false);
        }
        if let Some(existing) = runtime_for(&r.node).await?
            && existing.boot_id.is_some()
            && existing.boot_id == r.boot_id
        {
            if r.report_sequence < existing.report_sequence {
                return Ok(false);
            }
            if r.report_sequence == existing.report_sequence
                && existing.reported_at.is_some()
                && r.reported_at.is_none()
            {
                return Ok(false);
            }
            if existing.epoch.is_some()
                && existing.epoch == r.epoch
                && existing.applied_revision.is_some()
                && r.applied_revision
                    .is_some_and(|rev| rev < existing.applied_revision.unwrap_or(0))
            {
                return Ok(false);
            }
        }
        let reported_at = r.reported_at.map(ts);
        sql(
            "INSERT INTO websocket_runtimes
                (node, boot_id, epoch, applied_revision, report_sequence, state, error, app_count, reported_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (node) DO UPDATE SET
                boot_id = excluded.boot_id,
                epoch = excluded.epoch,
                applied_revision = excluded.applied_revision,
                report_sequence = excluded.report_sequence,
                state = excluded.state,
                error = excluded.error,
                app_count = excluded.app_count,
                reported_at = excluded.reported_at",
        )?
        .bind(&r.node)
        .bind(r.boot_id.as_deref())
        .bind(r.epoch.as_deref())
        .bind(r.applied_revision)
        .bind(r.report_sequence)
        .bind(r.state.as_deref())
        .bind(r.error.as_deref())
        .bind(r.app_count)
        .bind(reported_at.as_deref())
        .statement()
        .await?;
        Ok(true)
    })
    .await
}

/// One websocket node's Reverb runtime report.
pub async fn runtime_for(node: &str) -> Result<Option<RuntimeRecord>> {
    sql(
        "SELECT node, boot_id, epoch, applied_revision, report_sequence, state, error, app_count, reported_at
         FROM websocket_runtimes WHERE node = ?1",
    )?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(runtime_row)
    .transpose()
}

/// Every recorded Reverb runtime, by node name.
pub async fn runtime_records() -> Result<Vec<RuntimeRecord>> {
    sql(
        "SELECT node, boot_id, epoch, applied_revision, report_sequence, state, error, app_count, reported_at
         FROM websocket_runtimes ORDER BY node",
    )?
    .select()
    .await?
    .iter()
    .map(runtime_row)
    .collect()
}

/// Removes a node's websocket registry and runtime records when its `websocket` role is removed.
pub async fn delete_node_records(node: &str) -> Result<()> {
    sql("DELETE FROM websocket_runtimes WHERE node = ?1")?
        .bind(node)
        .delete()
        .await?;
    sql("DELETE FROM websocket_nodes WHERE node = ?1")?
        .bind(node)
        .delete()
        .await?;
    Ok(())
}

/// Inserts a fresh serving runtime report for tests.
#[cfg(test)]
pub async fn test_runtime(
    node: &str,
    epoch: &str,
    revision: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    let seq = runtime_for(node)
        .await?
        .map_or(1, |r| r.report_sequence + 1);
    record_runtime(&RuntimeRecord {
        node: node.into(),
        boot_id: Some("00000000-0000-4000-8000-000000000001".into()),
        epoch: Some(epoch.into()),
        applied_revision: Some(revision),
        report_sequence: seq,
        state: Some("serving".into()),
        error: None,
        app_count: Some(0),
        reported_at: Some(now),
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_record_never_moves_back_within_an_epoch() {
        crate::db::insert_node("ws", "10.0.0.7", &[], Utc::now())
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

    #[laravel::test(app = crate::app::testing)]
    async fn runtime_record_tracks_freshness_sequence_and_role_removal() {
        let now = Utc::now();
        crate::db::insert_node("ws", "10.0.0.7", &["websocket".into()], now)
            .await
            .unwrap();
        crate::db::set_role("ws", "websocket", "active", now)
            .await
            .unwrap();
        // Stale report (> 15 s) is not serving.
        assert!(
            record_runtime(&RuntimeRecord {
                node: "ws".into(),
                boot_id: Some("boot-1".into()),
                epoch: Some("e1".into()),
                applied_revision: Some(1),
                report_sequence: 2,
                state: Some("serving".into()),
                error: None,
                app_count: Some(0),
                reported_at: Some(now - TimeDelta::seconds(RUNTIME_FRESH_SECONDS + 1)),
            })
            .await
            .unwrap()
        );
        assert!(!runtime_for("ws").await.unwrap().unwrap().is_serving(now));
        // Lower sequence on the same boot is ignored.
        assert!(
            !record_runtime(&RuntimeRecord {
                node: "ws".into(),
                boot_id: Some("boot-1".into()),
                epoch: Some("e1".into()),
                applied_revision: Some(1),
                report_sequence: 1,
                state: Some("serving".into()),
                error: None,
                app_count: Some(0),
                reported_at: Some(now),
            })
            .await
            .unwrap()
        );
        // A "starting" boot resets and is not serving.
        assert!(
            record_runtime(&RuntimeRecord {
                node: "ws".into(),
                boot_id: Some("boot-2".into()),
                epoch: None,
                applied_revision: None,
                report_sequence: 0,
                state: Some("starting".into()),
                error: None,
                app_count: None,
                reported_at: None,
            })
            .await
            .unwrap()
        );
        assert!(!runtime_for("ws").await.unwrap().unwrap().is_serving(now));
        // A fresh "serving" report counts.
        assert!(
            record_runtime(&RuntimeRecord {
                node: "ws".into(),
                boot_id: Some("boot-2".into()),
                epoch: Some("e1".into()),
                applied_revision: Some(2),
                report_sequence: 1,
                state: Some("serving".into()),
                error: None,
                app_count: Some(1),
                reported_at: Some(now - TimeDelta::seconds(5)),
            })
            .await
            .unwrap()
        );
        assert!(runtime_for("ws").await.unwrap().unwrap().is_serving(now));
        // Removing the websocket role clears the runtime record.
        crate::db::delete_role("ws", "websocket").await.unwrap();
        assert!(runtime_for("ws").await.unwrap().is_none());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn owing_includes_a_node_whose_runtime_reports_an_older_revision() {
        let now = Utc::now();
        crate::db::insert_node("ws", "10.0.0.7", &[], now)
            .await
            .unwrap();
        crate::db::set_role("ws", "websocket", "active", now)
            .await
            .unwrap();
        let v = create("chat", "id1", "key1", "sec1", now)
            .await
            .unwrap()
            .unwrap();
        record_node(&NodeRecord {
            node: "ws".into(),
            epoch: v.epoch.clone(),
            revision: v.revision,
            address: "10.0.0.7".into(),
            bridge_address: None,
            certificate: "PEM".into(),
            applied_at: now,
        })
        .await
        .unwrap();
        assert!(owing().await.unwrap().is_empty());
        // Reverb restarts on an older revision or unregistered epoch: owing() catches it.
        test_runtime("ws", "unregistered", 1, now).await.unwrap();
        assert_eq!(owing().await.unwrap(), ["ws"]);
        test_runtime("ws", &v.epoch, v.revision, now).await.unwrap();
        assert!(owing().await.unwrap().is_empty());
    }
}
