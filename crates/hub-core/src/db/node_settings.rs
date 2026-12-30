//! What `node:update` writes: a node's name, platform, WireGuard public key, LAN address, private resolver override and
//! login user.

use super::{Result, node_ids, sql};
use crate::node_id::NodeId;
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

/// Sets or clears the OS account the node's Remote Control Terminal runs as.
pub async fn set_login_user(node: &str, user: Option<&str>) -> Result<()> {
    sql("UPDATE nodes SET login_user = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(user)
        .statement()
        .await?;
    realtime::updated(Record::Node(node)).await
}

/// Names the node's login user only while it has none: what a peer says of itself never replaces an account.
pub async fn init_login_user(node: &str, user: &str) -> Result<()> {
    let n = sql("UPDATE nodes SET login_user = ?2 WHERE name = ?1 AND login_user IS NULL")?
        .bind(node)
        .bind(user)
        .update()
        .await?;
    if n > 0 {
        realtime::updated(Record::Node(node)).await?;
    }
    Ok(())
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

/// Gives node `id` the name `new`, in the caller's transaction. Only `nodes.name` holds a node's name: whatever refers to
/// the node holds its identity, and shows the new name from here on.
pub async fn rename(id: NodeId, new: &str) -> Result<()> {
    let old = node_ids::name(id)
        .await?
        .ok_or_else(|| laravel::Error::msg("the node to rename is gone"))?;
    realtime::deleted(Record::Node(&old)).await?;
    sql("UPDATE nodes SET name = ?2 WHERE id = ?1")?
        .bind(id.to_string())
        .bind(new)
        .statement()
        .await?;
    // Clients hear of the node under its new name and of each record that shows it.
    realtime::updated(Record::Node(new)).await?;
    for (query, record) in [
        (
            "SELECT id FROM instances WHERE node = ?1 OR worker_node = ?1",
            Record::Instance as fn(i64) -> Record<'static>,
        ),
        ("SELECT id FROM routes WHERE node = ?1", Record::Route),
        ("SELECT id FROM processes WHERE node = ?1", Record::Process),
    ] {
        let rows = sql(query)?.bind(id.to_string()).select().await?;
        for r in &rows {
            realtime::updated(record(r.try_get(0)?)).await?;
        }
    }
    for cluster in super::clusters::referencing_node(new).await? {
        if let Some(cluster) = super::clusters::get(cluster).await? {
            realtime::cluster_changed(&cluster, realtime::ClusterChange::Updated).await?;
        }
    }
    Ok(())
}

/// The nodes that hold `role`, with its status on each, by node name.
pub async fn role_holders(role: &str) -> Result<Vec<(String, String)>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node), status FROM node_roles WHERE role = ?1 ORDER BY (SELECT name FROM nodes WHERE id = node)")?
        .bind(role)
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}
