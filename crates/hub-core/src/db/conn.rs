//! Each development Instance's Conn Server (`conn_environments`), the held sessions callers read for it
//! (`conn_held_sessions`), and the sessions of removed nodes still to revoke there (`conn_pending_instance_revocations`).

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::{Deserialize, Serialize};

use super::{Encrypted, Result, encrypt, sql, ts};

/// A development Instance's Conn Server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Environment {
    pub instance_id: i64,
    pub node: String,
    /// The node port its proxy listens on.
    pub port: u16,
    /// Where callers reach it: the node's private address and the port.
    pub url: String,
    /// The id the server reported once it ran.
    pub environment_id: Option<String>,
    /// The node port a macOS `VMPal` Instance's guest Remote Control is forwarded and published on. None for a Linux
    /// Instance and for a VM created before Remote Control had its own port.
    #[serde(skip)]
    pub remote_control_port: Option<u16>,
}

impl Environment {
    /// Where callers reach the guest's Remote Control: the node's private address, as in [`Environment::url`], and
    /// the Remote Control port. None without a Remote Control port.
    pub fn remote_control_url(&self) -> Option<String> {
        let port = self.remote_control_port?;
        let (host, _) = self.url.rsplit_once(':')?;
        Some(format!("{host}:{port}"))
    }
}

fn port_of(value: i64) -> Result<u16> {
    u16::try_from(value).map_err(|_| laravel::Error::msg("stored Conn port out of range"))
}

fn environment(r: &Row) -> Result<Environment> {
    Ok(Environment {
        instance_id: r.try_get(0)?,
        node: r.try_get(1)?,
        port: port_of(r.try_get(2)?)?,
        url: r.try_get(3)?,
        environment_id: r.try_get(4)?,
        remote_control_port: r.try_get::<Option<i64>>(5)?.map(port_of).transpose()?,
    })
}

/// The ports a node serves itself, whatever its Instances reserve: a Mac's Remote Control and device relay, and Remote
/// Control Terminal on Linux and macOS.
const HOST_PORTS: [u16; 3] = [
    orbit_proto::remote_control::HOST_PORT,
    orbit_proto::device_relay::PORT,
    orbit_proto::remote_control::REMOTE_CONTROL_TERMINAL_PORT,
];

/// The next free port of `ports` after `last`, the one the node reserved last, wrapping at the end; `None` when every
/// port is taken (Orbit's upstream port: "the next free port after the Node's last one, wrapping").
pub fn next_port(ports: (u16, u16), used: &[u16], last: Option<u16>) -> Option<u16> {
    let (first, end) = ports;
    let span = u32::from(end) - u32::from(first) + 1;
    let start = match last {
        Some(l) if (first..=end).contains(&l) => u32::from(l) - u32::from(first) + 1,
        _ => 0,
    };
    (0..span)
        .map(|i| u16::try_from(u32::from(first) + (start + i) % span).expect("within the range"))
        // Configured ranges can include the host's own listeners.
        .find(|p| !HOST_PORTS.contains(p) && !used.contains(p))
}

/// Reserves the Instance's server a port on `node` and records the URL at `host`. `None` when the range is full.
pub async fn reserve(
    instance_id: i64,
    node: &str,
    host: &str,
    ports: (u16, u16),
    now: DateTime<Utc>,
) -> Result<Option<Environment>> {
    let used = used_ports(node).await?;
    let Some(port) = next_port(ports, &used, used.last().copied()) else {
        return Ok(None);
    };
    let now = ts(now);
    sql(
        "INSERT INTO conn_environments (instance_id, node, port, url, created_at, updated_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?5)",
    )?
    .bind(instance_id)
    .bind(node)
    .bind(i64::from(port))
    .bind(format!("http://{host}:{port}"))
    .bind(&now)
    .statement()
    .await?;
    get(instance_id).await
}

/// Reserves a second port on `node` for the Remote Control of the macOS `VMPal` Instance whose server
/// [`reserve`] recorded, from the same range and after the node's last reserved port. `None` when the range is full or
/// the Instance has no server record; reserving again for an Instance that holds one answers it.
pub async fn reserve_remote_control(
    instance_id: i64,
    ports: (u16, u16),
    now: DateTime<Utc>,
) -> Result<Option<u16>> {
    let Some(env) = get(instance_id).await? else {
        return Ok(None);
    };
    if let Some(port) = env.remote_control_port {
        return Ok(Some(port));
    }
    let used = used_ports(&env.node).await?;
    let Some(port) = next_port(ports, &used, used.last().copied()) else {
        return Ok(None);
    };
    sql("UPDATE conn_environments SET remote_control_port = ?2, updated_at = ?3 WHERE instance_id = ?1")?
        .bind(instance_id)
        .bind(i64::from(port))
        .bind(ts(now))
        .update()
        .await?;
    Ok(Some(port))
}

/// The port the next server on `node` gets, without reserving it.
pub async fn free_port(node: &str, ports: (u16, u16)) -> Result<Option<u16>> {
    let used = used_ports(node).await?;
    Ok(next_port(ports, &used, used.last().copied()))
}

/// Includes reservations made before the allocator excluded the host's own ports.
pub async fn port_reserved(node: &str, port: u16) -> Result<bool> {
    Ok(used_ports(node).await?.contains(&port))
}

