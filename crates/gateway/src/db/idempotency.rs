//! Stored `Idempotency-Key` receipts: `(caller, scope, key)` -> Operation id and request fingerprint.
//!
//! Ported from Orbit's `operations.idempotency_key`, `idempotency_fingerprint`, and
//! `idempotency_secret_verifier` (ADR 0229). Keyed Operations are never pruned, so stored keys never
//! expire and survive Gateway restarts.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde_json::Value;
use uuid::Uuid;

use super::{Encrypted, Result, encrypt, sql, time, ts};

/// A pending receipt for a synchronous Cluster command.
#[derive(Clone)]
pub struct ClusterKey {
    pub caller: String,
    pub scope: &'static str,
    pub key: String,
    pub fingerprint: String,
}

impl ClusterKey {
    pub async fn find(&self) -> Result<Option<(String, Value)>> {
        sql("SELECT fingerprint, response FROM cluster_idempotency_keys
             WHERE caller = ?1 AND scope = ?2 AND key = ?3")?
        .bind(&self.caller)
        .bind(self.scope)
        .bind(&self.key)
        .select_one()
        .await?
        .map(|r| Ok((r.try_get(0)?, super::json(&r, 1)?)))
        .transpose()
    }

    /// Called within the transaction that produced the response.
    pub async fn save(&self, response: &Value) -> Result<()> {
        sql(
            "INSERT INTO cluster_idempotency_keys (caller, scope, key, fingerprint, response)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .bind(&self.caller)
        .bind(self.scope)
        .bind(&self.key)
        .bind(&self.fingerprint)
        .bind(response.to_string())
        .statement()
        .await?;
        Ok(())
    }
}

/// One recorded `Idempotency-Key` receipt for an admitted Operation.
#[derive(Clone)]
pub struct Record {
    pub caller: String,
    pub scope: String,
    pub key: String,
    pub fingerprint: String,
    /// Encrypted full-body fingerprint for endpoints that accept secret fields; never exposed.
    pub secret_verifier: Option<Encrypted<String>>,
    pub operation_id: Uuid,
    pub created_at: DateTime<Utc>,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("caller", &self.caller)
            .field("scope", &self.scope)
            .field("key", &self.key)
            .field("fingerprint", &self.fingerprint)
            .field("has_secret_verifier", &self.secret_verifier.is_some())
            .field("operation_id", &self.operation_id)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Parameters for inserting a new idempotency receipt.
#[derive(Debug, Clone, Copy)]
pub struct NewRecord<'a> {
    pub caller: &'a str,
    pub scope: &'a str,
    pub key: &'a str,
    pub fingerprint: &'a str,
    pub secret_verifier: Option<&'a str>,
    pub operation_id: Uuid,
}

fn row(r: &AnyRow) -> Result<Record> {
    let op_id: String = r.try_get(5)?;
    let operation_id = op_id
        .parse()
        .map_err(|e| laravel::Error::msg(format!("stored operation id {op_id:?}: {e}")))?;
    Ok(Record {
        caller: r.try_get(0)?,
        scope: r.try_get(1)?,
        key: r.try_get(2)?,
        fingerprint: r.try_get(3)?,
        secret_verifier: r.try_get::<Option<Encrypted<String>>>(4)?,
        operation_id,
        created_at: time(r, 6)?,
    })
}

/// Looks up a stored receipt for `(caller, scope, key)`.
pub async fn find(caller: &str, scope: &str, key: &str) -> Result<Option<Record>> {
    sql(
        "SELECT caller, scope, key, fingerprint, secret_verifier, operation_id, created_at
         FROM operation_idempotency_keys
         WHERE caller = ?1 AND scope = ?2 AND key = ?3",
    )?
    .bind(caller)
    .bind(scope)
    .bind(key)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Whether `caller` already used `key` for another WebSocket registry operation (`websocket.*`).
pub async fn has_other_websocket_key(
    caller: &str,
    key: &str,
    excluding_scope: &str,
) -> Result<bool> {
    let found: Option<i64> = sql("SELECT 1 FROM operation_idempotency_keys
         WHERE caller = ?1 AND key = ?2 AND scope LIKE 'websocket.%' AND scope != ?3
         LIMIT 1")?
    .bind(caller)
    .bind(key)
    .bind(excluding_scope)
    .scalar()
    .await?;
    Ok(found.is_some())
}

/// Records an `Idempotency-Key` receipt. Returns `false` when `(caller, scope, key)` already exists.
pub async fn insert(new: &NewRecord<'_>, now: DateTime<Utc>) -> Result<bool> {
    let verifier = match new.secret_verifier {
        Some(v) => Some(encrypt(v.to_owned()).await?),
        None => None,
    };
    let added = sql("INSERT INTO operation_idempotency_keys
            (caller, scope, key, fingerprint, secret_verifier, operation_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (caller, scope, key) DO NOTHING")?
    .bind(new.caller)
    .bind(new.scope)
    .bind(new.key)
    .bind(new.fingerprint)
    .bind(&verifier)
    .bind(new.operation_id.to_string())
    .bind(ts(now))
    .update()
    .await?;
    Ok(added > 0)
}
