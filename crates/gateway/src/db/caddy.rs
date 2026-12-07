//! Adopted Caddy servers: what the node's own Caddy served when Orbit took it over, the sites Orbit publishes to it
//! since, and the backup each adoption made.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::Serialize;
use serde_json::Value;

use super::{Result, opt_time, sql, time, ts};

/// Where an adoption is.
pub mod status {
    /// Orbit publishes the node's sites; the backup restores the Caddyfile as it was.
    pub const ADOPTED: &str = "adopted";
    /// The backup is back in place; the node's Caddy serves its own Caddyfile again.
    pub const RESTORED: &str = "restored";
    /// The node took the sites over from a relocated ingress; it has no backup of its own.
    pub const RELOCATED: &str = "relocated";
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Adoption {
    pub node: String,
    pub status: String,
    pub unit: String,
    pub caddyfile: String,
    /// The SHA-256 of the Caddyfile Orbit last published (or restored).
    pub sha256: String,
    /// The backup of the adoption in effect.
    pub backup: Option<String>,
    pub storage: String,
    pub https_port: i64,
    /// The Caddyfile's global options, snippets and imports, kept as they were.
    pub preamble: String,
    /// `[{"name", "file", "addresses", "hosts", "upstreams", "text"}]`, as the node serves them.
    pub sites: Value,
    /// `[{"domain", "authority", "issuer", "not_after", "sha256"}]` in the node's storage at adoption.
    pub certificates: Value,
    pub error_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Backup {
    pub id: i64,
    pub node: String,
    pub backup: String,
    /// The folder on the node.
    pub path: String,
    pub caddyfile: String,
    /// The SHA-256 of the backed-up Caddyfile.
    pub sha256: String,
    pub created_at: DateTime<Utc>,
    pub restored_at: Option<DateTime<Utc>>,
}

fn json(r: &AnyRow, i: usize) -> Result<Value> {
    let text: String = r.try_get(i)?;
    serde_json::from_str(&text).map_err(|e| laravel::Error::msg(e.to_string()))
}

fn row(r: &AnyRow) -> Result<Adoption> {
    Ok(Adoption {
        node: r.try_get(0)?,
        status: r.try_get(1)?,
        unit: r.try_get(2)?,
        caddyfile: r.try_get(3)?,
        sha256: r.try_get(4)?,
        backup: r.try_get(5)?,
        storage: r.try_get(6)?,
        https_port: r.try_get(7)?,
        preamble: r.try_get(8)?,
        sites: json(r, 9)?,
        certificates: json(r, 10)?,
        error_code: r.try_get(11)?,
        created_at: time(r, 12)?,
        updated_at: time(r, 13)?,
    })
}

pub async fn get(node: &str) -> Result<Option<Adoption>> {
    sql(
        "SELECT node, status, unit, caddyfile, sha256, backup, storage, https_port, preamble, sites, certificates,
                error_code, created_at, updated_at
         FROM caddy_adoptions WHERE node = ?1",
    )?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Records an adoption from the agent's `caddy.adopt` answer, with the preamble `caddy.adopt_inspect` read.
pub async fn record_adopted(
    node: &str,
    answer: &Value,
    inspected: &Value,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    sql(
        "INSERT INTO caddy_adoptions (node, status, unit, caddyfile, sha256, backup, storage, https_port, preamble, sites,
                certificates, error_code, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?12)
         ON CONFLICT (node) DO UPDATE SET status = ?2, unit = ?3, caddyfile = ?4, sha256 = ?5, backup = ?6, storage = ?7,
                https_port = ?8, preamble = ?9, sites = ?10, certificates = ?11, error_code = NULL, updated_at = ?12",
    )?
    .bind(node)
    .bind(status::ADOPTED)
    .bind(answer["unit"].as_str().unwrap_or_default())
    .bind(answer["caddyfile"].as_str().unwrap_or_default())
    .bind(answer["sha256"].as_str().unwrap_or_default())
    .bind(answer["backup"].as_str())
    .bind(inspected["storage"].as_str().unwrap_or_default())
    .bind(inspected["https_port"].as_i64().unwrap_or(443))
    .bind(inspected["preamble"].as_str().unwrap_or_default())
    .bind(answer["sites"].to_string())
    .bind(answer["certificates"].to_string())
    .bind(&now)
    .statement()
    .await?;
    sql(
        "INSERT INTO caddy_backups (node, backup, path, caddyfile, sha256, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (node, backup) DO NOTHING",
    )?
    .bind(node)
    .bind(answer["backup"].as_str().unwrap_or_default())
    .bind(answer["backup_path"].as_str().unwrap_or_default())
    .bind(answer["caddyfile"].as_str().unwrap_or_default())
    .bind(inspected["sha256"].as_str().unwrap_or_default())
    .bind(&now)
    .statement()
    .await?;
    Ok(())
}

/// The node serves the relocated sites from the stored plan, after `node:role:relocate ... ingress`.
pub async fn record_relocated_sites(
    node: &str,
    https_port: i64,
    preamble: &str,
    sites: &Value,
    now: DateTime<Utc>,
) -> Result<()> {
    sql(
        "INSERT INTO caddy_adoptions (node, status, unit, caddyfile, sha256, backup, storage, https_port, preamble, sites,
                certificates, error_code, created_at, updated_at)
         VALUES (?1, ?2, '', '', '', NULL, '', ?3, ?4, ?5, '[]', NULL, ?6, ?6)
         ON CONFLICT (node) DO UPDATE SET status = ?2, https_port = ?3, preamble = ?4, sites = ?5, error_code = NULL,
                updated_at = ?6",
    )?
    .bind(node)
    .bind(status::RELOCATED)
    .bind(https_port)
    .bind(preamble)
    .bind(sites.to_string())
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// The sites Orbit now publishes to the adopted Caddy.
pub async fn set_sites(node: &str, sites: &Value, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE caddy_adoptions SET sites = ?2, updated_at = ?3 WHERE node = ?1")?
        .bind(node)
        .bind(sites.to_string())
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// The backup is back: the adoption ends.
pub async fn record_restored(
    node: &str,
    backup: &str,
    sha256: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    sql("UPDATE caddy_adoptions SET status = ?2, sha256 = ?3, error_code = NULL, updated_at = ?4 WHERE node = ?1")?
        .bind(node)
        .bind(status::RESTORED)
        .bind(sha256)
        .bind(&now)
        .statement()
        .await?;
    sql("UPDATE caddy_backups SET restored_at = ?3 WHERE node = ?1 AND backup = ?2")?
        .bind(node)
        .bind(backup)
        .bind(&now)
        .statement()
        .await?;
    Ok(())
}

/// The node's backups, newest first.
pub async fn backups(node: &str) -> Result<Vec<Backup>> {
    sql(
        "SELECT id, node, backup, path, caddyfile, sha256, created_at, restored_at
         FROM caddy_backups WHERE node = ?1 ORDER BY id DESC",
    )?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Backup {
            id: r.try_get(0)?,
            node: r.try_get(1)?,
            backup: r.try_get(2)?,
            path: r.try_get(3)?,
            caddyfile: r.try_get(4)?,
            sha256: r.try_get(5)?,
            created_at: time(r, 6)?,
            restored_at: opt_time(r, 7)?,
        })
    })
    .collect()
}

/// Whether an Operation that changes the node's Caddy (`caddy.*`, or a relocation) runs on the node.
pub async fn busy(node: &str) -> Result<bool> {
    Ok(sql("SELECT COUNT(*) FROM operations
         WHERE status = 'running' AND (kind LIKE 'caddy.%' OR kind = 'node.role_relocate')
           AND (node = ?1 OR json_extract(params, '$.from') = ?1)")?
    .bind(node)
    .scalar::<i64>()
    .await?
    .unwrap_or_default()
        > 0)
}
