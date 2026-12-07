//! SQLite state (WAL mode) and the queries the Gateway runs, on laravel-rust's default
//! connection. Every function joins the caller's `laravel::db::transaction` when there is one.

use chrono::{DateTime, Utc};
use laravel::crypt::Encryptable;
pub use laravel::crypt::Encrypted;
use laravel::db::{AnyQuery, AnyRow};
use serde::Serialize;
use uuid::Uuid;

pub mod activities;
pub mod caddy;
pub mod conn;
pub mod databases;
pub mod deployments;
pub mod extensions;
pub mod firewall;
pub mod github;
pub mod instances;
pub mod node_settings;
pub mod processes;
pub mod projects;
pub mod routes;
pub mod schedules;
pub mod secrets;
pub mod steps;
pub mod tools;
pub mod websockets;

pub type Result<T> = laravel::Result<T>;

/// A query with SQLite's own `?N` placeholders on the default connection.
pub(crate) fn sql(sql: &'static str) -> Result<AnyQuery<'static>> {
    Ok(laravel::db::default_connection()?.query(sql))
}

/// Timestamps are stored as text in one format (rusqlite's), so they sort and compare as text.
pub(crate) fn ts(t: DateTime<Utc>) -> String {
    t.format("%F %T%.f%:z").to_string()
}

pub(crate) fn time(r: &AnyRow, i: usize) -> Result<DateTime<Utc>> {
    parse_time(&r.try_get::<String>(i)?)
}

pub(crate) fn opt_time(r: &AnyRow, i: usize) -> Result<Option<DateTime<Utc>>> {
    r.try_get::<Option<String>>(i)?
        .map(|s| parse_time(&s))
        .transpose()
}

fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_str(s, "%F %T%.f%:z")
        .or_else(|_| DateTime::parse_from_rfc3339(s))
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| laravel::Error::msg(format!("stored timestamp {s:?}: {e}")))
}

/// A JSON text column.
pub(crate) fn json<T: serde::de::DeserializeOwned>(r: &AnyRow, i: usize) -> Result<T> {
    serde_json::from_str(&r.try_get::<String>(i)?)
        .map_err(|e| laravel::Error::msg(format!("stored JSON in column {i}: {e}")))
}

/// Encrypts a secret with `APP_KEY` the way an [`Encrypted`] column stores it.
pub async fn encrypt<T: Encryptable>(plain: T) -> Result<Encrypted<T>> {
    laravel::model::FillValue::<Encrypted<T>>::fill(plain).await
}

/// An encrypted JSON object column, such as a Process spec with its environment values.
pub(crate) fn secret_map(
    r: &AnyRow,
    i: usize,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    match r.try_get::<Encrypted<serde_json::Value>>(i)?.into_inner() {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(laravel::Error::msg(format!(
            "column {i} holds no JSON object"
        ))),
    }
}

pub async fn ping() -> Result<()> {
    sql("SELECT 1")?.scalar::<i64>().await?;
    Ok(())
}

// ---- nodes ----

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    pub name: String,
    pub host: String,
    pub version: Option<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub roles: Vec<Role>,
    /// The public half of the nkey node add issued the node.
    pub nats_key: Option<String>,
    /// The public seal key the node's first heartbeat reported.
    pub seal_key: Option<String>,
    /// `linux`, or `macos` or `ipados` for an operator device.
    pub platform: String,
    /// The node's WireGuard public key (canonical base64 of 32 bytes), unique across nodes.
    pub wireguard_public_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Role {
    pub role: String,
    /// `pending` (being added), `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
}

