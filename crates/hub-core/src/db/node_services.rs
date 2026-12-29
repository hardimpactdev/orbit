//! Explicit dependencies from Instances to published TCP ports of Node Processes.

use std::net::Ipv4Addr;

use laravel::db::Row;
use serde::Serialize;

use super::{Result, sql};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    pub id: i64,
    pub instance_id: i64,
    pub process_id: i64,
    pub node: String,
    pub address: Ipv4Addr,
    pub port: u16,
    pub host_env_key: String,
    pub port_env_key: String,
}

fn address(row: &Row, column: usize) -> Result<Ipv4Addr> {
    row.try_get::<String>(column)?
        .parse()
        .map_err(|_| laravel::Error::msg("invalid Node service address"))
}

fn row(row: &Row) -> Result<Target> {
    Ok(Target {
        id: row.try_get(0)?,
        instance_id: row.try_get(1)?,
        process_id: row.try_get(2)?,
        node: row.try_get(3)?,
        address: address(row, 4)?,
        port: row.try_get(5)?,
        host_env_key: row.try_get(6)?,
        port_env_key: row.try_get(7)?,
    })
}

/// The attachments of an Instance in creation order.
pub async fn list(instance: i64) -> Result<Vec<Target>> {
    sql(
        "SELECT id, instance_id, process_id, (SELECT name FROM nodes WHERE id = node), address, port, host_env_key, port_env_key
        FROM instance_node_service_targets WHERE instance_id = ?1 ORDER BY id",
    )?
    .bind(instance)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

pub async fn insert(target: &Target) -> Result<Target> {
    let row = sql("INSERT INTO instance_node_service_targets
        (instance_id, process_id, node, address, port, host_env_key, port_env_key)
        VALUES (?1, ?2, (SELECT id FROM nodes WHERE name = ?3), ?4, ?5, ?6, ?7)
        RETURNING id, instance_id, process_id, (SELECT name FROM nodes WHERE id = node), address, port, host_env_key, port_env_key")?
    .bind(target.instance_id)
    .bind(target.process_id)
    .bind(&target.node)
    .bind(target.address.to_string())
    .bind(target.port)
    .bind(&target.host_env_key)
    .bind(&target.port_env_key)
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("missing Node service target"))?;
    self::row(&row)
}

pub async fn delete(instance: i64, target: i64) -> Result<()> {
    sql("DELETE FROM instance_node_service_targets WHERE instance_id = ?1 AND id = ?2")?
        .bind(instance)
        .bind(target)
        .delete()
        .await?;
    Ok(())
}

/// The distinct address and TCP port pairs that attached Instances use of a Process.
pub async fn endpoints(process: i64) -> Result<Vec<(Ipv4Addr, u16)>> {
    sql(
        "SELECT DISTINCT address, port FROM instance_node_service_targets
        WHERE process_id = ?1 ORDER BY address, port",
    )?
    .bind(process)
    .select()
    .await?
    .iter()
    .map(|row| Ok((address(row, 0)?, row.try_get(1)?)))
    .collect()
}