/// The ports reserved on `node`, oldest first: the servers' ports, their Remote Control ports and those a transfer holds
/// there. An Instance's Remote Control port follows its server's.
async fn used_ports(node: &str) -> Result<Vec<u16>> {
    sql(
        "SELECT port, created_at, instance_id, 0 FROM conn_environments WHERE node = (SELECT id FROM nodes WHERE name = ?1)
         UNION ALL
         SELECT remote_control_port, created_at, instance_id, 1 FROM conn_environments
             WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND remote_control_port IS NOT NULL
         UNION ALL
         SELECT port, created_at, instance_id, 0 FROM conn_port_reservations WHERE node = (SELECT id FROM nodes WHERE name = ?1)
         ORDER BY 2, 3, 4",
    )?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| port_of(r.try_get(0)?))
    .collect()
}

/// Holds `port` on `node` for the Instance's transfer, outside `conn_environments`, so no other server takes it.
/// `false` when another Instance's server or transfer holds it; holding it again for the same Instance is a no-op.
pub async fn hold_port(
    instance_id: i64,
    node: &str,
    port: u16,
    now: DateTime<Utc>,
) -> Result<bool> {
    let taken = sql("SELECT 1 FROM conn_environments
             WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND (port = ?2 OR remote_control_port = ?2) AND instance_id != ?3")?
    .bind(node)
    .bind(i64::from(port))
    .bind(instance_id)
    .select_one()
    .await?
    .is_some();
    if taken {
        return Ok(false);
    }
    sql(
        "INSERT INTO conn_port_reservations (node, port, instance_id, created_at)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4) ON CONFLICT (node, port) DO NOTHING",
    )?
    .bind(node)
    .bind(i64::from(port))
    .bind(instance_id)
    .bind(ts(now))
    .statement()
    .await?;
    let holder: Option<i64> =
        sql("SELECT instance_id FROM conn_port_reservations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND port = ?2")?
            .bind(node)
            .bind(i64::from(port))
            .select_one()
            .await?
            .map(|r| r.try_get(0))
            .transpose()?;
    Ok(holder == Some(instance_id))
}

/// Lets go of the port the Instance's transfer held on `node`.
pub async fn release_port(instance_id: i64, node: &str, port: u16) -> Result<()> {
    sql("DELETE FROM conn_port_reservations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND port = ?2 AND instance_id = ?3")?
        .bind(node)
        .bind(i64::from(port))
        .bind(instance_id)
        .statement()
        .await?;
    Ok(())
}

/// Lets go of every port the Instance's transfers held.
pub async fn release_ports(instance_id: i64) -> Result<()> {
    sql("DELETE FROM conn_port_reservations WHERE instance_id = ?1")?
        .bind(instance_id)
        .statement()
        .await?;
    Ok(())
}

/// Lets go of every port any transfer held on `node`.
pub async fn release_node_ports(node: &str) -> Result<()> {
    sql("DELETE FROM conn_port_reservations WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .statement()
        .await?;
    Ok(())
}

/// Releases any transfer port reservations targeting a node that no longer exists.
pub async fn release_orphaned_node_ports() -> Result<()> {
    sql("DELETE FROM conn_port_reservations WHERE node NOT IN (SELECT id FROM nodes)")?
        .statement()
        .await?;
    Ok(())
}

/// The ports the Instance's transfers hold, as `(node, port)`.
pub async fn held_ports(instance_id: i64) -> Result<Vec<(String, u16)>> {
    sql("SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node), port FROM conn_port_reservations WHERE instance_id = ?1 ORDER BY COALESCE((SELECT name FROM node_names WHERE id = node), node), port")?
        .bind(instance_id)
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok((
                r.try_get(0)?,
                u16::try_from(r.try_get::<i64>(1)?)
                    .map_err(|_| laravel::Error::msg("stored Conn port out of range"))?,
            ))
        })
        .collect()
}

