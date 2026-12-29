//! The capacity running production deploys reserved on their nodes (Orbit's `.capacity/instance-<id>.json`). A deploy
//! reserves before its release starts and frees it when the release ends; a reservation whose Operation no longer runs
//! (a Hub that stopped between) counts for nothing.

use chrono::{DateTime, Utc};

use super::{Result, sql, ts};

/// What one deploy holds on its node, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held {
    pub ram: u64,
    pub pool: u64,
}

fn bytes(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// The reservation of Operation `operation`, when it made one (first matching row for single-node callers).
pub async fn of(operation: &str) -> Result<Option<Held>> {
    sql("SELECT ram, pool FROM capacity_reservations WHERE operation_id = ?1")?
        .bind(operation)
        .select()
        .await?
        .first()
        .map(|r| -> Result<Held> {
            Ok(Held {
                ram: bytes(r.try_get(0)?),
                pool: bytes(r.try_get(1)?),
            })
        })
        .transpose()
}

/// The reservation of Operation `operation` on a specific `node`, when it made one.
pub async fn of_node(operation: &str, node: &str) -> Result<Option<Held>> {
    sql("SELECT ram, pool FROM capacity_reservations WHERE operation_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2)")?
        .bind(operation)
        .bind(node)
        .select()
        .await?
        .first()
        .map(|r| -> Result<Held> {
            Ok(Held {
                ram: bytes(r.try_get(0)?),
                pool: bytes(r.try_get(1)?),
            })
        })
        .transpose()
}

/// What the other running Operations reserved on `node`.
pub async fn others(node: &str, operation: &str) -> Result<Held> {
    let rows = sql(
        "SELECT COALESCE(SUM(c.ram), 0), COALESCE(SUM(c.pool), 0) FROM capacity_reservations c
         JOIN operations o ON o.id = c.operation_id
         WHERE c.node = (SELECT id FROM nodes WHERE name = ?1) AND c.operation_id <> ?2 AND o.status = 'running'",
    )?
    .bind(node)
    .bind(operation)
    .select()
    .await?;
    let r = rows
        .first()
        .ok_or_else(|| laravel::Error::msg("query returned no row"))?;
    Ok(Held {
        ram: bytes(r.try_get(0)?),
        pool: bytes(r.try_get(1)?),
    })
}

pub async fn reserve(
    operation: &str,
    node: &str,
    instance_id: i64,
    held: Held,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("INSERT OR REPLACE INTO capacity_reservations (operation_id, node, instance_id, ram, pool, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?6)")?
    .bind(operation)
    .bind(node)
    .bind(instance_id)
    .bind(i64::try_from(held.ram).unwrap_or(i64::MAX))
    .bind(i64::try_from(held.pool).unwrap_or(i64::MAX))
    .bind(ts(now))
    .insert()
    .await?;
    Ok(())
}

pub async fn free(operation: &str) -> Result<()> {
    sql("DELETE FROM capacity_reservations WHERE operation_id = ?1")?
        .bind(operation)
        .delete()
        .await?;
    Ok(())
}