/// Records a new node with its roles as `pending` and its agent Tool. Returns false when the name is taken.
pub async fn insert_node(
    name: &str,
    host: &str,
    roles: &[String],
    now: DateTime<Utc>,
) -> Result<bool> {
    let now = ts(now);
    laravel::db::transaction(async |_| {
        let added = sql(
            "INSERT INTO nodes (name, host, created_at) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
        )?
        .bind(name)
        .bind(host)
        .bind(&now)
        .update()
        .await?;
        if added == 0 {
            return Ok(false);
        }
        for role in roles {
            sql("INSERT INTO node_roles (node, role, status, created_at) VALUES (?1, ?2, 'pending', ?3)")?
                .bind(name)
                .bind(role)
                .bind(&now)
                .insert()
                .await?;
        }
        // Every node has the agent Tool.
        sql("INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
             VALUES (?1, 'agent', 'orbit-agent', 'installed', 1, ?2, ?2)")?
        .bind(name)
        .bind(&now)
        .insert()
        .await?;
        Ok(true)
    })
    .await
}

/// Stores a heartbeat for a known node. Returns false when the Gateway does not know the node.
pub async fn record_heartbeat(name: &str, version: &str, seen: DateTime<Utc>) -> Result<bool> {
    let n = sql("UPDATE nodes SET version = ?2, last_seen = ?3 WHERE name = ?1")?
        .bind(name)
        .bind(version)
        .bind(ts(seen))
        .update()
        .await?;
    Ok(n > 0)
}

fn node_row(r: &AnyRow) -> Result<Node> {
    Ok(Node {
        name: r.try_get(0)?,
        host: r.try_get(1)?,
        version: r.try_get(2)?,
        last_seen: opt_time(r, 3)?,
        created_at: time(r, 4)?,
        roles: Vec::new(),
        nats_key: r.try_get(5)?,
        seal_key: r.try_get(6)?,
        platform: r.try_get(7)?,
        wireguard_public_key: r.try_get(8)?,
    })
}

pub async fn get_node(name: &str) -> Result<Option<Node>> {
    let row = sql("SELECT name, host, version, last_seen, created_at, nats_key, seal_key, platform, wireguard_public_key FROM nodes WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?;
    match row {
        Some(r) => {
            let mut n = node_row(&r)?;
            n.roles = list_roles(name).await?;
            Ok(Some(n))
        }
        None => Ok(None),
    }
}

/// Nodes ordered by name, starting after `after`.
pub async fn list_nodes(after: Option<&str>, limit: usize) -> Result<Vec<Node>> {
    let rows = sql(
        "SELECT name, host, version, last_seen, created_at, nats_key, seal_key, platform, wireguard_public_key FROM nodes
         WHERE ?1 IS NULL OR name > ?1 ORDER BY name LIMIT ?2",
    )?
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?;
    let mut nodes = rows.iter().map(node_row).collect::<Result<Vec<_>>>()?;
    for n in &mut nodes {
        n.roles = list_roles(&n.name).await?;
    }
    Ok(nodes)
}

/// (total, seen since `online_since`).
pub async fn node_counts(online_since: DateTime<Utc>) -> Result<(i64, i64)> {
    let r = sql("SELECT COUNT(*), COUNT(*) FILTER (WHERE last_seen >= ?1) FROM nodes")?
        .bind(ts(online_since))
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg("COUNT returned no row"))?;
    Ok((r.try_get(0)?, r.try_get(1)?))
}

/// Deletes a node and (by cascade) its roles.
pub async fn delete_node(name: &str) -> Result<bool> {
    Ok(sql("DELETE FROM nodes WHERE name = ?1")?
        .bind(name)
        .delete()
        .await?
        > 0)
}

/// Gives the node a new NATS key (the public half of the nkey just issued) and forgets its seal
/// key, so its next heartbeat records the key its agent holds now. Returns false for an unknown
/// node.
pub async fn set_nats_key(name: &str, nats_key: &str) -> Result<bool> {
    let n = sql("UPDATE nodes SET nats_key = ?2, seal_key = NULL WHERE name = ?1")?
        .bind(name)
        .bind(nats_key)
        .update()
        .await?;
    Ok(n > 0)
}

/// The node the Gateway issued `nats_key` to.
pub async fn node_by_nats_key(nats_key: &str) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE nats_key = ?1")?
        .bind(nats_key)
        .scalar::<String>()
        .await
}