/// Moves the Instance's server record to `port` on `node`, as a transfer moves its container. Fails when the port is
/// taken there. A Remote Control port is a port of the old node, so it goes; only a Linux Instance is transferred.
pub async fn relocate(
    instance_id: i64,
    node: &str,
    host: &str,
    port: u16,
    now: DateTime<Utc>,
) -> Result<()> {
    sql(
        "UPDATE conn_environments SET node = (SELECT id FROM nodes WHERE name = ?2), port = ?3, url = ?4, remote_control_port = NULL, updated_at = ?5
         WHERE instance_id = ?1",
    )?
        .bind(instance_id)
        .bind(node)
        .bind(i64::from(port))
        .bind(format!("http://{host}:{port}"))
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn get(instance_id: i64) -> Result<Option<Environment>> {
    sql("SELECT instance_id, COALESCE((SELECT name FROM node_names WHERE id = node), node), port, url, environment_id, remote_control_port FROM conn_environments WHERE instance_id = ?1")?
        .bind(instance_id)
        .select_one()
        .await?
        .as_ref()
        .map(environment)
        .transpose()
}

/// The server whose environment id is `id`.
pub async fn by_environment(id: &str) -> Result<Option<Environment>> {
    sql("SELECT instance_id, COALESCE((SELECT name FROM node_names WHERE id = node), node), port, url, environment_id, remote_control_port FROM conn_environments WHERE environment_id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(environment)
        .transpose()
}

/// Records the environment id the server reported.
pub async fn set_environment_id(instance_id: i64, id: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_environments SET environment_id = ?2, updated_at = ?3 WHERE instance_id = ?1",
    )?
    .bind(instance_id)
    .bind(id)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

// ---- held sessions ----

/// The states of a held session.
pub mod status {
    pub const ISSUING: &str = "issuing";
    pub const HELD: &str = "held";
    pub const REVOKING: &str = "revoking";
}

/// One session a consumer node holds on an Instance's server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub id: i64,
    pub instance_id: i64,
    pub consumer: String,
    pub subject: String,
    pub status: String,
    /// The server's id of the session, once issued.
    pub session_id: Option<String>,
    /// The bearer token, once issued. A secret: shown only to its consumer, never logged.
    pub token: Option<String>,
}

fn held(r: &Row) -> Result<Held> {
    Ok(Held {
        id: r.try_get(0)?,
        instance_id: r.try_get(1)?,
        consumer: r.try_get(2)?,
        subject: r.try_get(3)?,
        status: r.try_get(4)?,
        session_id: r.try_get(5)?,
        token: r
            .try_get::<Option<Encrypted<String>>>(6)?
            .map(Encrypted::into_inner),
    })
}

/// The consumer's open session on the Instance: `issuing` or `held`.
pub async fn open(instance_id: i64, consumer: &str) -> Result<Option<Held>> {
    sql("SELECT id, instance_id, (SELECT name FROM nodes WHERE id = consumer), subject, status, session_id, token FROM conn_held_sessions
         WHERE instance_id = ?1 AND consumer = (SELECT id FROM nodes WHERE name = ?2) AND status IN ('issuing', 'held')")?
    .bind(instance_id)
    .bind(consumer)
    .select_one()
    .await?
    .as_ref()
    .map(held)
    .transpose()
}

pub async fn get_held(id: i64) -> Result<Option<Held>> {
    sql("SELECT id, instance_id, (SELECT name FROM nodes WHERE id = consumer), subject, status, session_id, token FROM conn_held_sessions WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(held)
        .transpose()
}

/// Records a session the Hub is about to issue under `subject`.
pub async fn insert_issuing(
    instance_id: i64,
    consumer: &str,
    subject: &str,
    now: DateTime<Utc>,
) -> Result<i64> {
    let now = ts(now);
    sql("INSERT INTO conn_held_sessions (instance_id, consumer, subject, status, created_at, updated_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?5) RETURNING id")?
    .bind(instance_id)
    .bind(consumer)
    .bind(subject)
    .bind(status::ISSUING)
    .bind(&now)
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))
}

/// Records the issued session on an `issuing` row. False when the row is no longer issuing: the consumer's access ended
/// meanwhile, so the row only learns the session's id, to revoke it.
pub async fn set_held(id: i64, session_id: &str, token: &str, now: DateTime<Utc>) -> Result<bool> {
    let changed = sql(
        "UPDATE conn_held_sessions SET status = ?2, session_id = ?3, token = ?4, updated_at = ?5
         WHERE id = ?1 AND status = ?6",
    )?
    .bind(id)
    .bind(status::HELD)
    .bind(session_id)
    .bind(&encrypt(token.to_owned()).await?)
    .bind(ts(now))
    .bind(status::ISSUING)
    .update()
    .await?;
    if changed == 0 {
        sql("UPDATE conn_held_sessions SET session_id = ?2, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(session_id)
            .bind(ts(now))
            .update()
            .await?;
    }
    Ok(changed > 0)
}

pub async fn delete_held(ids: &[i64]) -> Result<()> {
    for id in ids {
        sql("DELETE FROM conn_held_sessions WHERE id = ?1")?
            .bind(*id)
            .delete()
            .await?;
    }
    Ok(())
}

/// One open session turns `revoking` and loses its token: its hold failed, so whatever the server issued goes.
pub async fn mark_held_revoking(id: i64, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_held_sessions SET status = ?2, token = NULL, updated_at = ?3
         WHERE id = ?1 AND status IN ('issuing', 'held')",
    )?
    .bind(id)
    .bind(status::REVOKING)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// The running `conn.session_hold` Operation of row `held`.
pub async fn hold_operation(held: i64) -> Result<Option<String>> {
    sql(
        "SELECT id FROM operations WHERE status = 'running' AND kind = 'conn.session_hold'
         AND json_extract(params, '$.held_id') = ?1",
    )?
    .bind(held)
    .scalar()
    .await
}

/// Every open session of `consumer` on Instances and host Conn Servers of `serving` turns `revoking` and loses its
/// token, so the Hub never hands it out again.
pub async fn mark_revoking(consumer: &str, serving: &str, now: DateTime<Utc>) -> Result<()> {
    let ts_now = ts(now);
    sql(
        "UPDATE conn_held_sessions SET status = ?3, token = NULL, updated_at = ?4
         WHERE consumer = (SELECT id FROM nodes WHERE name = ?1) AND status IN ('issuing', 'held')
           AND instance_id IN (SELECT id FROM instances WHERE node = (SELECT id FROM nodes WHERE name = ?2))",
    )?
    .bind(consumer)
    .bind(serving)
    .bind(status::REVOKING)
    .bind(&ts_now)
    .update()
    .await?;
    mark_node_revoking(consumer, serving, now).await?;
    Ok(())
}

/// One tracked Conn Server session, with only the fields needed to revoke it.
#[derive(Debug, Deserialize, Serialize)]
pub struct Revocation {
    pub id: i64,
    pub subject: String,
    /// The row is in `conn_pending_instance_revocations`, not `conn_held_sessions`. A transfer recorded before that
    /// table existed names none.
    #[serde(default)]
    pub deferred: bool,
}

/// Open sessions to check against the receiving node's grants before a transfer publishes the server.
pub async fn open_consumers(instance_id: i64) -> Result<Vec<(i64, String)>> {
    sql(
        "SELECT id, (SELECT name FROM nodes WHERE id = consumer) FROM conn_held_sessions
         WHERE instance_id = ?1 AND status IN ('issuing', 'held') ORDER BY id",
    )?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Every subject still to revoke on the Instance's server, also those of removed nodes: before the Instance is recorded
/// awake, or before a transfer publishes the server.
pub async fn transfer_revocations(instance_id: i64) -> Result<Vec<Revocation>> {
    sql(
        "SELECT id, subject, 0 AS deferred FROM conn_held_sessions
         WHERE instance_id = ?1 AND status = 'revoking'
         UNION ALL
         SELECT id, subject, 1 AS deferred FROM conn_pending_instance_revocations WHERE instance_id = ?1
         ORDER BY deferred, id",
    )?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Revocation {
            id: r.try_get(0)?,
            subject: r.try_get(1)?,
            deferred: r.try_get::<i64>(2)? != 0,
        })
    })
    .collect()
}

