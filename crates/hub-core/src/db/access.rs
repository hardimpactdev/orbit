//! Caller identity and access grants: the node at a WireGuard address, operator node records, and `node_access`.

use chrono::{DateTime, Utc};
use orbit_proto::dashboard::{Machine, Reach, processes::Process, routes::Route};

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

/// The Routes whose requests node `consumer` may read, each with its domain: all of the `fleet`, or else those of the Instances that
/// it has a grant to read, and the others on itself and on the nodes that it has a grant to.
pub async fn routes(consumer: NodeId, fleet: bool) -> Result<Vec<(Route, String)>> {
    let rows = sql(
        "WITH granted AS (SELECT serving FROM node_access WHERE consumer = ?1)
         SELECT r.id, r.created_at, r.domain FROM routes r LEFT JOIN instances i ON i.id = r.instance_id
         WHERE ?2
            OR (r.instance_id IS NULL AND (r.node = ?1 OR r.node IN granted))
            OR (i.node IN granted AND (i.worker_node IS NULL OR i.worker_node IN granted))
         ORDER BY r.id",
    )?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let routes = rows.iter().map(|row| {
        let route = Route {
            id: row.try_get(0)?,
            since: super::time(row, 1)?,
        };
        Ok((route, row.try_get(2)?))
    });
    routes.collect()
}

/// A Process for whoever may read it, with what it and its Instance or node are called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachedProcess {
    pub process: Process,
    pub name: String,
    pub node: uuid::Uuid,
    /// The name of its Instance, or of the node that owns it.
    pub target_name: String,
    /// The slug of the Instance's Project, or the name of the node.
    pub place: String,
}

/// The Processes that node `reader` may read, or all of them without one: the same that a list has for it
/// ([`super::processes::list_readable`]).
pub async fn processes(reader: Option<NodeId>) -> Result<Vec<ReachedProcess>> {
    let rows = sql(concat!(
        "WITH granted AS (SELECT serving FROM node_access WHERE consumer = ?1)
         SELECT p.id, p.instance_id, p.created_at, p.name, n.id, COALESCE(i.name, n.name), COALESCE(j.slug, n.name)
         FROM processes p JOIN nodes n ON n.id = p.node
         LEFT JOIN instances i ON i.id = p.instance_id LEFT JOIN projects j ON j.id = i.project_id
         WHERE ",
        super::processes::readable!("?1"),
        " ORDER BY p.id"
    ))?
    .bind(reader.map(|reader| reader.to_string()))
    .select()
    .await?;
    let processes = rows.iter().map(|row| {
        let node: String = row.try_get(4)?;
        Ok(ReachedProcess {
            process: Process {
                id: row.try_get(0)?,
                instance: row.try_get(1)?,
                since: super::time(row, 2)?,
            },
            name: row.try_get(3)?,
            node: uuid::Uuid::parse_str(&node)
                .map_err(|_| laravel::Error::msg("the identity of a node is unreadable"))?,
            target_name: row.try_get(5)?,
            place: row.try_get(6)?,
        })
    });
    processes.collect()
}

/// What a counted schedule is, for whoever may read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scheduled {
    pub id: uuid::Uuid,
    pub name: String,
    pub target: ScheduleTarget,
    /// The slug of the Project, or the name of the node.
    pub place: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleTarget {
    Node(uuid::Uuid),
    Instance(i64),
    /// The Hub starts its runs itself.
    Project(i64),
}

