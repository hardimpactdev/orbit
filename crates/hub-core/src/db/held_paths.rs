//! The paths that running Operations opened before they use them (`firewall_held_paths`). A path ends with its Operation: in the
//! transaction that ends it ([`end`]), or at the next start when that Operation ended without this release ([`end_left`]).

use laravel::db::Row;
use orbit_proto::firewall::exposure::{Path, Protocol, Zone};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use super::{Result, sql};
use crate::firewall::exposures::Opening;

/// One path that an Operation keeps open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub opening: Opening,
    pub operation: Uuid,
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

/// Every held path, in the order they were opened.
pub async fn list() -> Result<Vec<Held>> {
    sql(
        "SELECT n.name, c.name, p.service, p.zone, p.port, p.protocol, p.path, p.operation_id
         FROM firewall_held_paths p JOIN nodes n ON n.id = p.node LEFT JOIN nodes c ON c.id = p.consumer_node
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

/// Closes the paths to `service` that `operation` holds.
pub async fn close(operation: Uuid, service: &str) -> Result<()> {
    sql("DELETE FROM firewall_held_paths WHERE operation_id = ?1 AND service = ?2")?
        .bind(operation.to_string())
        .bind(service)
        .delete()
        .await?;
    Ok(())
}

/// Ends everything that `operation` holds, in the transaction that ends it.
pub(super) async fn end(operation: Uuid) -> Result<()> {
    sql("DELETE FROM firewall_held_paths WHERE operation_id = ?1")?
        .bind(operation.to_string())
        .delete()
        .await?;
    Ok(())
}

/// Ends, at a start, what is left of Operations that ended already. An earlier release, which served after a rollback, ends an
/// Operation and knows nothing of its paths. One that a database restore ended has no `finished_at` yet: its own release ends
/// its paths ([`super::mark_restored_operation_released`]).
pub async fn end_left() -> Result<()> {
    sql("DELETE FROM firewall_held_paths WHERE NOT EXISTS (
             SELECT 1 FROM operations o WHERE o.id = operation_id AND o.finished_at IS NULL)")?
    .delete()
    .await?;
    Ok(())
}
