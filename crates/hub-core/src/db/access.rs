//! Caller identity and access grants: the node at a WireGuard address, operator node records, and `node_access`.

use chrono::{DateTime, Utc};
use orbit_proto::{
    cluster::UpstreamUrl,
    dashboard::{Machine, Reach, routes::Route},
    ingress::RestrictedProxy,
};

use super::{Result, node_ids, sql, ts};
use crate::node_id::NodeId;
use crate::realtime::{self, Record};

/// The node record bound to a WireGuard address.
#[derive(Debug)]
pub struct Peer {
    pub id: NodeId,
    pub name: String,
    pub created_at: String,
    pub wireguard_public_key: Option<String>,
}

/// The node whose WireGuard address is `address`, if any.
pub async fn node_at(address: &str) -> Result<Option<Peer>> {
    let row = sql(
        "SELECT name, created_at, wireguard_public_key, id FROM nodes WHERE wireguard_ip = ?1",
    )?
    .bind(address)
    .select_one()
    .await?;
    row.map(|row| {
        Ok(Peer {
            name: row.try_get(0)?,
            created_at: row.try_get(1)?,
            wireguard_public_key: row.try_get(2)?,
            id: NodeId::read(&row, 3)?,
        })
    })
    .transpose()
}

/// Records a node that runs no agent: an operator node such as a Mac or an iPhone, or the machine the Hub serves
/// from. Its WireGuard address is also its `host`. It gets no roles and no agent Tool. Returns false when the name is
/// taken.
pub async fn insert_operator_node(
    name: &str,
    wireguard_ip: &str,
    platform: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let added = sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, created_at) VALUES (?5, ?1, ?2, ?2, ?3, 0, ?4)
         ON CONFLICT (name) DO NOTHING ON CONFLICT (lower(name)) DO NOTHING",
    )?
    .bind(name)
    .bind(wireguard_ip)
    .bind(platform)
    .bind(ts(now))
    .bind(NodeId::new().to_string())
    .update()
    .await?;
    if added > 0 {
        realtime::created(Record::Node(name)).await?;
    }
    Ok(added > 0)
}

/// Sets the identity of a node. An operator node is reached at its WireGuard address.
pub async fn set_address(node: &str, address: Option<&str>) -> Result<()> {
    super::transaction(async |_| {
        super::address_waits::moves(node, address).await?;
        sql("UPDATE nodes SET wireguard_ip = ?2, host = CASE WHEN agent = 0 THEN COALESCE(?2, host) ELSE host END
             WHERE name = ?1")?
            .bind(node)
            .bind(address)
            .update()
            .await?;
        super::firewall::lan_changed(super::firewall::Lan::Peers).await
    })
    .await
}

/// Whether `node` holds `role` and it is active.
pub async fn has_active_role(node: &str, role: &str) -> Result<bool> {
    Ok(
        sql(
            "SELECT 1 FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role = ?2 AND status = 'active' LIMIT 1",
        )?
        .bind(node)
        .bind(role)
        .scalar::<i64>()
        .await?
        .is_some(),
    )
}

/// Whether node `consumer` holds a grant to node `serving`.
pub async fn holds_grant(consumer: NodeId, serving: NodeId) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM node_access WHERE consumer = ?1 AND serving = ?2 LIMIT 1")?
            .bind(consumer.to_string())
            .bind(serving.to_string())
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

/// The IPv4 WireGuard addresses of the nodes with a grant to node `serving`, itself included when it holds one. Hub
/// authority is no grant.
pub async fn granted_addresses(serving: NodeId) -> Result<Vec<std::net::Ipv4Addr>> {
    let rows = sql(
        "SELECT c.wireguard_ip FROM node_access a JOIN nodes c ON c.id = a.consumer
         WHERE a.serving = ?1 AND c.wireguard_ip IS NOT NULL",
    )?
    .bind(serving.to_string())
    .select()
    .await?;
    let mut addresses = Vec::with_capacity(rows.len());
    for row in &rows {
        addresses.extend(row.try_get::<String>(0)?.parse::<std::net::Ipv4Addr>());
    }
    Ok(addresses)
}

/// Whether node `consumer` holds any grant.
pub async fn holds_any_grant(consumer: NodeId) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM node_access WHERE consumer = ?1 LIMIT 1")?
            .bind(consumer.to_string())
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

fn machine_of(row: &laravel::db::Row) -> Result<Machine> {
    let id: String = row.try_get(0)?;
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| laravel::Error::msg("the identity of a node is unreadable"))?;
    let address: Option<String> = row.try_get(2)?;
    Ok(Machine {
        id,
        name: row.try_get(1)?,
        address: address.and_then(|address| address.parse().ok()),
        since: super::time(row, 3)?,
    })
}

