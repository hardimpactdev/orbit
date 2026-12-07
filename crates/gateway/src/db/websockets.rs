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
        sql("INSERT INTO websocket_apps (name, app_id, key, secret, credential_generation, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)")?.bind(name).bind(app_id).bind(key).bind(&encrypt(secret.to_owned()).await?).bind(ts(now)).update().await?;
        let v = advance().await?;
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

async fn advance() -> Result<Version> {
    sql("UPDATE websocket_registry SET revision = revision + 1 WHERE id = 1")?
        .update()
        .await?;
    version().await
}

pub async fn get(name: &str) -> Result<Option<App>> {
    sql("SELECT id, name, app_id, key, secret, credential_generation, created_at FROM websocket_apps WHERE name = ?1")?.bind(name).select_one().await?.as_ref().map(row).transpose()
}

/// Apps by name, after `after`.
pub async fn list(after: Option<&str>, limit: usize) -> Result<Vec<App>> {
    sql("SELECT id, name, app_id, key, secret, credential_generation, created_at FROM websocket_apps WHERE ?1 IS NULL OR name > ?1 ORDER BY name LIMIT ?2")?.bind(after).bind(limit as i64).select().await?.iter().map(row).collect()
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
        "SELECT a.id, a.name, a.app_id, a.key, a.secret, a.credential_generation, a.created_at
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

        let apps = sql("SELECT id, name, app_id, key, secret, credential_generation, created_at FROM websocket_apps ORDER BY app_id")?.select().await?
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