/// Moves the `revoking` sessions `ids` of an asleep Instance to `conn_pending_instance_revocations`, so they outlive
/// their consumer's node. The caller holds the Instance, so no wake can record it awake without them.
pub async fn defer_instance_revocations(
    instance_id: i64,
    ids: &[i64],
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    super::transaction(async |_| {
        for id in ids {
            sql(
                "INSERT OR IGNORE INTO conn_pending_instance_revocations (instance_id, subject, created_at)
                 SELECT instance_id, subject, ?3 FROM conn_held_sessions
                 WHERE id = ?1 AND instance_id = ?2 AND status = 'revoking'",
            )?
            .bind(*id)
            .bind(instance_id)
            .bind(&now)
            .insert()
            .await?;
            sql("DELETE FROM conn_held_sessions WHERE id = ?1 AND instance_id = ?2 AND status = 'revoking'")?
                .bind(*id)
                .bind(instance_id)
                .delete()
                .await?;
        }
        Ok(())
    })
    .await
}

/// Forgets confirmed revocations, each in the table it came from.
pub async fn delete_revocations(revocations: &[Revocation]) -> Result<()> {
    for revocation in revocations {
        let statement = if revocation.deferred {
            "DELETE FROM conn_pending_instance_revocations WHERE id = ?1"
        } else {
            "DELETE FROM conn_held_sessions WHERE id = ?1"
        };
        sql(statement)?.bind(revocation.id).delete().await?;
    }
    Ok(())
}

/// The Instances with a subject still to revoke, deferred or not.
pub async fn instances_with_pending_revocations() -> Result<Vec<i64>> {
    sql(
        "SELECT instance_id FROM conn_held_sessions WHERE status = 'revoking'
         UNION
         SELECT instance_id FROM conn_pending_instance_revocations ORDER BY 1",
    )?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// Every Conn access edge using a node as either consumer or serving host (Instances and host Conn Servers).
pub async fn identity_session_edges(node: &str) -> Result<Vec<(String, String)>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = consumer), (SELECT name FROM nodes WHERE id = serving) FROM (
             SELECT s.consumer AS consumer, i.node AS serving
             FROM conn_held_sessions s JOIN instances i ON i.id = s.instance_id
             WHERE s.consumer = (SELECT id FROM nodes WHERE name = ?1) OR i.node = (SELECT id FROM nodes WHERE name = ?1)
             UNION
             SELECT s.consumer AS consumer, s.node AS serving
             FROM conn_node_held_sessions s
             WHERE s.consumer = (SELECT id FROM nodes WHERE name = ?1) OR s.node = (SELECT id FROM nodes WHERE name = ?1)
         ) ORDER BY 1, 2")?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// The Instances of `serving` on whose server `consumer` still has sessions to revoke.