/// What [`record_seal_key`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum SealKeyRecord {
    /// The node had none; this one is its key now.
    Recorded,
    /// The node already has this key.
    Same,
    /// The node has another key, which stays.
    Different,
    /// No such node.
    Unknown,
}

/// Records the node's seal key once: the first heartbeat after node add (or after new credentials)
/// sets it, and a later heartbeat never changes it.
pub async fn record_seal_key(name: &str, seal_key: &str) -> Result<SealKeyRecord> {
    let set = sql("UPDATE nodes SET seal_key = ?2 WHERE name = ?1 AND seal_key IS NULL")?
        .bind(name)
        .bind(seal_key)
        .update()
        .await?;
    if set > 0 {
        return Ok(SealKeyRecord::Recorded);
    }
    Ok(match node_seal_key(name).await? {
        Some(Some(key)) if key == seal_key => SealKeyRecord::Same,
        Some(_) => SealKeyRecord::Different,
        None => SealKeyRecord::Unknown,
    })
}

/// The node's seal key: None for an unknown node, Some(None) before its first heartbeat.
pub async fn node_seal_key(name: &str) -> Result<Option<Option<String>>> {
    let row = sql("SELECT seal_key FROM nodes WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?;
    row.map(|r| r.try_get::<Option<String>>(0)).transpose()
}

/// What a node's heartbeat stores, for tests: its seal key (once) and its last contact.
#[cfg(test)]
pub async fn test_heartbeat(name: &str, seen: DateTime<Utc>) -> Result<bool> {
    record_seal_key(name, &orbit_proto::seal::SealKey::generate().public()).await?;
    record_heartbeat(name, "0.1.0", seen).await
}

// ---- roles ----

fn role_row(r: &AnyRow) -> Result<Role> {
    Ok(Role {
        role: r.try_get(0)?,
        status: r.try_get(1)?,
        created_at: time(r, 2)?,
    })
}

pub async fn list_roles(node: &str) -> Result<Vec<Role>> {
    sql("SELECT role, status, created_at FROM node_roles WHERE node = ?1 ORDER BY role")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(role_row)
        .collect()
}

pub async fn get_role(node: &str, role: &str) -> Result<Option<Role>> {
    sql("SELECT role, status, created_at FROM node_roles WHERE node = ?1 AND role = ?2")?
        .bind(node)
        .bind(role)
        .select_one()
        .await?
        .as_ref()
        .map(role_row)
        .transpose()
}

/// Inserts the role or updates its status. A no-op when the node is gone.
pub async fn set_role(node: &str, role: &str, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO node_roles (node, role, status, created_at)
         SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM nodes WHERE name = ?1)
         ON CONFLICT (node, role) DO UPDATE SET status = excluded.status")?
    .bind(node)
    .bind(role)
    .bind(status)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Marks every `pending` role of `node` as `failed`.
pub async fn fail_pending_roles(node: &str) -> Result<()> {
    sql("UPDATE node_roles SET status = 'failed' WHERE node = ?1 AND status = 'pending'")?
        .bind(node)
        .statement()
        .await?;
    Ok(())
}

pub async fn delete_role(node: &str, role: &str) -> Result<()> {
    sql("DELETE FROM node_roles WHERE node = ?1 AND role = ?2")?
        .bind(node)
        .bind(role)
        .delete()
        .await?;
    Ok(())
}

// ---- operations ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    /// Whether the Operation has not reached a terminal state yet.
    pub fn is_open(self) -> bool {
        matches!(self, Status::Queued | Status::Running)
    }

    /// The state a phase still `running` takes when the Operation ends with this status: `done` when it succeeded, and
    /// `interrupted` when it failed or was cancelled, as the phase that failed reported `failed` itself. None while open.
    pub fn settled_phase(self) -> Option<&'static str> {
        match self {
            Status::Queued | Status::Running => None,
            Status::Succeeded => Some("done"),
            Status::Failed | Status::Cancelled => Some("interrupted"),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Status::Queued),
            "running" => Some(Status::Running),
            "succeeded" => Some(Status::Succeeded),
            "failed" => Some(Status::Failed),
            "cancelled" => Some(Status::Cancelled),
            _ => None,
        }
    }
}

