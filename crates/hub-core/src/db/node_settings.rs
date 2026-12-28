//! What `node:update` writes: a node's name, platform, WireGuard public key, LAN address and private resolver override.

use laravel::db::AssertSqlSafe;

use super::{Result, sql};
use crate::realtime::{self, Record};

/// The node that holds this WireGuard public key, if any.
pub async fn node_by_wireguard_key(key: &str) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE wireguard_public_key = ?1")?
        .bind(key)
        .scalar::<String>()
        .await
}

pub async fn set_platform(node: &str, platform: &str) -> Result<()> {
    sql("UPDATE nodes SET platform = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(platform)
        .statement()
        .await?;
    realtime::updated(Record::Node(node)).await
}

pub async fn set_wireguard_key(node: &str, key: &str) -> Result<()> {
    sql("UPDATE nodes SET wireguard_public_key = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(key)
        .statement()
        .await?;
    realtime::updated(Record::Node(node)).await
}

/// Updates a node's WireGuard identity and publishes its new record.
pub async fn set_wireguard_address(node: &str, address: &str) -> Result<()> {
    super::access::set_address(node, Some(address)).await?;
    realtime::updated(Record::Node(node)).await
}

/// Sets or clears the Node's local IPv4 address.
pub async fn set_lan_ip(node: &str, address: Option<std::net::Ipv4Addr>) -> Result<()> {
    sql("UPDATE nodes SET lan_ip = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(address.map(|ip| ip.to_string()))
        .statement()
        .await?;
    super::firewall::lan_changed(super::firewall::Lan::Around(node)).await?;
    realtime::updated(Record::Node(node)).await
}

/// Sets or clears the node's private resolver override. Null gives the active `dns` holder's WireGuard address.
pub async fn set_dns_server_override(
    node: &str,
    address: Option<std::net::Ipv4Addr>,
) -> Result<()> {
    sql("UPDATE nodes SET dns_server_override = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(address.map(|ip| ip.to_string()))
        .statement()
        .await?;
    realtime::updated(Record::Node(node)).await
}

/// Writes `previous` back as the node's resolver override only while `expected` is still stored, so undoing an unproven
/// change never overwrites a later one. Answers whether it did.
pub async fn restore_dns_server_override(
    node: &str,
    expected: Option<std::net::Ipv4Addr>,
    previous: Option<std::net::Ipv4Addr>,
) -> Result<bool> {
    let n = sql(
        "UPDATE nodes SET dns_server_override = ?3 WHERE name = ?1 AND dns_server_override IS ?2",
    )?
    .bind(node)
    .bind(expected.map(|ip| ip.to_string()))
    .bind(previous.map(|ip| ip.to_string()))
    .update()
    .await?;
    if n > 0 {
        realtime::updated(Record::Node(node)).await?;
    }
    Ok(n > 0)
}

/// The nodes whose resolver override is `address`, by name.
pub async fn nodes_resolving_at(address: std::net::Ipv4Addr) -> Result<Vec<String>> {
    sql("SELECT name FROM nodes WHERE dns_server_override = ?1 ORDER BY name")?
        .bind(address.to_string())
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// Saves a node's settings and publishes its record: clients read the effective switches again.
pub async fn set_settings(node: &str, settings: &orbit_proto::RoleSettings) -> Result<()> {
    let raw = serde_json::to_string(settings)
        .map_err(|e| laravel::Error::msg(format!("serialize node settings: {e}")))?;
    // Its Cluster's Router reaches it on these ports.
    let caddy = |s: &orbit_proto::RoleSettings| (s.caddy_http_port, s.caddy_https_port);
    let moved = super::get_node(node)
        .await?
        .is_some_and(|record| caddy(&record.settings) != caddy(settings));
    if moved {
        super::firewall::lan_changed(super::firewall::Lan::Node(node)).await?;
    }
    sql("UPDATE nodes SET settings = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(&raw)
        .statement()
        .await?;
    realtime::updated(Record::Node(node)).await
}

/// Updates a node's validated lowercase tags JSON array and publishes a realtime update.
pub async fn set_tags(node: &str, tags: &[String]) -> Result<()> {
    let normalized = crate::release_pipelines::validate_node_tags(tags)
        .map_err(|err| laravel::Error::msg(err.to_string()))?;
    let raw = serde_json::to_string(&normalized)
        .map_err(|e| laravel::Error::msg(format!("serialize node tags: {e}")))?;
    sql("UPDATE nodes SET tags = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(&raw)
        .statement()
        .await?;
    realtime::updated(Record::Node(node)).await
}

/// Whether any Operation on the node is still running.
pub async fn has_running_operation(node: &str) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM operations WHERE node = ?1 AND status = 'running' LIMIT 1")?
            .bind(node)
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

/// The tables that keep what a node did after the node is gone. Each has an `id` and names the node in `node`.
const HISTORY: [&str; 2] = ["operations", "upcloud_changes"];

/// Every column outside `nodes` that names a node, as `(table, column)`: each one whose foreign key leads to
/// `nodes.name`, also through another table's key, and each one called `node` or `*_node`, because placements such as
/// the metrics stack's declare no key. `private_dns_records.requester` is the node an imported answer is for. The activity log is history and keeps the names it recorded. The columns come
/// from the schema, so a table added later follows without a change here.
async fn naming_columns() -> Result<Vec<(String, String)>> {
    sql("WITH RECURSIVE
           keys (tbl, col, parent, target) AS (
             SELECT m.name, p.\"from\", p.\"table\", p.\"to\"
             FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) p WHERE m.type = 'table'),
           named (tbl, col) AS (
             VALUES ('nodes', 'name')
             UNION
             SELECT keys.tbl, keys.col FROM keys JOIN named ON keys.parent = named.tbl AND keys.target = named.col)
         SELECT tbl, col FROM named WHERE tbl <> 'nodes'
         UNION
         SELECT m.name, c.name FROM sqlite_master m JOIN pragma_table_info(m.name) c
         WHERE m.type = 'table' AND m.name <> 'activities' AND (c.name = 'node' OR c.name LIKE '%\\_node' ESCAPE '\\'
                OR (m.name = 'private_dns_records' AND c.name = 'requester'))
         ORDER BY 1, 2")?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// `column` or `table` as an SQL identifier.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The history tables this database has: an extension may have made none.
async fn history_tables() -> Result<Vec<&'static str>> {
    let columns = naming_columns().await?;
    Ok(HISTORY
        .into_iter()
        .filter(|table| columns.iter().any(|(name, _)| name == table))
        .collect())
}

/// Calls `keep` with the table and `id` of every record in the node history of `name`.
pub(crate) async fn history_of(
    name: &str,
    keep: impl AsyncFn(&str, &str) -> Result<()>,
) -> Result<()> {
    for table in history_tables().await? {
        let ids = laravel::db::default_connection()?
            .query(AssertSqlSafe(format!(
                "SELECT CAST(id AS TEXT) FROM {table} WHERE node = ?1"
            )))
            .bind(name)
            .select()
            .await?;
        for id in &ids {
            keep(table, &id.try_get::<String>(0)?).await?;
        }
    }
    Ok(())
}

/// Gives the records `hub_rename_history` lists back to the former node `name`.
pub(crate) async fn restore_history(name: &str) -> Result<()> {
    for table in history_tables().await? {
        laravel::db::default_connection()?
            .query(AssertSqlSafe(format!(
                "UPDATE {table} SET node = ?1 WHERE CAST(id AS TEXT) IN
                     (SELECT record FROM hub_rename_history WHERE source = '{table}')"
            )))
            .bind(name)
            .statement()
            .await?;
    }
    Ok(())
}

/// The tables that hold a record of the node `name`, whether or not `nodes` has it, other than history.
pub async fn tables_naming(name: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for (table, column) in naming_columns().await? {
        if HISTORY.contains(&table.as_str()) || found.contains(&table) {
            continue;
        }
        let statement = format!(
            "SELECT EXISTS (SELECT 1 FROM {} WHERE {} = ?1)",
            quoted(&table),
            quoted(&column)
        );
        if laravel::db::default_connection()?
            .query(AssertSqlSafe(statement))
            .bind(name)
            .scalar::<bool>()
            .await?
            .unwrap_or(false)
        {
            found.push(table);
        }
    }
    Ok(found)
}

/// Renames a node in the caller's transaction: the node itself and every column that names it ([`naming_columns`]),
/// such as its roles, grants, Operations and, when it is the WireGuard hub, `vpn.hub_node`. The foreign keys are checked
/// when the transaction commits, so the order of the updates does not matter.
pub async fn rename(old: &str, new: &str) -> Result<()> {
    sql("PRAGMA defer_foreign_keys = ON")?.statement().await?;
    let references = naming_columns().await?;
    realtime::deleted(Record::Node(old)).await?;
    sql("UPDATE nodes SET name = ?2 WHERE name = ?1")?
        .bind(old)
        .bind(new)
        .statement()
        .await?;
    for (table, column) in &references {
        // Both names come from the schema; quoting keeps them identifiers.
        let (table, column) = (quoted(table), quoted(column));
        let statement = format!("UPDATE {table} SET {column} = ?2 WHERE {column} = ?1");
        laravel::db::default_connection()?
            .query(AssertSqlSafe(statement))
            .bind(old)
            .bind(new)
            .statement()
            .await?;
    }
    // Clients hear of the node under its new name and of each record that moved with it.
    realtime::updated(Record::Node(new)).await?;
    for (query, record) in [
        (
            "SELECT id FROM instances WHERE node = ?1 OR worker_node = ?1",
            Record::Instance as fn(i64) -> Record<'static>,
        ),
        ("SELECT id FROM routes WHERE node = ?1", Record::Route),
        ("SELECT id FROM processes WHERE node = ?1", Record::Process),
    ] {
        let rows = sql(query)?.bind(new).select().await?;
        for r in &rows {
            realtime::updated(record(r.try_get(0)?)).await?;
        }
    }
    for id in super::clusters::referencing_node(new).await? {
        super::clusters::touch(id, chrono::Utc::now()).await?;
        if let Some(cluster) = super::clusters::get(id).await? {
            realtime::cluster_changed(&cluster, realtime::ClusterChange::Updated).await?;
        }
    }
    Ok(())
}

/// The nodes that hold `role`, with its status on each, by node name.
pub async fn role_holders(role: &str) -> Result<Vec<(String, String)>> {
    sql("SELECT node, status FROM node_roles WHERE role = ?1 ORDER BY node")?
        .bind(role)
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}
