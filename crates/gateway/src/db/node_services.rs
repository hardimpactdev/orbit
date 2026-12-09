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

fn row(row: &Row) -> Result<Target> {
    let address: String = row.try_get(4)?;
    Ok(Target {
        id: row.try_get(0)?,
        instance_id: row.try_get(1)?,
        process_id: row.try_get(2)?,
        node: row.try_get(3)?,
        address: address
            .parse()
            .map_err(|_| laravel::Error::msg("invalid Node service address"))?,
        port: row.try_get(5)?,
        host_env_key: row.try_get(6)?,
        port_env_key: row.try_get(7)?,
    })
}

/// The attachments of an Instance in creation order.
pub async fn list(instance: i64) -> Result<Vec<Target>> {
    sql(
        "SELECT id, instance_id, process_id, node, address, port, host_env_key, port_env_key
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
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        RETURNING id, instance_id, process_id, node, address, port, host_env_key, port_env_key")?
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

/// Distinct published ports still required by one or more Instances.
pub async fn required_ports(process: i64) -> Result<Vec<u16>> {
    sql("SELECT DISTINCT port FROM instance_node_service_targets WHERE process_id = ?1 ORDER BY port")?
        .bind(process).select().await?.iter().map(|row| row.try_get(0)).collect()
}

/// Any attached service may need to reach a routed development Instance later.
pub async fn never_sleep(instance: i64) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM instance_node_service_targets WHERE instance_id = ?1 LIMIT 1")?
            .bind(instance)
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}