pub async fn revoking_instances(consumer: &str, serving: &str) -> Result<Vec<i64>> {
    sql("SELECT DISTINCT s.instance_id FROM conn_held_sessions s JOIN instances i ON i.id = s.instance_id
         WHERE s.consumer = (SELECT id FROM nodes WHERE name = ?1) AND i.node = (SELECT id FROM nodes WHERE name = ?2) AND s.status = 'revoking' ORDER BY s.instance_id")?
    .bind(consumer)
    .bind(serving)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// The sessions of `consumer` to revoke on the Instance's server.
pub async fn revoking(instance_id: i64, consumer: &str) -> Result<Vec<Held>> {
    sql("SELECT id, instance_id, (SELECT name FROM nodes WHERE id = consumer), subject, status, session_id, token FROM conn_held_sessions
         WHERE instance_id = ?1 AND consumer = (SELECT id FROM nodes WHERE name = ?2) AND status = 'revoking' ORDER BY id")?
    .bind(instance_id)
    .bind(consumer)
    .select()
    .await?
    .iter()
    .map(held)
    .collect()
}

// ---- host node Conn Server environments & held sessions ----

/// A host Node's registered Conn Server (e.g. `nick`, `mini`, `beast`, `agent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeEnvironment {
    pub node: String,
    pub environment_id: String,
    pub label: String,
    pub url: String,
    /// Admin bearer session minted by the host server (`label = "Orbit Hub"`), encrypted at rest.
    pub admin_session: String,
    pub admin_session_expires_at: Option<String>,
    pub is_primary_agent: bool,
}

fn node_environment(r: &Row) -> Result<NodeEnvironment> {
    Ok(NodeEnvironment {
        node: r.try_get(0)?,
        environment_id: r.try_get(1)?,
        label: r.try_get(2)?,
        url: r.try_get(3)?,
        admin_session: r.try_get::<Encrypted<String>>(4)?.into_inner(),
        admin_session_expires_at: r.try_get(5)?,
        is_primary_agent: r.try_get::<i64>(6)? != 0,
    })
}

/// Public summary of a host Node's Conn Server (omitting the encrypted `admin_session`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeEnvironmentSummary {
    pub node: String,
    pub environment_id: String,
    pub label: String,
    pub url: String,
    pub is_primary_agent: bool,
}

fn node_environment_summary(r: &Row) -> Result<NodeEnvironmentSummary> {
    Ok(NodeEnvironmentSummary {
        node: r.try_get(0)?,
        environment_id: r.try_get(1)?,
        label: r.try_get(2)?,
        url: r.try_get(3)?,
        is_primary_agent: r.try_get::<i64>(4)? != 0,
    })
}

/// Resolves the serving node of any registered Conn environment (Instance or host Node).
pub async fn serving_node(environment_id: &str) -> Result<Option<String>> {
    if let Some(env) = by_environment(environment_id).await? {
        return Ok(Some(env.node));
    }
    sql("SELECT (SELECT name FROM nodes WHERE id = node) FROM conn_node_environments WHERE environment_id = ?1")?
        .bind(environment_id)
        .scalar()
        .await
}

pub async fn node_env(node: &str) -> Result<Option<NodeEnvironment>> {
    sql(
        "SELECT (SELECT name FROM nodes WHERE id = node), environment_id, label, url, admin_session, admin_session_expires_at, is_primary_agent
         FROM conn_node_environments WHERE node = (SELECT id FROM nodes WHERE name = ?1)",
    )?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(node_environment)
    .transpose()
}

pub async fn node_env_by_environment(id: &str) -> Result<Option<NodeEnvironment>> {
    sql(
        "SELECT (SELECT name FROM nodes WHERE id = node), environment_id, label, url, admin_session, admin_session_expires_at, is_primary_agent
         FROM conn_node_environments WHERE environment_id = ?1",
    )?
    .bind(id)
    .select_one()
    .await?
    .as_ref()
    .map(node_environment)
    .transpose()
}

pub async fn node_env_summary(node: &str) -> Result<Option<NodeEnvironmentSummary>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node), environment_id, label, url, is_primary_agent
         FROM conn_node_environments WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
    .bind(node)
    .select_one()
    .await?
    .as_ref()
    .map(node_environment_summary)
    .transpose()
}

