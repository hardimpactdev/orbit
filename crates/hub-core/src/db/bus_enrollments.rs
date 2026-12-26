//! The one-time enrollment tokens of the message bus (`bus_enrollments`): at most one per node, and only its digest.
//! Using a token deletes it. See [`crate::bus_enrollment`].

use chrono::{DateTime, Utc};

use super::{Result, sql, ts};

/// The table's schema, applied by the `bus_enrollments` migration.
pub const CREATE_TABLE: &str = "CREATE TABLE bus_enrollments (
    node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
    token_sha256 TEXT NOT NULL UNIQUE,
    expires_at TEXT NOT NULL
)";

/// Stores the node's token. One it had before stops working.
pub async fn put(node: &str, token_sha256: &str, expires_at: DateTime<Utc>) -> Result<()> {
    sql(
        "INSERT INTO bus_enrollments (node, token_sha256, expires_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (node) DO UPDATE SET token_sha256 = excluded.token_sha256, expires_at = excluded.expires_at",
    )?
    .bind(node)
    .bind(token_sha256)
    .bind(ts(expires_at))
    .statement()
    .await?;
    Ok(())
}

/// The node a token that still works is for.
pub async fn node(token_sha256: &str, now: DateTime<Utc>) -> Result<Option<String>> {
    sql("SELECT node FROM bus_enrollments WHERE token_sha256 = ?1 AND expires_at > ?2")?
        .bind(token_sha256)
        .bind(ts(now))
        .scalar()
        .await
}

/// Uses the token up. Of several calls at once one answers true.
pub async fn take(token_sha256: &str, now: DateTime<Utc>) -> Result<bool> {
    let taken: Option<String> = sql(
        "DELETE FROM bus_enrollments WHERE token_sha256 = ?1 AND expires_at > ?2 RETURNING node",
    )?
    .bind(token_sha256)
    .bind(ts(now))
    .scalar()
    .await?;
    Ok(taken.is_some())
}