/// Node `id` as its exporter's series name it, unless it is gone.
pub async fn machine(id: NodeId) -> Result<Option<Machine>> {
    let row = sql("SELECT id, name, wireguard_ip, created_at FROM nodes WHERE id = ?1")?
        .bind(id.to_string())
        .select_one()
        .await?;
    row.as_ref().map(machine_of).transpose()
}

/// The nodes that `consumer` has a grant to. Its own is one of them only when it has a grant to itself, which being that node is
/// not: this decides who reads an Instance ([`crate::access::Scope::Instance`]).
pub async fn granted(consumer: NodeId) -> Result<Vec<uuid::Uuid>> {
    sql("SELECT serving FROM node_access WHERE consumer = ?1")?
        .bind(consumer.to_string())
        .select()
        .await?
        .iter()
        .map(|row| {
            let id: String = row.try_get(0)?;
            uuid::Uuid::parse_str(&id)
                .map_err(|_| laravel::Error::msg("a granted node's ID is unreadable"))
        })
        .collect()
}

/// All that node `consumer` reaches, for the Dashboard: the whole `fleet`, or else itself, the nodes it has a grant to and the
/// Projects on them. The fleet has every Project, also one that is on no node. An iPad runs no exporter, so it is no machine there.
pub async fn reach(consumer: NodeId, fleet: bool) -> Result<Reach> {
    let machines = sql("SELECT id, name, wireguard_ip, created_at FROM nodes
         WHERE platform <> 'ipados'
           AND (?2 OR id = ?1 OR id IN (SELECT serving FROM node_access WHERE consumer = ?1))
         ORDER BY name")?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let projects = sql("SELECT DISTINCT p.id FROM projects p
         LEFT JOIN (SELECT id, node FROM projects UNION SELECT project_id, node FROM instances) n ON n.id = p.id
         WHERE ?2 OR n.node = ?1 OR n.node IN (SELECT serving FROM node_access WHERE consumer = ?1)
         ORDER BY p.id")?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let projects = projects.iter().map(|row| row.try_get(0));
    Ok(Reach {
        fleet,
        projects: projects.collect::<Result<_>>()?,
        machines: machines.iter().map(machine_of).collect::<Result<_>>()?,
    })
}

/// The Routes whose requests node `consumer` may read, and where a visitor of each arrives: all of the `fleet`, or else those of the
/// Instances that it has a grant to read, and the others on itself and on the nodes that it has a grant to.
///
/// A private Route of a Cluster with a Router is reached through that, and its own node comes after it. A Route that another one
/// of these forwards to under its own name, such as the private name behind a published domain, is left out: each of its requests
/// is one of the other Route already. That is decided among the Routes of the caller, so one who does not reach the other Route
/// gets this one and learns nothing.
pub async fn routes(consumer: NodeId, fleet: bool) -> Result<Vec<Route>> {
    let rows = sql(
        "WITH granted AS (SELECT serving FROM node_access WHERE consumer = ?1)
         SELECT r.id, r.domain, n.name, r.created_at, r.status, r.upstream, r.restricted_proxy,
                CASE WHEN r.publication = 'private' THEN (
                    SELECT q.name FROM cluster_nodes m JOIN clusters c ON c.id = m.cluster_id JOIN nodes q ON q.id = c.router
                    WHERE m.node = r.node AND c.state = 'active' AND c.router_status = 'active' AND c.routing_mode = 'router'
                ) END
         FROM routes r JOIN nodes n ON n.id = r.node LEFT JOIN instances i ON i.id = r.instance_id
         WHERE ?2
            OR (r.instance_id IS NULL AND (r.node = ?1 OR r.node IN granted))
            OR (i.node IN granted AND (i.worker_node IS NULL OR i.worker_node IN granted))
         ORDER BY r.id",
    )?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let mut behind = std::collections::BTreeSet::new();
    let mut routes = Vec::with_capacity(rows.len());
    for row in &rows {
        let domain: String = row.try_get(1)?;
        let node: String = row.try_get(2)?;
        let status: String = row.try_get(4)?;
        if status == "active"
            && let Some(name) = forwards_to(row.try_get(5)?, row.try_get(6)?)?
            && name != domain
        {
            behind.insert(name);
        }
        let mut places: Vec<String> = row.try_get::<Option<String>>(7)?.into_iter().collect();
        if !places.contains(&node) {
            places.push(node);
        }
        routes.push(Route {
            id: row.try_get(0)?,
            domain,
            places,
            since: super::time(row, 3)?,
        });
    }
    routes.retain(|route| !behind.contains(&route.domain));
    Ok(routes)
}

/// The name that a proxy Route asks its upstream for in place of its own domain, if it does. Any other upstream is asked for the
/// domain that the visitor wrote, which no second Route can have.
fn forwards_to(upstream: Option<String>, restricted: Option<String>) -> Result<Option<String>> {
    if let Some(policy) = restricted {
        let policy: RestrictedProxy = serde_json::from_str(&policy)
            .map_err(|_| laravel::Error::msg("the policy of a restricted Route is unreadable"))?;
        return Ok(Some(policy.tls_server_name));
    }
    let upstream = upstream.and_then(|url| UpstreamUrl::parse(&url).ok());
    Ok(upstream.and_then(|to| to.production_host().map(str::to_owned)))
}

/// [`holds_grant`] for the nodes called `consumer` and `serving` now.
pub async fn has_grant(consumer: &str, serving: &str) -> Result<bool> {
    match (
        node_ids::find(consumer).await?,
        node_ids::find(serving).await?,
    ) {
        (Some(consumer), Some(serving)) => holds_grant(consumer, serving).await,
        _ => Ok(false),
    }
}

/// Records a grant. Returns false when it exists already.
pub async fn add_grant(consumer: &str, serving: &str, now: DateTime<Utc>) -> Result<bool> {
    let added = sql(
        "INSERT INTO node_access (consumer, serving, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), (SELECT id FROM nodes WHERE name = ?2), ?3) ON CONFLICT DO NOTHING",
    )?
    .bind(consumer)
    .bind(serving)
    .bind(ts(now))
    .update()
    .await?;
    super::bus_access::changed().await?;
    Ok(added > 0)
}

/// Deletes a grant. Returns false when there was none.
pub async fn remove_grant(consumer: &str, serving: &str) -> Result<bool> {
    let removed = sql("DELETE FROM node_access WHERE consumer = (SELECT id FROM nodes WHERE name = ?1) AND serving = (SELECT id FROM nodes WHERE name = ?2)")?
        .bind(consumer)
        .bind(serving)
        .delete()
        .await?;
    super::bus_access::changed().await?;
    Ok(removed > 0)
}

/// Deletes every grant to or from a node claimed for removal.
pub async fn remove_node_grants(node: &str) -> Result<()> {
    sql("DELETE FROM node_access WHERE consumer = (SELECT id FROM nodes WHERE name = ?1) OR serving = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .statement()
        .await?;
    super::bus_access::changed().await
}

/// The nodes `node` holds a grant to (`can_access`) and the nodes that hold one to it (`accessible_by`), by name.
pub async fn grants_of(node: &str) -> Result<(Vec<String>, Vec<String>)> {
    let names = |rows: Vec<laravel::db::Row>| -> Result<Vec<String>> {
        rows.iter().map(|r| r.try_get(0)).collect()
    };
    let can = sql("SELECT (SELECT name FROM nodes WHERE id = serving) FROM node_access WHERE consumer = (SELECT id FROM nodes WHERE name = ?1) ORDER BY (SELECT name FROM nodes WHERE id = serving)")?
        .bind(node)
        .select()
        .await?;
    let by = sql("SELECT (SELECT name FROM nodes WHERE id = consumer) FROM node_access WHERE serving = (SELECT id FROM nodes WHERE name = ?1) ORDER BY (SELECT name FROM nodes WHERE id = consumer)")?
        .bind(node)
        .select()
        .await?;
    Ok((names(can)?, names(by)?))
}