/// Result of claiming a queued (or resumed running) Operation before its job touches any node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The Operation is now `running` and owned by this job.
    Claimed,
    /// The Operation was superseded/cancelled (or already ended) before the job claimed it.
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub struct Operation {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub input: serde_json::Value,
    pub status: Status,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

pub async fn insert_operation(op: &Operation) -> Result<()> {
    sql(
        "INSERT INTO operations (id, node, kind, params, status, result, error, created_at, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .bind(op.id.to_string())
    .bind(&op.node)
    .bind(&op.kind)
    .bind(op.input.to_string())
    .bind(op.status.as_str())
    .bind(op.result.as_ref().map(|v| v.to_string()))
    .bind(&op.error)
    .bind(ts(op.created_at))
    .bind(op.finished_at.map(ts))
    .insert()
    .await?;
    Ok(())
}

/// Records an Operation's outcome and forgets its secret ([`put_operation_secret`]) and plan ([`put_operation_plan`]).
/// Returns `false` if the Operation was already terminal (e.g. superseded and cancelled while queued).
pub async fn finish_operation(op: &Operation) -> Result<bool> {
    laravel::db::transaction(async |_| {
        let updated = sql(
            "UPDATE operations SET status = ?2, result = ?3, error = ?4, finished_at = ?5
             WHERE id = ?1 AND status IN ('queued', 'running')",
        )?
        .bind(op.id.to_string())
        .bind(op.status.as_str())
        .bind(op.result.as_ref().map(|v| v.to_string()))
        .bind(&op.error)
        .bind(op.finished_at.map(ts))
        .update()
        .await?;
        if updated == 0 {
            return Ok(false);
        }
        // A finished Operation has no running phase: a phase that never reported its end takes the Operation's outcome.
        if let Some(settled) = op.status.settled_phase() {
            sql("UPDATE operation_progress SET state = ?2, updated_at = ?3 WHERE operation_id = ?1 AND state = 'running'")?
                .bind(op.id.to_string())
                .bind(settled)
                .bind(ts(op.finished_at.unwrap_or_else(Utc::now)))
                .update()
                .await?;
        }
        for forget in [
            "DELETE FROM operation_secrets WHERE operation = ?1",
            "DELETE FROM operation_plans WHERE operation = ?1",
        ] {
            sql(forget)?.bind(op.id.to_string()).delete().await?;
        }
        Ok(true)
    })
    .await
}

/// Atomically moves a `queued` Operation to `running` when its job starts, or accepts an already `running` Operation
/// on Gateway resume. Returns [`Claim::Cancelled`] if a rollback superseded it before it started.
pub async fn claim_operation(id: Uuid) -> Result<Claim> {
    let updated =
        sql("UPDATE operations SET status = 'running' WHERE id = ?1 AND status = 'queued'")?
            .bind(id.to_string())
            .update()
            .await?;
    if updated > 0 {
        return Ok(Claim::Claimed);
    }
    let current = sql("SELECT status FROM operations WHERE id = ?1")?
        .bind(id.to_string())
        .scalar::<String>()
        .await?;
    Ok(if current.as_deref() == Some(Status::Running.as_str()) {
        Claim::Claimed
    } else {
        Claim::Cancelled
    })
}

/// Marks a `queued` Operation `cancelled` with `operation.superseded` when a rollback takes over the Instance.
/// Returns `true` if the Operation was still `queued` and got superseded.
pub async fn cancel_superseded_operation(
    id: Uuid,
    superseded_by: Uuid,
    now: DateTime<Utc>,
) -> Result<bool> {
    let result = serde_json::json!({
        "superseded_by": superseded_by,
        "cancel_requested": true,
    })
    .to_string();
    let error = format!("operation.superseded: superseded by rollback {superseded_by}");
    let updated = sql(
        "UPDATE operations SET status = 'cancelled', result = ?2, error = ?3, finished_at = ?4
         WHERE id = ?1 AND status = 'queued'",
    )?
    .bind(id.to_string())
    .bind(result)
    .bind(error)
    .bind(ts(now))
    .update()
    .await?;
    if updated > 0 {
        for forget in [
            "DELETE FROM operation_secrets WHERE operation = ?1",
            "DELETE FROM operation_plans WHERE operation = ?1",
        ] {
            sql(forget)?.bind(id.to_string()).delete().await?;
        }
    }
    Ok(updated > 0)
}

/// Keeps, encrypted, the secret a running Operation needs and no record holds (Orbit's execution intent). It goes when
/// the Operation finishes.
pub async fn put_operation_secret(operation: Uuid, payload: &serde_json::Value) -> Result<()> {
    sql(
        "INSERT INTO operation_secrets (operation, payload) VALUES (?1, ?2)
         ON CONFLICT (operation) DO UPDATE SET payload = excluded.payload",
    )?
    .bind(operation.to_string())
    .bind(&encrypt(payload.clone()).await?)
    .insert()
    .await?;
    Ok(())
}

/// The secret [`put_operation_secret`] kept for a running Operation.
pub async fn operation_secret(operation: Uuid) -> Result<Option<serde_json::Value>> {
    sql("SELECT payload FROM operation_secrets WHERE operation = ?1")?
        .bind(operation.to_string())
        .select_one()
        .await?
        .map(|r| {
            r.try_get::<Encrypted<serde_json::Value>>(0)
                .map(Encrypted::into_inner)
        })
        .transpose()
}

/// Keeps what a running Operation decided before its first order from state only Gateway memory holds (a converge's
/// plan), so a resumed job sends the same work. It goes when the Operation finishes.
pub async fn put_operation_plan(operation: Uuid, plan: &serde_json::Value) -> Result<()> {
    sql(
        "INSERT INTO operation_plans (operation, plan) VALUES (?1, ?2)
         ON CONFLICT (operation) DO UPDATE SET plan = excluded.plan",
    )?
    .bind(operation.to_string())
    .bind(plan.to_string())
    .insert()
    .await?;
    Ok(())
}

/// The plan [`put_operation_plan`] kept for a running Operation.
pub async fn operation_plan(operation: Uuid) -> Result<Option<serde_json::Value>> {
    sql("SELECT plan FROM operation_plans WHERE operation = ?1")?
        .bind(operation.to_string())
        .select_one()
        .await?
        .map(|r| {
            let text: String = r.try_get(0)?;
            serde_json::from_str(&text)
                .map_err(|e| laravel::Error::msg(format!("stored operation plan: {e}")))
        })
        .transpose()
}

/// Returns (rowid, operation); the rowid orders operations and backs list cursors.
fn operation_row(r: &AnyRow) -> Result<(i64, Operation)> {
    let json = |s: String| serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s));
    let id: String = r.try_get(1)?;
    Ok((
        r.try_get(0)?,
        Operation {
            id: id.parse().unwrap_or_default(),
            node: r.try_get(2)?,
            kind: r.try_get(3)?,
            input: json(r.try_get(4)?),
            status: Status::parse(&r.try_get::<String>(5)?).unwrap_or(Status::Failed),
            result: r.try_get::<Option<String>>(6)?.map(json),
            error: r.try_get(7)?,
            created_at: time(r, 8)?,
            finished_at: opt_time(r, 9)?,
        },
    ))
}

