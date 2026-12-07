//! Explicit Node service target attachments (`instance:node-service:list`, `:attach`, `:detach`).
//!
//! Ported from Orbit's `InstanceNodeServiceTarget` model and `InstanceNodeServiceTargets` domain rules.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::Serialize;

use super::{Result, sql, time, ts};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeServiceTarget {
    pub id: i64,
    pub instance_id: i64,
    pub node: String,
    pub process_id: i64,
    pub protocol: String,
    pub port: i64,
    pub host_env_key: String,
    pub port_env_key: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn row(r: &AnyRow) -> Result<NodeServiceTarget> {
    Ok(NodeServiceTarget {
        id: r.try_get(0)?,
        instance_id: r.try_get(1)?,
        node: r.try_get(2)?,
        process_id: r.try_get(3)?,
        protocol: r.try_get(4)?,
        port: r.try_get(5)?,
        host_env_key: r.try_get(6)?,
        port_env_key: r.try_get(7)?,
        created_at: time(r, 8)?,
        updated_at: time(r, 9)?,
    })
}

pub async fn list_for_instance(instance_id: i64) -> Result<Vec<NodeServiceTarget>> {
    sql(
        "SELECT id, instance_id, node, process_id, protocol, port, host_env_key, port_env_key, created_at, updated_at
         FROM instance_node_service_targets
         WHERE instance_id = ?1
         ORDER BY id",
    )?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

pub async fn get(instance_id: i64, target_id: i64) -> Result<Option<NodeServiceTarget>> {
    sql(
        "SELECT id, instance_id, node, process_id, protocol, port, host_env_key, port_env_key, created_at, updated_at
         FROM instance_node_service_targets
         WHERE instance_id = ?1 AND id = ?2",
    )?
    .bind(instance_id)
    .bind(target_id)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

pub async fn list_for_process(process_id: i64) -> Result<Vec<NodeServiceTarget>> {
    sql(
        "SELECT id, instance_id, node, process_id, protocol, port, host_env_key, port_env_key, created_at, updated_at
         FROM instance_node_service_targets
         WHERE process_id = ?1
         ORDER BY instance_id, id",
    )?
    .bind(process_id)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

pub async fn find_by_keys(
    instance_id: i64,
    host_env_key: &str,
    port_env_key: &str,
) -> Result<Option<NodeServiceTarget>> {
    sql(
        "SELECT id, instance_id, node, process_id, protocol, port, host_env_key, port_env_key, created_at, updated_at
         FROM instance_node_service_targets
         WHERE instance_id = ?1 AND host_env_key = ?2 AND port_env_key = ?3",
    )?
    .bind(instance_id)
    .bind(host_env_key)
    .bind(port_env_key)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

pub async fn any_key_conflict(
    instance_id: i64,
    host_env_key: &str,
    port_env_key: &str,
) -> Result<bool> {
    sql("SELECT EXISTS (
             SELECT 1 FROM instance_node_service_targets
             WHERE instance_id = ?1
               AND (host_env_key IN (?2, ?3) OR port_env_key IN (?2, ?3))
         )")?
    .bind(instance_id)
    .bind(host_env_key)
    .bind(port_env_key)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

pub struct NewNodeServiceTarget<'a> {
    pub instance_id: i64,
    pub node: &'a str,
    pub process_id: i64,
    pub protocol: &'a str,
    pub port: i64,
    pub host_env_key: &'a str,
    pub port_env_key: &'a str,
}

pub async fn insert(t: &NewNodeServiceTarget<'_>, now: DateTime<Utc>) -> Result<NodeServiceTarget> {
    let id = sql(
        "INSERT INTO instance_node_service_targets
             (instance_id, node, process_id, protocol, port, host_env_key, port_env_key, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
         RETURNING id",
    )?
    .bind(t.instance_id)
    .bind(t.node)
    .bind(t.process_id)
    .bind(t.protocol)
    .bind(t.port)
    .bind(t.host_env_key)
    .bind(t.port_env_key)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok(get(t.instance_id, id)
        .await?
        .expect("inserted node service target"))
}

pub async fn delete(target_id: i64) -> Result<bool> {
    Ok(
        sql("DELETE FROM instance_node_service_targets WHERE id = ?1")?
            .bind(target_id)
            .delete()
            .await?
            > 0,
    )
}

/// Counts node service targets referencing any adopted Process on `node`.
pub async fn count_for_adopted_processes(node: &str) -> Result<i64> {
    sql("SELECT COUNT(*) FROM instance_node_service_targets t
         JOIN processes p ON p.id = t.process_id
         WHERE p.node = ?1 AND p.adopted = 1")?
    .bind(node)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("COUNT returned no row"))
}