pub async fn list_node_env_summaries() -> Result<Vec<NodeEnvironmentSummary>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node), environment_id, label, url, is_primary_agent
         FROM conn_node_environments ORDER BY (SELECT name FROM nodes WHERE id = node)")?
    .select()
    .await?
    .iter()
    .map(node_environment_summary)
    .collect()
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_node_env(
    node: &str,
    environment_id: &str,
    label: &str,
    url: &str,
    admin_session: &str,
    admin_session_expires_at: Option<&str>,
    is_primary_agent: Option<bool>,
    now: DateTime<Utc>,
) -> Result<NodeEnvironment> {
    let existing = node_env(node).await?;
    let primary = is_primary_agent.unwrap_or_else(|| {
        existing
            .as_ref()
            .is_some_and(|current| current.is_primary_agent)
    });
    let ts_now = ts(now);
    if primary {
        sql(
            "UPDATE conn_node_environments SET is_primary_agent = 0, updated_at = ?2
             WHERE node IS NOT (SELECT id FROM nodes WHERE name = ?1) AND is_primary_agent = 1",
        )?
        .bind(node)
        .bind(&ts_now)
        .update()
        .await?;
    }
    let encrypted = encrypt(admin_session.to_owned()).await?;
    let primary_int = i64::from(primary);
    if let Some(current) = &existing {
        // A new environment_id is a new server. The caller revoked the old server's sessions first; a row left is one
        // the old server never confirmed gone, so the replacement refuses rather than forget it.
        if current.environment_id != environment_id
            && sql("SELECT EXISTS (SELECT 1 FROM conn_node_held_sessions WHERE node = (SELECT id FROM nodes WHERE name = ?1))")?
                .bind(node)
                .scalar::<i64>()
                .await?
                .unwrap_or(0)
                > 0
        {
            return Err(laravel::Error::msg(
                "the replaced Conn Server still has held sessions to revoke",
            ));
        }
        sql("UPDATE conn_node_environments
             SET environment_id = ?2, label = ?3, url = ?4, admin_session = ?5,
                 admin_session_expires_at = ?6, is_primary_agent = ?7, updated_at = ?8
             WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .bind(environment_id)
        .bind(label)
        .bind(url)
        .bind(&encrypted)
        .bind(admin_session_expires_at)
        .bind(primary_int)
        .bind(&ts_now)
        .update()
        .await?;
    } else {
        sql("INSERT INTO conn_node_environments
                 (node, environment_id, label, url, admin_session, admin_session_expires_at,
                  is_primary_agent, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)")?
        .bind(node)
        .bind(environment_id)
        .bind(label)
        .bind(url)
        .bind(&encrypted)
        .bind(admin_session_expires_at)
        .bind(primary_int)
        .bind(&ts_now)
        .statement()
        .await?;
    }
    node_env(node)
        .await?
        .ok_or_else(|| laravel::Error::msg("upserted conn_node_environments row missing"))
}

/// Deletes `node`'s Conn Server record only while it is still `environment_id`, so a request that read an older
/// registration never deletes a newer one.
pub async fn delete_node_env(node: &str, environment_id: &str) -> Result<bool> {
    let deleted =
        sql("DELETE FROM conn_node_environments WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND environment_id = ?2")?
            .bind(node)
            .bind(environment_id)
            .delete()
            .await?;
    Ok(deleted > 0)
}

/// One session a consumer node holds on a host Node's Conn Server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHeld {
    pub id: i64,
    pub node: String,
    pub consumer: String,
    pub label: String,
    pub status: String,
    pub session_id: Option<String>,
    pub token: Option<String>,
    /// `orbit-held-<32 lowercase hex>`, chosen before the Orbit Agent issues it. `None` only on a row issued over HTTP
    /// before subjects were recorded.
    pub subject: Option<String>,
}

fn node_held(r: &Row) -> Result<NodeHeld> {
    Ok(NodeHeld {
        id: r.try_get(0)?,
        node: r.try_get(1)?,
        consumer: r.try_get(2)?,
        label: r.try_get(3)?,
        status: r.try_get(4)?,
        session_id: r.try_get(5)?,
        token: r
            .try_get::<Option<Encrypted<String>>>(6)?
            .map(Encrypted::into_inner),
        subject: r.try_get(7)?,
    })
}

pub async fn open_node_held(node: &str, consumer: &str) -> Result<Option<NodeHeld>> {
    sql(
        "SELECT id, (SELECT name FROM nodes WHERE id = node), (SELECT name FROM nodes WHERE id = consumer), label, status, session_id, token, subject
         FROM conn_node_held_sessions
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND consumer = (SELECT id FROM nodes WHERE name = ?2) AND status IN ('issuing', 'held')",
    )?
    .bind(node)
    .bind(consumer)
    .select_one()
    .await?
    .as_ref()
    .map(node_held)
    .transpose()
}

/// Records an `issuing` host Node held session under `subject`, which every retry of its issue reuses.
pub async fn insert_node_issuing(
    node: &str,
    consumer: &str,
    label: &str,
    subject: &str,
    now: DateTime<Utc>,
) -> Result<i64> {
    let ts_now = ts(now);
    sql(
        "INSERT INTO conn_node_held_sessions (node, consumer, label, subject, status, created_at, updated_at)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?6, ?6) RETURNING id",
    )?
    .bind(node)
    .bind(consumer)
    .bind(label)
    .bind(subject)
    .bind(status::ISSUING)
    .bind(&ts_now)
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))
}

