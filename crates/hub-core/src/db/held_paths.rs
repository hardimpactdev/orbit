//! The paths a running Operation opened before it uses them (`firewall_held_paths`), and the attachments that failed after
//! they may have written an Instance's `.env` (`instance_unfinished_environments`).
//!
//! A path ends with its Operation ([`end`]), however that one ended and also after a Hub restart. The one exception is the
//! path of an unfinished environment: the running app may use it. It stays until a later change writes or removes the
//! same keys ([`settle`]), or the Instance goes.

use chrono::Utc;
use laravel::db::Row;
use orbit_proto::firewall::exposure::{Path, Protocol, Zone};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{Result, encrypt, secret_map, sql, ts};
use crate::firewall::exposures::Opening;

/// One path an Operation, or an unfinished environment, keeps open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub opening: Opening,
    pub operation: Uuid,
    /// The Instance whose unfinished environment keeps it.
    pub unfinished: Option<i64>,
}

/// The wire name of a zone, protocol or path.
fn name(value: &impl Serialize) -> Result<String> {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => Ok(name),
        _ => Err(laravel::Error::msg("a held path does not serialize")),
    }
}

fn named<T: DeserializeOwned>(row: &Row, column: usize) -> Result<T> {
    serde_json::from_value(Value::String(row.try_get(column)?))
        .map_err(|e| laravel::Error::msg(format!("a held path does not read: {e}")))
}

/// Every held path, by Operation and then in the order they were opened.
pub async fn list() -> Result<Vec<Held>> {
    sql(
        "SELECT n.name, c.name, p.service, p.zone, p.port, p.protocol, p.path, p.operation_id, u.instance_id
         FROM firewall_held_paths p JOIN nodes n ON n.id = p.node LEFT JOIN nodes c ON c.id = p.consumer_node
         LEFT JOIN instance_unfinished_environments u ON u.id = p.unfinished_id
         ORDER BY p.id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Held {
            opening: Opening {
                node: r.try_get(0)?,
                consumer: r.try_get(1)?,
                service: r.try_get(2)?,
                zone: named::<Zone>(r, 3)?,
                port: r.try_get(4)?,
                protocol: named::<Protocol>(r, 5)?,
                path: named::<Path>(r, 6)?,
                at: None,
            },
            operation: r
                .try_get::<String>(7)?
                .parse()
                .map_err(|_| laravel::Error::msg("a held path names no Operation"))?,
            unfinished: r.try_get(8)?,
        })
    })
    .collect()
}

/// Opens `openings` for `operation`. One it holds already stays as it is.
pub async fn hold(operation: Uuid, openings: &[Opening]) -> Result<()> {
    super::transaction(async |_| {
        for o in openings {
            // A consumer nobody has breaks the foreign key. NULL would let in everyone.
            sql(
                "INSERT INTO firewall_held_paths (operation_id, node, consumer_node, service, zone, port, protocol, path)
                 SELECT ?1, (SELECT id FROM nodes WHERE name = ?2), COALESCE((SELECT id FROM nodes WHERE name = ?3), ?3),
                        ?4, ?5, ?6, ?7, ?8 WHERE NOT EXISTS (
                     SELECT 1 FROM firewall_held_paths WHERE operation_id = ?1
                     AND node = (SELECT id FROM nodes WHERE name = ?2)
                     AND consumer_node IS (SELECT id FROM nodes WHERE name = ?3)
                     AND service = ?4 AND zone = ?5 AND port = ?6 AND protocol = ?7 AND path = ?8)",
            )?
            .bind(operation.to_string())
            .bind(&o.node)
            .bind(&o.consumer)
            .bind(&o.service)
            .bind(name(&o.zone)?)
            .bind(o.port)
            .bind(name(&o.protocol)?)
            .bind(name(&o.path)?)
            .statement()
            .await?;
        }
        Ok(())
    })
    .await
}