pub async fn get_operation(id: Uuid) -> Result<Option<Operation>> {
    sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at
         FROM operations WHERE id = ?1",
    )?
    .bind(id.to_string())
    .select_one()
    .await?
    .as_ref()
    .map(|r| operation_row(r).map(|(_, op)| op))
    .transpose()
}

#[derive(Debug, Default)]
pub struct OperationFilter<'a> {
    pub node: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub status: Option<Status>,
    /// Only operations older than this rowid (the list cursor).
    pub before: Option<i64>,
}

/// One row of the Operation list: the record without its input and result, which can be large (a `database.read`
/// result, a converge log), so a page stays within client reply limits. [`get_operation`] reads the whole record.
#[derive(Debug, Clone, Serialize)]
pub struct OperationSummary {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub status: Status,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Newest first, without input and result (see [`OperationSummary`]); the rowid backs list cursors.
pub async fn list_operations(
    f: &OperationFilter<'_>,
    limit: usize,
) -> Result<Vec<(i64, OperationSummary)>> {
    sql(
        "SELECT rowid, id, node, kind, status, error, created_at, finished_at
         FROM operations
         WHERE (?1 IS NULL OR node = ?1) AND (?2 IS NULL OR kind = ?2)
           AND (?3 IS NULL OR status = ?3) AND (?4 IS NULL OR rowid < ?4)
         ORDER BY rowid DESC LIMIT ?5",
    )?
    .bind(f.node)
    .bind(f.kind)
    .bind(f.status.map(Status::as_str))
    .bind(f.before)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(|r| {
        let id: String = r.try_get(1)?;
        Ok((
            r.try_get(0)?,
            OperationSummary {
                id: id.parse().unwrap_or_default(),
                node: r.try_get(2)?,
                kind: r.try_get(3)?,
                status: Status::parse(&r.try_get::<String>(4)?).unwrap_or(Status::Failed),
                error: r.try_get(5)?,
                created_at: time(r, 6)?,
                finished_at: opt_time(r, 7)?,
            },
        ))
    })
    .collect()
}

/// Every open (`queued` or `running`) Operation, whole, newest first: a resume rebuilds each job from its input.
pub async fn running_operations() -> Result<Vec<Operation>> {
    sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at
         FROM operations WHERE status IN ('queued', 'running') ORDER BY rowid DESC",
    )?
    .select()
    .await?
    .iter()
    .map(|r| operation_row(r).map(|(_, op)| op))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::app::testing)]
    async fn heartbeat_only_updates_known_nodes() {
        assert!(
            !record_heartbeat("ghost", "0.1.0", Utc::now())
                .await
                .unwrap()
        );
        assert!(get_node("ghost").await.unwrap().is_none());
        assert!(
            insert_node("a", "h", &["database".into()], Utc::now())
                .await
                .unwrap()
        );
        assert!(!insert_node("a", "h", &[], Utc::now()).await.unwrap());
        assert!(record_heartbeat("a", "0.1.0", Utc::now()).await.unwrap());
        let n = get_node("a").await.unwrap().unwrap();
        assert!(n.last_seen.is_some());
        assert_eq!(n.roles[0].status, "pending");
        assert!(delete_node("a").await.unwrap());
        assert!(list_roles("a").await.unwrap().is_empty());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn timestamps_keep_their_stored_text() {
        let at = DateTime::parse_from_rfc3339("2026-12-07T11:45:01.375724Z")
            .unwrap()
            .with_timezone(&Utc);
        insert_node("a", "h", &[], at).await.unwrap();
        let stored: String = sql("SELECT created_at FROM nodes WHERE name = 'a'")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored, "2026-12-07 11:45:01.375724+00:00");
        assert_eq!(get_node("a").await.unwrap().unwrap().created_at, at);
    }
}