pub async fn set_node_held(
    id: i64,
    session_id: &str,
    token: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let ts_now = ts(now);
    let changed = sql("UPDATE conn_node_held_sessions
         SET status = ?2, session_id = ?3, token = ?4, updated_at = ?5
         WHERE id = ?1 AND status = ?6")?
    .bind(id)
    .bind(status::HELD)
    .bind(session_id)
    .bind(&encrypt(token.to_owned()).await?)
    .bind(&ts_now)
    .bind(status::ISSUING)
    .update()
    .await?;
    if changed == 0 {
        sql("UPDATE conn_node_held_sessions SET session_id = ?2, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(session_id)
            .bind(&ts_now)
            .update()
            .await?;
    }
    Ok(changed > 0)
}

pub async fn mark_node_held_revoking(id: i64, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_node_held_sessions SET status = ?2, token = NULL, updated_at = ?3
         WHERE id = ?1 AND status IN ('issuing', 'held')",
    )?
    .bind(id)
    .bind(status::REVOKING)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn mark_node_revoking(consumer: &str, serving: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_node_held_sessions SET status = ?3, token = NULL, updated_at = ?4
         WHERE consumer = (SELECT id FROM nodes WHERE name = ?1) AND node = (SELECT id FROM nodes WHERE name = ?2) AND status IN ('issuing', 'held')",
    )?
    .bind(consumer)
    .bind(serving)
    .bind(status::REVOKING)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn mark_all_node_sessions_revoking(serving: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_node_held_sessions SET status = ?2, token = NULL, updated_at = ?3
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status IN ('issuing', 'held')",
    )?
    .bind(serving)
    .bind(status::REVOKING)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn revoking_node_sessions(consumer: &str, serving: &str) -> Result<Vec<NodeHeld>> {
    sql(
        "SELECT id, (SELECT name FROM nodes WHERE id = node), (SELECT name FROM nodes WHERE id = consumer), label, status, session_id, token, subject
         FROM conn_node_held_sessions
         WHERE consumer = (SELECT id FROM nodes WHERE name = ?1) AND node = (SELECT id FROM nodes WHERE name = ?2) AND status = 'revoking' ORDER BY id",
    )?
    .bind(consumer)
    .bind(serving)
    .select()
    .await?
    .iter()
    .map(node_held)
    .collect()
}

pub async fn revoking_node_edges() -> Result<Vec<(String, String)>> {
    sql("SELECT DISTINCT (SELECT name FROM nodes WHERE id = consumer), (SELECT name FROM nodes WHERE id = node) FROM conn_node_held_sessions
         WHERE status = 'revoking' ORDER BY 1, 2")?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

pub async fn all_node_sessions_for_serving(serving: &str) -> Result<Vec<NodeHeld>> {
    sql(
        "SELECT id, (SELECT name FROM nodes WHERE id = node), (SELECT name FROM nodes WHERE id = consumer), label, status, session_id, token, subject
         FROM conn_node_held_sessions
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY id",
    )?
    .bind(serving)
    .select()
    .await?
    .iter()
    .map(node_held)
    .collect()
}

pub async fn delete_node_held(ids: &[i64]) -> Result<()> {
    for id in ids {
        sql("DELETE FROM conn_node_held_sessions WHERE id = ?1")?
            .bind(*id)
            .delete()
            .await?;
    }
    Ok(())
}

/// Whether every extension took the observation `event` that `node` made of the Instance.
pub async fn observation_taken(node: &str, instance_id: u64, event: &str) -> Result<bool> {
    let Ok(instance) = i64::try_from(instance_id) else {
        return Ok(false);
    };
    let known = sql(
        "SELECT 1 FROM conn_observations_taken WHERE instance_id = ?1
             AND node = (SELECT id FROM nodes WHERE name = ?2) AND digest = ?3",
    )?
    .bind(instance)
    .bind(node)
    .bind(event)
    .scalar::<i64>()
    .await?;
    Ok(known.is_some())
}

/// Notes that they did, for as long as the Instance exists: an agent that starts anew tells every thread it follows again,
/// however old. No extension gets one of an Instance that the Hub does not record, so there is nothing to note then.
pub async fn take_observation(node: &str, instance_id: u64, event: &str) -> Result<()> {
    let Ok(instance) = i64::try_from(instance_id) else {
        return Ok(());
    };
    sql(
        "INSERT INTO conn_observations_taken (instance_id, node, digest, taken_at)
         SELECT i.id, n.id, ?3, ?4 FROM instances i, nodes n WHERE i.id = ?1 AND n.name = ?2
         ON CONFLICT DO NOTHING",
    )?
    .bind(instance)
    .bind(node)
    .bind(event)
    .bind(ts(Utc::now()))
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, instances as idb};

    /// Ids of the two tables overlap, so each revocation is forgotten in its own. One a transfer recorded before
    /// deferral existed is a held session's.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_revocation_is_forgotten_in_the_table_it_came_from() {
        let now = Utc::now();
        db::insert_node("a", "10.9.0.5", &[], now).await.unwrap();
        let id = crate::testing::instance_on("a", "shop", "laravel-app", idb::status::ACTIVE).await;
        let mut held = Vec::new();
        for subject in ["orbit-held-one", "orbit-held-two", "orbit-held-open"] {
            held.push(insert_issuing(id, "a", subject, now).await.unwrap());
            if subject != "orbit-held-open" {
                mark_held_revoking(*held.last().unwrap(), now)
                    .await
                    .unwrap();
            }
        }
        // The open session is not revoking, so it stays where it is.
        defer_instance_revocations(id, &[held[0], held[2]], now)
            .await
            .unwrap();
        assert!(get_held(held[2]).await.unwrap().is_some());
        let left = async || {
            transfer_revocations(id)
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.id, r.subject, r.deferred))
                .collect::<Vec<_>>()
        };
        let two = (held[1], "orbit-held-two".to_owned(), false);
        let one = (1, "orbit-held-one".to_owned(), true);
        assert_eq!(left().await, [two.clone(), one.clone()]);
        assert_eq!(instances_with_pending_revocations().await.unwrap(), [id]);

        let recorded = |value| serde_json::from_value::<Vec<Revocation>>(value).unwrap();
        // Row 1 of the held sessions is gone already; the deferred row 1 stays.
        delete_revocations(&recorded(
            serde_json::json!([{"id": 1, "subject": "orbit-held-one"}]),
        ))
        .await
        .unwrap();
        assert_eq!(left().await, [two.clone(), one]);
        let deferred = serde_json::json!(transfer_revocations(id).await.unwrap()[1..]);
        delete_revocations(&recorded(deferred)).await.unwrap();
        assert_eq!(left().await, [two]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_moved_server_takes_its_new_port_and_frees_the_old_one() {
        db::insert_node("a", "10.9.0.5", &[], Utc::now())
            .await
            .unwrap();
        db::insert_node("b", "10.9.0.6", &[], Utc::now())
            .await
            .unwrap();
        let id = crate::testing::instance_on("a", "shop", "laravel-app", idb::status::ACTIVE).await;
        let ports = (4800, 4801);
        reserve(id, "a", "10.9.0.5", ports, Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(free_port("a", ports).await.unwrap(), Some(4801));
        assert_eq!(free_port("b", ports).await.unwrap(), Some(4800));
        relocate(id, "b", "10.9.0.6", 4800, Utc::now())
            .await
            .unwrap();
        let moved = get(id).await.unwrap().unwrap();
        assert_eq!(
            (moved.node.as_str(), moved.port, moved.url.as_str()),
            ("b", 4800, "http://10.9.0.6:4800")
        );
        assert_eq!(free_port("a", ports).await.unwrap(), Some(4800));
        // A port another server holds on the node is refused.
        let other =
            crate::testing::instance_on("a", "blog", "laravel-app", idb::status::ACTIVE).await;
        reserve(other, "a", "10.9.0.5", ports, Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(
            relocate(id, "a", "10.9.0.5", 4800, Utc::now())
                .await
                .is_err()
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_a_vm_reserves_a_second_port_beside_its_conn_port() {
        db::insert_node("mac", "10.9.0.7", &[], Utc::now())
            .await
            .unwrap();
        let ports = (4800, 4803);
        let vm =
            crate::testing::instance_on("mac", "shop", "laravel-app", idb::status::ACTIVE).await;
        // No server record yet: nothing to attach a Remote Control port to.
        assert_eq!(
            reserve_remote_control(vm, ports, Utc::now()).await.unwrap(),
            None
        );
        let env = reserve(vm, "mac", "10.9.0.7", ports, Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((env.port, env.remote_control_port), (4800, None));
        assert_eq!(env.remote_control_url(), None);
        assert_eq!(
            reserve_remote_control(vm, ports, Utc::now()).await.unwrap(),
            Some(4801)
        );
        // Reserving again answers the same port.
        assert_eq!(
            reserve_remote_control(vm, ports, Utc::now()).await.unwrap(),
            Some(4801)
        );
        let env = get(vm).await.unwrap().unwrap();
        assert_eq!((env.port, env.remote_control_port), (4800, Some(4801)));
        assert_eq!(env.url, "http://10.9.0.7:4800");
        assert_eq!(
            env.remote_control_url().as_deref(),
            Some("http://10.9.0.7:4801")
        );
        // The Instance view never shows the port: the field is not serialized.
        assert!(
            serde_json::to_value(&env)
                .unwrap()
                .get("remote_control_port")
                .is_none()
        );

        // The next server on the node takes neither port, and no transfer can hold the Remote Control port.
        assert_eq!(free_port("mac", ports).await.unwrap(), Some(4802));
        let other =
            crate::testing::instance_on("mac", "blog", "laravel-app", idb::status::ACTIVE).await;
        assert!(!hold_port(other, "mac", 4801, Utc::now()).await.unwrap());
        let next = reserve(other, "mac", "10.9.0.7", ports, Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.port, 4802);
        assert_eq!(
            reserve_remote_control(other, ports, Utc::now())
                .await
                .unwrap(),
            Some(4803)
        );
        // The range is full: a third VM gets no Remote Control port.
        let third =
            crate::testing::instance_on("mac", "docs", "laravel-app", idb::status::ACTIVE).await;
        assert_eq!(
            reserve(third, "mac", "10.9.0.7", ports, Utc::now())
                .await
                .unwrap(),
            None
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_an_old_single_port_record_still_loads() {
        db::insert_node("mac", "10.9.0.7", &[], Utc::now())
            .await
            .unwrap();
        let vm =
            crate::testing::instance_on("mac", "shop", "laravel-app", idb::status::ACTIVE).await;
        // A record written before the column existed: only its Conn port.
        sql("INSERT INTO conn_environments (instance_id, node, port, url, environment_id, created_at, updated_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = 'mac'), 4800, 'http://10.9.0.7:4800', 'env-old', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z')")
        .unwrap()
        .bind(vm)
        .statement()
        .await
        .unwrap();
        let env = get(vm).await.unwrap().unwrap();
        assert_eq!(env.port, 4800);
        assert_eq!(env.remote_control_port, None);
        assert_eq!(env.remote_control_url(), None);
        assert_eq!(by_environment("env-old").await.unwrap(), Some(env));
    }

    #[test]
    fn the_next_port_follows_the_last_and_wraps() {
        assert_eq!(next_port((3800, 3802), &[], None), Some(3800));
        assert_eq!(next_port((3800, 3802), &[3800], Some(3800)), Some(3801));
        // After the last one, wrapping, skipping the ones in use.
        assert_eq!(
            next_port((3800, 3802), &[3800, 3802], Some(3802)),
            Some(3801)
        );
        // A freed lower port is not reused before the range wraps.
        assert_eq!(next_port((3800, 3802), &[3801], Some(3801)), Some(3802));
        assert_eq!(
            next_port((3800, 3802), &[3800, 3801, 3802], Some(3801)),
            None
        );
        assert_eq!(next_port((4800, 4800), &[], Some(3900)), Some(4800));
        // The node's own Terminal port is no server's, whatever the configured range.
        assert_eq!(next_port((7297, 7297), &[], None), None);
        assert_eq!(next_port((7296, 7298), &[7296], Some(7296)), Some(7298));
    }
}