/// The schedules whose runs node `consumer` may read, of those that have counters of their own: all of the `fleet`, or else those of
/// the Instances that it has a grant to read, and those on itself and on the nodes that it has a grant to. Who reads the runs of a
/// Project schedule needs Hub access, so only the fleet has these.
pub async fn schedules(consumer: NodeId, fleet: bool) -> Result<Vec<Scheduled>> {
    let rows = sql(
        "WITH granted AS (SELECT serving FROM node_access WHERE consumer = ?1),
              counted AS (SELECT label_1 AS id FROM counter_labels WHERE family = 'schedule')
         SELECT s.id, s.name, s.node, s.instance_id, NULL, COALESCE(n.name, p.slug)
         FROM schedules s JOIN counted c ON c.id = s.id LEFT JOIN nodes n ON n.id = s.node
         LEFT JOIN instances i ON i.id = s.instance_id LEFT JOIN projects p ON p.id = i.project_id
         WHERE ?2
            OR s.node = ?1 OR s.node IN granted
            OR (i.node IN granted AND (i.worker_node IS NULL OR i.worker_node IN granted))
         UNION ALL
         SELECT s.id, s.name, NULL, NULL, p.id, p.slug
         FROM project_schedules s JOIN counted c ON c.id = s.id JOIN projects p ON p.id = s.project_id
         WHERE ?2
         ORDER BY 1",
    )?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let id = |text: String| {
        uuid::Uuid::parse_str(&text)
            .map_err(|_| laravel::Error::msg("the identity of a schedule is unreadable"))
    };
    let schedules = rows.iter().map(|row| {
        let target = match (row.try_get(2)?, row.try_get(3)?, row.try_get(4)?) {
            (Some(node), ..) => ScheduleTarget::Node(id(node)?),
            (_, Some(instance), _) => ScheduleTarget::Instance(instance),
            (.., Some(project)) => ScheduleTarget::Project(project),
            _ => return Err(laravel::Error::msg("a schedule has no target")),
        };
        Ok(Scheduled {
            id: id(row.try_get(0)?)?,
            name: row.try_get(1)?,
            target,
            place: row.try_get(5)?,
        })
    });
    schedules.collect()
}

/// A database server that is measured, for whoever may read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseServer {
    pub id: i64,
    pub slug: String,
    pub driver: String,
    pub node: uuid::Uuid,
    pub node_name: String,
    pub since: DateTime<Utc>,
}

/// A database on a [`DatabaseServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedDatabase {
    pub id: i64,
    pub slug: String,
    pub server: i64,
    pub since: DateTime<Utc>,
}

/// The database servers that node `consumer` may read, with every database on them: all of the `fleet`, or else those on itself and on
/// the nodes that it has a grant to. One that is being made or removed is not measured.
pub async fn database_servers(
    consumer: NodeId,
    fleet: bool,
) -> Result<(Vec<DatabaseServer>, Vec<ServedDatabase>)> {
    let servers = sql(
        "SELECT s.id, s.slug, s.driver, n.id, n.name, s.created_at
         FROM database_servers s JOIN nodes n ON n.id = s.node
         WHERE s.status IN ('active', 'transferring')
           AND (?2 OR s.node = ?1 OR s.node IN (SELECT serving FROM node_access WHERE consumer = ?1))
         ORDER BY s.id",
    )?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let servers = servers.iter().map(|row| {
        let node: String = row.try_get(3)?;
        let node = uuid::Uuid::parse_str(&node)
            .map_err(|_| laravel::Error::msg("the identity of a node is unreadable"))?;
        Ok(DatabaseServer {
            id: row.try_get(0)?,
            slug: row.try_get(1)?,
            driver: row.try_get(2)?,
            node,
            node_name: row.try_get(4)?,
            since: super::time(row, 5)?,
        })
    });
    let databases = sql(
        "SELECT d.id, d.slug, d.server_id, d.created_at
         FROM database_connections d JOIN database_servers s ON s.id = d.server_id
         WHERE d.status = 'active' AND s.status IN ('active', 'transferring')
           AND (?2 OR s.node = ?1 OR s.node IN (SELECT serving FROM node_access WHERE consumer = ?1))
         ORDER BY d.id",
    )?
    .bind(consumer.to_string())
    .bind(fleet)
    .select()
    .await?;
    let databases = databases.iter().map(|row| {
        Ok(ServedDatabase {
            id: row.try_get(0)?,
            slug: row.try_get(1)?,
            server: row.try_get(2)?,
            since: super::time(row, 3)?,
        })
    });
    Ok((
        servers.collect::<Result<_>>()?,
        databases.collect::<Result<_>>()?,
    ))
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