/// Closes the paths to `service` that `operation` holds, and answers the nodes they led to.
pub async fn close(operation: Uuid, service: &str) -> Result<Vec<String>> {
    nodes(
        &sql("DELETE FROM firewall_held_paths WHERE operation_id = ?1 AND service = ?2 RETURNING (SELECT name FROM nodes WHERE id = node)")?
            .bind(operation.to_string())
            .bind(service)
            .select()
            .await?,
    )
}

/// Ends what the finished `operation` holds, but for the paths of an environment it left unfinished. Answers the nodes
/// they led to.
pub(super) async fn end(operation: Uuid) -> Result<Vec<String>> {
    nodes(
        &sql(
            "DELETE FROM firewall_held_paths WHERE operation_id = ?1 AND unfinished_id IS NULL
             RETURNING (SELECT name FROM nodes WHERE id = node)",
        )?
        .bind(operation.to_string())
        .select()
        .await?,
    )
}

fn nodes(rows: &[Row]) -> Result<Vec<String>> {
    let mut nodes = rows
        .iter()
        .map(|r| r.try_get(0))
        .collect::<Result<Vec<String>>>()?;
    nodes.sort_unstable();
    nodes.dedup();
    Ok(nodes)
}

/// Records, before the order that writes them is sent, that `operation` may leave `written` in the `.env` of `instance`,
/// and answers the record's id. The paths it holds for the nodes of that Instance then outlive the Operation.
pub async fn begin(operation: Uuid, instance: i64, written: &Map<String, Value>) -> Result<i64> {
    let written = encrypt(Value::Object(written.clone())).await?;
    super::transaction(async |_| {
        let id = sql("INSERT INTO instance_unfinished_environments (operation_id, instance_id, written, created_at)
             VALUES (?1, ?2, ?3, ?4) RETURNING id")?
        .bind(operation.to_string())
        .bind(instance)
        .bind(&written)
        .bind(ts(Utc::now()))
        .scalar::<i64>()
        .await?
        .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        // An Operation can change several Instances. A path that an earlier try left unfinished stays that one's.
        sql(
            "UPDATE firewall_held_paths SET unfinished_id = ?2
             WHERE operation_id = ?1 AND unfinished_id IS NULL AND consumer_node IN (
                 SELECT node FROM instances WHERE id = ?3 UNION SELECT worker_node FROM instances WHERE id = ?3)",
        )?
        .bind(operation.to_string())
        .bind(id)
        .bind(instance)
        .update()
        .await?;
        Ok(id)
    })
    .await
}

/// The change recorded as `id` wrote nothing after all: the paths it kept end with its Operation again.
pub async fn abandon(id: i64) -> Result<()> {
    super::transaction(async |_| {
        sql("UPDATE firewall_held_paths SET unfinished_id = NULL WHERE unfinished_id = ?1")?
            .bind(id)
            .update()
            .await?;
        sql("DELETE FROM instance_unfinished_environments WHERE id = ?1")?
            .bind(id)
            .delete()
            .await?;
        Ok(())
    })
    .await
}

/// What unfinished attachments may have left in the `.env` of `instance`, the oldest first. Secrets.
pub async fn unfinished(instance: i64) -> Result<Vec<Map<String, Value>>> {
    Ok(rows(instance).await?.into_iter().map(|(_, w)| w).collect())
}

async fn rows(instance: i64) -> Result<Vec<(i64, Map<String, Value>)>> {
    sql(
        "SELECT id, written FROM instance_unfinished_environments WHERE instance_id = ?1 ORDER BY id",
    )?
    .bind(instance)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, secret_map(r, 1)?)))
    .collect()
}

/// A change of `instance` wrote or removed `keys` on every node: an environment that left only those is finished. In the
/// transaction that records the change.
pub async fn settle(instance: i64, keys: &[&str]) -> Result<()> {
    for (id, written) in rows(instance).await? {
        if written.keys().all(|key| keys.contains(&key.as_str())) {
            sql("DELETE FROM instance_unfinished_environments WHERE id = ?1")?
                .bind(id)
                .delete()
                .await?;
        }
    }
    Ok(())
}
