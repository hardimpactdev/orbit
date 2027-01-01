//! SQLite state (WAL mode) and the queries the Hub runs, on laravel-rust's default
//! connection. Every function joins the caller's [`transaction`] when there is one.

use chrono::{DateTime, Utc};
use laravel::crypt::Encryptable;
pub use laravel::crypt::Encrypted;
use laravel::db::{Query, Row};
use orbit_extension::insights::FinishedPlace;
use serde::Serialize;
use uuid::Uuid;

use crate::node_id::NodeId;
use crate::realtime::{self, Record};

pub mod access;
pub mod actions;
pub mod activities;
pub mod address_waits;
pub mod annotation_assets;
pub mod annotations;
pub mod broker;
pub mod bus_access;
pub mod capacity;
pub mod clusters;
pub mod conn;
pub mod counters;
pub mod create_failures;
pub mod databases;
pub mod deployments;
pub mod egress;
pub mod extensions;
pub mod firewall;
pub mod github;
pub mod github_auth;
pub mod held_paths;
pub mod hub_key;
pub mod hub_names;
pub mod hub_rename;
pub mod idempotency;
pub mod instances;
pub(crate) mod kept_access;
pub(crate) mod listener_history;
pub mod nats_user;
pub mod nested_fleets;
pub mod node_ids;
pub mod node_removal;
pub mod node_services;
pub mod node_settings;
pub mod node_wire;
pub mod order_transports;
pub mod pki;
pub mod processes;
pub mod projects;
pub mod provider_approval;
pub mod pull_requests;
pub mod replicas;
pub mod routes;
pub mod runner_leases;
pub mod scaleset;
pub mod scaleset_macos;
pub mod schedules;
pub mod secrets;
pub mod source_visibility;
pub mod steps;
pub mod thread_filings;
pub mod tool_preferences;
pub mod tools;
pub mod vpn;
pub mod websockets;

pub type Result<T> = laravel::Result<T>;

/// Runs `callback` in a transaction on the default connection, marked as open for the lock map: a lock wait inside it
/// panics ([`crate::locks`]), since the transaction holds the Hub's only database connection. Every transaction
/// goes through here, extension transactions included (`orbit_extension::transaction`), and `clippy.toml` refuses the
/// untracked `laravel::db` transaction functions and `Connection` methods.
#[allow(clippy::disallowed_methods)]
pub async fn transaction<T, F>(callback: F) -> Result<T>
where
    F: AsyncFnOnce(&mut laravel::db::Transaction<'_>) -> Result<T>,
{
    crate::locks::IN_TRANSACTION
        .scope((), laravel::db::transaction(callback))
        .await
}

/// A query with SQLite's own `?N` placeholders on the default connection.
pub fn sql(sql: &'static str) -> Result<Query<'static>> {
    Ok(laravel::db::default_connection()?.query(sql))
}

/// Timestamps are stored as text in one format (rusqlite's), so they sort and compare as text.
pub fn ts(t: DateTime<Utc>) -> String {
    t.format("%F %T%.f%:z").to_string()
}

pub fn time(r: &Row, i: usize) -> Result<DateTime<Utc>> {
    parse_time(&r.try_get::<String>(i)?)
}

pub fn opt_time(r: &Row, i: usize) -> Result<Option<DateTime<Utc>>> {
    r.try_get::<Option<String>>(i)?
        .map(|s| parse_time(&s))
        .transpose()
}

pub fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_str(s, "%F %T%.f%:z")
        .or_else(|_| DateTime::parse_from_rfc3339(s))
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| laravel::Error::msg(format!("stored timestamp {s:?}: {e}")))
}

/// A JSON text column.
pub fn json<T: serde::de::DeserializeOwned>(r: &Row, i: usize) -> Result<T> {
    serde_json::from_str(&r.try_get::<String>(i)?)
        .map_err(|e| laravel::Error::msg(format!("stored JSON in column {i}: {e}")))
}

/// Encrypts a secret with `APP_KEY` the way an [`Encrypted`] column stores it.
pub async fn encrypt<T: Encryptable>(plain: T) -> Result<Encrypted<T>> {
    laravel::model::FillValue::<Encrypted<T>>::fill(plain).await
}

/// An encrypted JSON object column, such as a Process spec with its environment values.
pub fn secret_map(r: &Row, i: usize) -> Result<serde_json::Map<String, serde_json::Value>> {
    match r.try_get::<Encrypted<serde_json::Value>>(i)?.into_inner() {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(laravel::Error::msg(format!(
            "column {i} holds no JSON object"
        ))),
    }
}

pub async fn ping() -> Result<()> {
    sql("SELECT 1")?.scalar::<i64>().await?;
    Ok(())
}

// ---- nodes ----

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    /// Who the node is, whatever it is called and wherever it is reached. No answer shows it yet.
    #[serde(skip)]
    pub id: NodeId,
    pub name: String,
    pub host: String,
    /// The agent version the node last put in its presence; written only when it changes.
    pub version: Option<String>,
    pub created_at: DateTime<Utc>,
    pub roles: Vec<Role>,
    /// The public half of the nkey node add issued the node.
    pub nats_key: Option<String>,
    /// The public seal key the node's first heartbeat reported.
    pub seal_key: Option<String>,
    /// `linux`, or `macos` or `ipados` for an operator device.
    pub platform: String,
    /// The node's WireGuard public key (canonical base64 of 32 bytes), unique across nodes.
    pub wireguard_public_key: Option<String>,
    /// The socket address that identifies this node on the API.
    pub wireguard_ip: Option<String>,
    pub lan_ip: Option<String>,
    /// The node's private resolver when it is not the active `dns` holder's WireGuard address: that holder's
    /// WireGuard address or `lan_ip`. Null gives the default.
    pub dns_server_override: Option<String>,
    /// The OS account the node's Remote Control Terminal runs as, never root. Null until setup, a Mac's enrollment or
    /// `node:update` names one.
    pub login_user: Option<String>,
    /// Whether this node runs a managed agent.
    pub agent: bool,
    /// Per-node role settings (Caddy ports, Incus project/pool, ZFS dataset/ARC cap).
    pub settings: orbit_proto::RoleSettings,
    /// When the node last went offline, persisted across Hub restarts; `None` while online or before the first disconnect.
    pub offline_since: Option<DateTime<Utc>>,
    /// Lowercase `[a-z0-9-]{1,32}` tags used by release pipeline node selectors (e.g. `canary`, `workstation`).
    pub tags: Vec<String>,
    /// The number of the node's firewall snapshot, and the rule change it waits for.
    #[serde(skip)]
    pub firewall: firewall::Numbered,
}

/// Serializes a recorded role under its public name ([`orbit_proto::ownership_name`]).
pub(crate) fn public_role<S: serde::Serializer>(
    role: &str,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(orbit_proto::ownership_name(role))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Role {
    /// The name the role is recorded under. An answer shows the public one.
    #[serde(serialize_with = "public_role")]
    pub role: String,
    /// `pending` (being added), `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
}

impl Node {
    pub fn is_linux_arm64(&self) -> bool {
        self.platform == "linux"
            && self.settings.linux_arch() == orbit_proto::role_settings::LinuxArchitecture::Aarch64
    }

    /// The node's WireGuard address, when it is an IPv4 one.
    pub fn wireguard_ipv4(&self) -> Option<std::net::Ipv4Addr> {
        self.wireguard_ip.as_deref()?.parse().ok()
    }

    /// Whether this node's agent has ever checked in: a presence put recorded its seal key and version. New
    /// credentials clear the seal key; the version stays.
    pub fn has_checked_in(&self) -> bool {
        self.seal_key.is_some() || self.version.is_some()
    }

    /// Whether `node:add` may re-enroll this existing node record (ported from Orbit's
    /// `ProvisionNodeRequest` re-enrollment rule, scoped to a node whose agent never checked in):
    /// no agent has ever checked in, it holds no `active` role, it has no WireGuard key, and it is
    /// a Linux node.
    pub fn can_reenroll(&self) -> bool {
        self.agent
            && !self.has_checked_in()
            && self.platform == "linux"
            && self.wireguard_public_key.is_none()
            && !self.roles.iter().any(|r| r.status == "active")
    }

    /// Whether `node:add` may adopt Orbit Agent onto the serving host's existing agentless record.
    pub fn can_adopt_serving(&self) -> bool {
        !self.agent && !self.has_checked_in() && self.platform == "linux"
    }
}

/// Records a new node with its roles as `pending` and its agent Tool. Returns false when the name is taken.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn insert_node(
    name: &str,
    host: &str,
    roles: &[String],
    now: DateTime<Utc>,
) -> Result<bool> {
    insert_node_with_settings(
        name,
        host,
        roles,
        &orbit_proto::RoleSettings::default(),
        None,
        now,
    )
    .await
}

/// Records a new node with explicit [`orbit_proto::RoleSettings`], its roles as `pending`, and its
/// agent Tool. Returns false when the name is taken.
pub async fn insert_node_with_settings(
    name: &str,
    host: &str,
    roles: &[String],
    settings: &orbit_proto::RoleSettings,
    wireguard_ip: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let now = ts(now);
    let settings_json = serde_json::to_string(settings)
        .map_err(|e| laravel::Error::msg(format!("serialize node settings: {e}")))?;
    crate::db::transaction(async |_| {
        let added = sql(
            "INSERT INTO nodes (id, name, host, settings, wireguard_ip, created_at) VALUES (?6, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (name) DO NOTHING ON CONFLICT (lower(name)) DO NOTHING",
        )?
        .bind(name)
        .bind(host)
        .bind(&settings_json)
        .bind(wireguard_ip)
        .bind(&now)
        .bind(NodeId::new().to_string())
        .update()
        .await?;
        if added == 0 {
            return Ok(false);
        }
        firewall::lan_changed(firewall::Lan::Peers).await?;
        realtime::created(Record::Node(name)).await?;
        for role in roles {
            sql("INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, 'pending', ?3)")?
                .bind(name)
                .bind(role)
                .bind(&now)
                .insert()
                .await?;
        }
        if !roles.is_empty() {
            realtime::updated(Record::Node(name)).await?;
        }
        // Every node has the agent Tool.
        sql("INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = ?1), 'orbit', 'orbit-agent', 'installed', 1, ?2, ?2)")?
        .bind(name)
        .bind(&now)
        .insert()
        .await?;
        Ok(true)
    })
    .await
}

/// Re-enrolls an existing node that has never checked in with explicit [`orbit_proto::RoleSettings`].
pub async fn reenroll_node_with_settings(
    name: &str,
    host: &str,
    roles: &[String],
    settings: &orbit_proto::RoleSettings,
    wireguard_ip: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    let settings_json = serde_json::to_string(settings)
        .map_err(|e| laravel::Error::msg(format!("serialize node settings: {e}")))?;
    crate::db::transaction(async |_| {
        address_waits::moves(name, wireguard_ip).await?;
        sql("UPDATE nodes SET host = ?2, nats_key = NULL, offline_since = NULL, settings = ?3, wireguard_ip = ?4 WHERE name = ?1")?
            .bind(name)
            .bind(host)
            .bind(&settings_json)
            .bind(wireguard_ip)
            .update()
            .await?;
        firewall::lan_changed(firewall::Lan::Peers).await?;
        sql("DELETE FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
            .bind(name)
            .delete()
            .await?;
        for role in roles {
            sql("INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, 'pending', ?3)")?
                .bind(name)
                .bind(role)
                .bind(&now)
                .insert()
                .await?;
        }
        sql("INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = ?1), 'orbit', 'orbit-agent', 'installed', 1, ?2, ?2)
             ON CONFLICT (node, manager, package) DO NOTHING")?
        .bind(name)
        .bind(&now)
        .statement()
        .await?;
        realtime::updated(Record::Node(name)).await?;
        Ok(())
    })
    .await
}

/// Admits a presence put from a node, only while the node holds an active NATS key (`nats_key IS NOT NULL`): records
/// its seal key once, and its agent build and installed runtime versions when they change. A node whose enrollment key was revoked (or not yet
/// issued) cannot check in even if an earlier NATS connection lingers. Returns `Ok(None)` when the node is unknown or
/// has no active NATS key.
pub async fn admit_presence(
    name: &str,
    seal_key: &str,
    version: &str,
    runtime_version: Option<&str>,
) -> Result<Option<SealKeyRecord>> {
    crate::db::transaction(async |_| {
        let keyed = sql("SELECT 1 FROM nodes WHERE name = ?1 AND nats_key IS NOT NULL")?
            .bind(name)
            .scalar::<i64>()
            .await?;
        if keyed.is_none() {
            return Ok(None);
        }
        // Clients hear of a new agent version, never of a heartbeat alone.
        let new_version = record_version(name, version).await?;
        let new_runtime = if let Some(runtime_version) = runtime_version {
            tools::record_agent_version(name, runtime_version, Utc::now()).await?
        } else {
            false
        };
        let seal = record_seal_key(name, seal_key).await?;
        if (new_version || new_runtime) && seal != SealKeyRecord::Recorded {
            realtime::updated(Record::Node(name)).await?;
        }
        Ok(Some(seal))
    })
    .await
}

/// Records when `name` went offline (`Some(at)`), or clears it when it comes back online (`None`).
pub async fn set_offline_since(name: &str, since: Option<DateTime<Utc>>) -> Result<bool> {
    let value = since.map(ts);
    let n = sql("UPDATE nodes SET offline_since = ?2 WHERE name = ?1 AND offline_since IS NOT ?2")?
        .bind(name)
        .bind(&value)
        .update()
        .await?;
    Ok(n > 0)
}

/// Records the node's agent version when it differs from the recorded one; answers whether it did.
pub async fn record_version(name: &str, version: &str) -> Result<bool> {
    let n = sql("UPDATE nodes SET version = ?2 WHERE name = ?1 AND version IS NOT ?2")?
        .bind(name)
        .bind(version)
        .update()
        .await?;
    Ok(n > 0)
}

/// The `firewall_*` columns of [`node_row`].
fn numbered(r: &Row) -> Result<firewall::Numbered> {
    let invalid = |e: &dyn std::fmt::Display| {
        laravel::Error::msg(format!("the node's firewall snapshot does not read: {e}"))
    };
    let revision = u64::try_from(r.try_get::<i64>(15)?).map_err(|e| invalid(&e))?;
    let digest: Option<String> = r.try_get(16)?;
    let change: Option<String> = r.try_get(17)?;
    Ok(firewall::Numbered {
        wanted: digest
            .map(|digest| {
                digest
                    .parse()
                    .map(|digest| orbit_proto::firewall::Applied { revision, digest })
            })
            .transpose()
            .map_err(|e| invalid(&e))?,
        change: change
            .map(|change| serde_json::from_str(&change))
            .transpose()
            .map_err(|e| invalid(&e))?,
        stale: r.try_get::<i64>(18)? != 0,
        conflict: r.try_get::<i64>(19)? != 0,
        peer_addresses: r
            .try_get::<Option<String>>(20)?
            .map(|addresses| serde_json::from_str(&addresses))
            .transpose()
            .map_err(|e| invalid(&e))?,
        access: firewall::access(&r.try_get::<String>(22)?)?,
        exposures: r
            .try_get::<Option<String>>(23)?
            // An earlier release gives numbers too, without exposures.
            .and_then(|of| of.strip_prefix(&format!("{revision} ")).map(str::parse))
            .transpose()
            .map_err(|e: &str| invalid(&e))?,
        recorded: r
            .try_get::<Option<String>>(24)?
            .and_then(|of| of.strip_prefix(&format!("{revision} ")).map(str::parse))
            .transpose()
            .map_err(|e: &str| invalid(&e))?,
        ahead: r
            .try_get::<Option<String>>(25)?
            .map(|ahead| serde_json::from_str(&ahead))
            .transpose()
            .map_err(|e| invalid(&e))?,
        sources: r
            .try_get::<Option<String>>(26)?
            .map(|of| serde_json::from_str::<firewall::Sources>(&of))
            .transpose()
            .map_err(|e| invalid(&e))?
            .filter(|of| of.revision == revision)
            .map(|of| of.addresses),
        switch: r
            .try_get::<Option<String>>(28)?
            .map(|switch| serde_json::from_str(&switch))
            .transpose()
            .map_err(|e| invalid(&e))?,
        highest: u64::try_from(r.try_get::<i64>(29)?).map_err(|e| invalid(&e))?,
    })
}

fn node_row(r: &Row) -> Result<Node> {
    Ok(Node {
        id: NodeId::read(r, 21)?,
        name: r.try_get(0)?,
        host: r.try_get(1)?,
        version: r.try_get(2)?,
        created_at: time(r, 3)?,
        roles: Vec::new(),
        nats_key: r.try_get(4)?,
        seal_key: r.try_get(5)?,
        platform: r.try_get(6)?,
        wireguard_public_key: r.try_get(7)?,
        settings: json(r, 8)?,
        wireguard_ip: r.try_get(9)?,
        agent: r.try_get::<i64>(10)? != 0,
        lan_ip: r.try_get(11)?,
        dns_server_override: r.try_get(12)?,
        login_user: r.try_get(27)?,
        offline_since: opt_time(r, 13)?,
        tags: json(r, 14)?,
        firewall: numbered(r)?,
    })
}

/// The node called `name` now, as [`node_ids::find`] finds it.
pub async fn get_node(name: &str) -> Result<Option<Node>> {
    let row = sql("SELECT name, host, version, created_at, nats_key, seal_key, platform, wireguard_public_key, settings, wireguard_ip, agent, lan_ip, dns_server_override, offline_since, tags, firewall_revision, firewall_digest, firewall_change, firewall_stale, firewall_conflict, firewall_peer_addresses, id, firewall_access, firewall_exposures, firewall_recorded, firewall_ahead, firewall_sources, login_user, firewall_switch, firewall_highest FROM nodes WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?;
    match row {
        Some(_) if crate::node_rename::outdated(name) => Ok(None),
        Some(r) => {
            let mut n = node_row(&r)?;
            n.roles = list_roles(name).await?;
            Ok(Some(n))
        }
        None => Ok(None),
    }
}

/// Nodes ordered by name, starting after `after`.
pub async fn list_nodes(after: Option<&str>, limit: usize) -> Result<Vec<Node>> {
    let rows = sql(
        "SELECT name, host, version, created_at, nats_key, seal_key, platform, wireguard_public_key, settings, wireguard_ip, agent, lan_ip, dns_server_override, offline_since, tags, firewall_revision, firewall_digest, firewall_change, firewall_stale, firewall_conflict, firewall_peer_addresses, id, firewall_access, firewall_exposures, firewall_recorded, firewall_ahead, firewall_sources, login_user, firewall_switch, firewall_highest FROM nodes
         WHERE ?1 IS NULL OR name > ?1 ORDER BY name LIMIT ?2",
    )?
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?;
    let mut nodes = rows.iter().map(node_row).collect::<Result<Vec<_>>>()?;
    let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
    let rows = sql("SELECT role, status, created_at, (SELECT name FROM nodes WHERE id = node) FROM node_roles
         WHERE node IN (SELECT id FROM nodes WHERE name IN (SELECT value FROM json_each(?1))) ORDER BY (SELECT name FROM nodes WHERE id = node), role")?
    .bind(json_list(&names)?)
    .select()
    .await?;
    let mut roles = std::collections::HashMap::<String, Vec<Role>>::new();
    for r in &rows {
        roles.entry(r.try_get(3)?).or_default().push(role_row(r)?);
    }
    for n in &mut nodes {
        n.roles = roles.remove(&n.name).unwrap_or_default();
    }
    Ok(nodes)
}

/// The name of every recorded node, so `/hub/status` counts online nodes through the single liveness rule.
pub async fn node_names() -> Result<Vec<String>> {
    let rows = sql("SELECT name FROM nodes")?.select().await?;
    rows.iter().map(|r| r.try_get(0)).collect()
}

/// Gives the node a new NATS key (the public half of the nkey just issued) and forgets its seal
/// key, so its next heartbeat records the key its agent holds now. Returns false for an unknown
/// node.
pub async fn set_nats_key(name: &str, nats_key: &str) -> Result<bool> {
    let n = sql("UPDATE nodes SET nats_key = ?2, seal_key = NULL WHERE name = ?1")?
        .bind(name)
        .bind(nats_key)
        .update()
        .await?;
    if n > 0 {
        realtime::updated(Record::Node(name)).await?;
    }
    Ok(n > 0)
}

/// Marks a registered node as running a managed agent and stores its fresh NATS nkey public key
/// (clearing any prior seal key so the next presence put binds the agent's current seal key).
/// A node with an agent has the core agent Tool.
pub async fn enable_node_agent(name: &str, nats_key: &str) -> Result<bool> {
    crate::db::transaction(async |_| {
        let n = sql("UPDATE nodes SET agent = 1, nats_key = ?2, seal_key = NULL WHERE name = ?1")?
            .bind(name)
            .bind(nats_key)
            .update()
            .await?;
        if n == 0 {
            return Ok(false);
        }
        sql(
            "INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = ?1), 'orbit', 'orbit-agent', 'installed', 1, ?2, ?2)
             ON CONFLICT (node, manager, package) DO NOTHING",
        )?
        .bind(name)
        .bind(ts(Utc::now()))
        .statement()
        .await?;
        realtime::updated(Record::Node(name)).await?;
        Ok(true)
    })
    .await
}

/// Prepares the serving host's existing agentless record for Orbit Agent adoption in place: keeps
/// its name, host, WireGuard address and public key, `agent = 0`, and existing roles, clears any
/// stale NATS key, applies non-empty settings, and queues any requested non-active roles.
pub async fn prepare_serving_adoption(
    name: &str,
    roles: &[String],
    settings: &orbit_proto::RoleSettings,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    crate::db::transaction(async |_| {
        if settings.is_empty() {
            sql("UPDATE nodes SET nats_key = NULL, offline_since = NULL WHERE name = ?1")?
                .bind(name)
                .update()
                .await?;
        } else {
            let settings_json = serde_json::to_string(settings)
                .map_err(|e| laravel::Error::msg(format!("serialize node settings: {e}")))?;
            sql(
                "UPDATE nodes SET nats_key = NULL, offline_since = NULL, settings = ?2 WHERE name = ?1",
            )?
            .bind(name)
            .bind(&settings_json)
            .update()
            .await?;
        }
        for role in roles {
            sql(
                "INSERT INTO node_roles (node, role, status, created_at)
                 VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, 'pending', ?3)
                 ON CONFLICT (node, role) DO UPDATE SET status = 'pending' WHERE status != 'active'",
            )?
            .bind(name)
            .bind(role)
            .bind(&now)
            .statement()
            .await?;
        }
        realtime::updated(Record::Node(name)).await?;
        Ok(())
    })
    .await
}

/// Marks an adopted serving host as running Orbit Agent (`agent = 1`) and ensures its core
/// `orbit-agent` Tool row exists. Keeps its recorded NATS key, seal key, WireGuard identity, and
/// roles untouched.
pub async fn activate_adopted_agent(name: &str) -> Result<bool> {
    crate::db::transaction(async |_| {
        let n = sql("UPDATE nodes SET agent = 1 WHERE name = ?1")?
            .bind(name)
            .update()
            .await?;
        if n == 0 {
            return Ok(false);
        }
        sql(
            "INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = ?1), 'orbit', 'orbit-agent', 'installed', 1, ?2, ?2)
             ON CONFLICT (node, manager, package) DO NOTHING",
        )?
        .bind(name)
        .bind(ts(Utc::now()))
        .statement()
        .await?;
        realtime::updated(Record::Node(name)).await?;
        Ok(true)
    })
    .await
}

/// Returns the serving host's record to agentless: clears agent state, its NATS key, and Tool
/// rows while keeping its name, address, WireGuard public key, roles, and access grants.
pub async fn return_node_to_agentless(name: &str) -> Result<bool> {
    crate::db::transaction(async |_| {
        let n = sql(
            "UPDATE nodes SET agent = 0, nats_key = NULL, seal_key = NULL, version = NULL,
               offline_since = NULL, legacy_wire_name = NULL, wire_cutover_phase = NULL
             WHERE name = ?1",
        )?
        .bind(name)
        .update()
        .await?;
        if n == 0 {
            return Ok(false);
        }
        sql("DELETE FROM tools WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
            .bind(name)
            .delete()
            .await?;
        realtime::updated(Record::Node(name)).await?;
        Ok(true)
    })
    .await
}

/// Revokes a failed, unjoined node's NATS and WireGuard access and clears its check-in fields.
pub async fn revoke_unjoined_node(name: &str) -> Result<bool> {
    let n = sql(
        "UPDATE nodes SET nats_key = NULL, seal_key = NULL, version = NULL, offline_since = NULL,
           wireguard_public_key = NULL WHERE name = ?1",
    )?
    .bind(name)
    .update()
    .await?;
    if n > 0 {
        realtime::updated(Record::Node(name)).await?;
    }
    Ok(n > 0)
}

/// Revokes a failed, unjoined serving host's NATS access and check-in fields while keeping its
/// externally managed `wireguard_public_key` intact.
pub async fn revoke_unjoined_serving_node(name: &str) -> Result<bool> {
    let n = sql(
        "UPDATE nodes SET nats_key = NULL, seal_key = NULL, version = NULL, offline_since = NULL
         WHERE name = ?1",
    )?
    .bind(name)
    .update()
    .await?;
    if n > 0 {
        realtime::updated(Record::Node(name)).await?;
    }
    Ok(n > 0)
}

/// The node the Hub issued `nats_key` to.
pub async fn node_by_nats_key(nats_key: &str) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE nats_key = ?1")?
        .bind(nats_key)
        .scalar::<String>()
        .await
}

/// What [`record_seal_key`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum SealKeyRecord {
    /// The node had none; this one is its key now.
    Recorded,
    /// The node already has this key.
    Same,
    /// The node has another key, which stays.
    Different,
    /// No such node.
    Unknown,
}

/// Records the node's seal key once: the first heartbeat after node add (or after new credentials)
/// sets it, and a later heartbeat never changes it.
pub async fn record_seal_key(name: &str, seal_key: &str) -> Result<SealKeyRecord> {
    let set = sql("UPDATE nodes SET seal_key = ?2 WHERE name = ?1 AND seal_key IS NULL")?
        .bind(name)
        .bind(seal_key)
        .update()
        .await?;
    if set > 0 {
        realtime::updated(Record::Node(name)).await?;
        return Ok(SealKeyRecord::Recorded);
    }
    Ok(match node_seal_key(name).await? {
        Some(Some(key)) if key == seal_key => SealKeyRecord::Same,
        Some(_) => SealKeyRecord::Different,
        None => SealKeyRecord::Unknown,
    })
}

/// The node's seal key: None for an unknown node, Some(None) before its first heartbeat.
pub async fn node_seal_key(name: &str) -> Result<Option<Option<String>>> {
    let row = sql("SELECT seal_key FROM nodes WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?;
    row.map(|r| r.try_get::<Option<String>>(0)).transpose()
}

// ---- roles ----

fn role_row(r: &Row) -> Result<Role> {
    Ok(Role {
        role: r.try_get(0)?,
        status: r.try_get(1)?,
        created_at: time(r, 2)?,
    })
}

pub async fn list_roles(node: &str) -> Result<Vec<Role>> {
    sql("SELECT role, status, created_at FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY role")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(role_row)
        .collect()
}

pub async fn get_role(node: &str, role: &str) -> Result<Option<Role>> {
    sql("SELECT role, status, created_at FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role = ?2")?
        .bind(node)
        .bind(role)
        .select_one()
        .await?
        .as_ref()
        .map(role_row)
        .transpose()
}

/// Another node holding `role`, ordered by name, or `None` when no other node holds it.
/// Counts every non-`failed` role (including `active`, in-flight `pending`, and `removing`) and
/// any role on a node that has checked in (`Node::has_checked_in`), so a `failed` role left by a
/// failed enrollment on a node that never checked in does not block the fleet. `nats` and `bus`
/// count every row: the `node_roles_single_nats` ([`broker::NATS_SINGLETON_INDEX`]) and `node_roles_single_bus` indexes
/// keep one at most. The Hub's role counts
/// under either of its names ([`orbit_proto::other_hub_role_name`]).
pub async fn other_role_holder(role: &str, exclude_node: &str) -> Result<Option<String>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = r.node)
         FROM node_roles r
         JOIN nodes n ON n.id = r.node
         WHERE r.role IN (?1, ?3)
           AND r.node IS NOT (SELECT id FROM nodes WHERE name = ?2)
           AND (
             r.status != 'failed'
             OR n.seal_key IS NOT NULL
             OR n.version IS NOT NULL
             OR r.role IN ('nats', 'bus')
           )
         ORDER BY (SELECT name FROM nodes WHERE id = r.node)
         LIMIT 1")?
    .bind(role)
    .bind(exclude_node)
    .bind(orbit_proto::other_hub_role_name(role).unwrap_or(role))
    .scalar::<String>()
    .await
}

/// Whether an open (queued or running) node lifecycle, role, converge, or pool Operation
/// already owns or waits on `node` (as its target, as a `node.role_relocate` source, or inside a
/// multi-node `node.converge` batch).
pub async fn has_running_node_operation(node: &str) -> Result<bool> {
    // A Mac template refresh that waits, for its turn or for its Mac's tasks to end, changes nothing yet: the Mac's
    // own Conn Server may get its CLIs meanwhile. It counts from the step it records before it sends the refresh.
    // `IS` keeps the test true or false for every other Operation, whose params have no such key.
    Ok(sql("SELECT 1 FROM operations
         WHERE status IN ('queued', 'running')
           AND NOT (kind = 'node.converge' AND json_type(params, '$.provider_template') IS 'object'
                AND NOT EXISTS (SELECT 1 FROM operation_steps
                    WHERE operation = operations.id AND step = ?2))
           AND (
             (kind IN (
                 'node.add', 'node.remove', 'node.agent_remove', 'node.role_add', 'node.role_remove',
                 'node.role_relocate', 'node.converge', 'node.pool_expand'
               )
              AND node = (SELECT id FROM nodes WHERE name = ?1))
             OR (kind = 'node.role_relocate' AND json_extract(params, '$.from') = (SELECT id FROM nodes WHERE name = ?1))
             OR (kind = 'node.converge' AND node = '*'
                 AND EXISTS (SELECT 1 FROM json_each(params, '$.nodes') WHERE value = (SELECT id FROM nodes WHERE name = ?1)))
           )
         LIMIT 1")?
    .bind(node)
    .bind(crate::operations::kinds::PROVIDER_TEMPLATE_DISPATCH)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether an open (queued or running) `node.add` or `node.remove` Operation targets `node`.
pub async fn has_open_node_lifecycle_operation(node: &str) -> Result<bool> {
    Ok(sql("SELECT 1 FROM operations
         WHERE status IN ('queued', 'running')
           AND kind IN ('node.add', 'node.remove', 'node.agent_remove')
           AND node = (SELECT id FROM nodes WHERE name = ?1)
         LIMIT 1")?
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether an open (queued or running) Tool write Operation already targets `tool_id`.
pub async fn has_open_tool_operation(tool_id: i64) -> Result<bool> {
    Ok(sql("SELECT 1 FROM operations
         WHERE status IN ('queued', 'running')
           AND (
             (kind IN ('tool.install', 'tool.update', 'tool.remove')
              AND json_extract(params, '$.tool_id') = ?1)
             OR (kind = 'tool.converge'
                 AND EXISTS (SELECT 1 FROM json_each(params, '$.tool_ids') WHERE value = ?1))
           )
         LIMIT 1")?
    .bind(tool_id)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether an open (queued or running) apt repository write Operation already targets `repo_id`.
pub async fn has_open_apt_repository_operation(repo_id: i64) -> Result<bool> {
    Ok(sql("SELECT 1 FROM operations
         WHERE status IN ('queued', 'running')
           AND kind IN ('tool.apt_repository_add', 'tool.apt_repository_remove')
           AND json_extract(params, '$.repository_id') = ?1
         LIMIT 1")?
    .bind(repo_id)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether a Hub self-update (`hub.release`) Operation is currently queued or running.
pub async fn has_running_hub_release() -> Result<bool> {
    Ok(sql("SELECT 1 FROM operations
         WHERE kind = ?1
           AND status IN ('queued', 'running')
         LIMIT 1")?
    .bind(crate::operations::kinds::HUB_RELEASE)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Inserts the role or updates its status. A no-op when the node is gone. The Hub's role becoming `active` under one
/// of its names replaces the node's row under the other ([`orbit_proto::other_hub_role_name`]).
pub async fn set_role(node: &str, role: &str, status: &str, now: DateTime<Utc>) -> Result<()> {
    crate::db::transaction(async |_| {
        let dns = crate::vpn_zone::role_answer(node, role);
        let was_active = dns.is_some()
            && get_role(node, role)
                .await?
                .is_some_and(|r| r.status == "active");
        let changed = sql("INSERT INTO node_roles (node, role, status, created_at)
         SELECT (SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM nodes WHERE name = ?1)
         ON CONFLICT (node, role) DO UPDATE SET status = excluded.status")?
        .bind(node)
        .bind(role)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
        if status == "active" {
            sql("INSERT INTO node_roles_served (node, role) SELECT id, ?2 FROM nodes WHERE name = ?1
                 ON CONFLICT (node, role) DO NOTHING")?
            .bind(node)
            .bind(role)
            .statement()
            .await?;
        }
        if status == "active"
            && let Some(former) = orbit_proto::other_hub_role_name(role)
        {
            sql("DELETE FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role = ?2")?
                .bind(node)
                .bind(former)
                .delete()
                .await?;
        }
        if let Some((kind, name)) = dns
            && changed > 0
            && was_active != (status == "active")
        {
            vpn::retire_role_answer(node, kind, name).await?;
            crate::state::refresh_vpn_after_commit().await?;
        }
        realtime::updated(Record::Node(node)).await
    })
    .await
}

/// What a `role.add` that did not finish leaves: the role `failed`. When it was a rename of the Hub's role
/// ([`orbit_proto::other_hub_role_name`]), the row under the new name goes and the node keeps the one it had, so no
/// node is ever left with both names.
pub async fn fail_role_add(node: &str, role: &str, now: DateTime<Utc>) -> Result<()> {
    if let Some(former) = orbit_proto::other_hub_role_name(role)
        && get_role(node, former).await?.is_some()
    {
        return delete_role(node, role).await;
    }
    set_role(node, role, "failed", now).await
}

/// Marks each `pending` role of `node` in `roles` as `failed`.
pub async fn fail_pending_roles(node: &str, roles: &[String]) -> Result<()> {
    for role in roles {
        let changed = sql(
            "UPDATE node_roles SET status = 'failed' WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role = ?2 AND status = 'pending'",
        )?
        .bind(node)
        .bind(role)
        .update()
        .await?;
        if changed > 0 {
            realtime::updated(Record::Node(node)).await?;
        }
    }
    Ok(())
}

/// Marks each `removing` role of `node` in `roles` as `failed` (ported from Orbit's
/// `NodeRemovalRecords::fail` for roles not yet removed when `node.remove` fails partway),
/// dropping any `websocket_nodes` routing row when `websocket` fails removal.
pub async fn fail_removing_roles(node: &str, roles: &[String]) -> Result<()> {
    for role in roles {
        let changed = sql(
            "UPDATE node_roles SET status = 'failed' WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role = ?2 AND status = 'removing'",
        )?
        .bind(node)
        .bind(role)
        .update()
        .await?;
        if changed > 0 {
            realtime::updated(Record::Node(node)).await?;
        }
        if changed > 0 && role == "websocket" {
            sql("DELETE FROM websocket_nodes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
                .bind(node)
                .delete()
                .await?;
        }
    }
    Ok(())
}

/// Whether a running relocation of `role` controls `node`, or any node when `node` is absent.
pub async fn role_relocation_running(role: &str, node: Option<&str>) -> Result<bool> {
    Ok(sql("SELECT EXISTS (
        SELECT 1 FROM operations WHERE status = 'running' AND kind = 'node.role_relocate'
          AND json_extract(params, '$.role') = ?1
          AND (?2 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?2) OR json_extract(params, '$.from') = (SELECT id FROM nodes WHERE name = ?2)))")?
    .bind(role)
    .bind(node)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// The latest relocation of `role` from `source` to `target`, in any status.
pub async fn last_role_relocation(
    source: &str,
    target: &str,
    role: &str,
) -> Result<Option<Operation>> {
    let row = sql("SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE kind = 'node.role_relocate' AND node = (SELECT id FROM nodes WHERE name = ?1)
           AND json_extract(params, '$.from') = (SELECT id FROM nodes WHERE name = ?2) AND json_extract(params, '$.role') = ?3
         ORDER BY rowid DESC LIMIT 1")?
    .bind(target)
    .bind(source)
    .bind(role)
    .select_one()
    .await?;
    named_operation(row).await
}

/// The relocation of `role` from `source` to `target` that the last ones only continued, as the first of them sent the source its
/// orders. None without one before the Operation `but`.
pub async fn continued_role_relocation(
    source: &str,
    target: &str,
    role: &str,
    but: Uuid,
) -> Result<Option<Uuid>> {
    let id = sql(
        "SELECT id FROM operations WHERE kind = 'node.role_relocate' AND node = (SELECT id FROM nodes WHERE name = ?1)
           AND json_extract(params, '$.from') = (SELECT id FROM nodes WHERE name = ?2) AND json_extract(params, '$.role') = ?3
           AND coalesce(json_extract(params, '$.continued'), 0) = 0 AND id <> ?4
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(target)
    .bind(source)
    .bind(role)
    .bind(but.to_string())
    .scalar::<String>()
    .await?;
    id.map(|id| id.parse().map_err(laravel::Error::from))
        .transpose()
}

/// Marks a role whose removal failed after the agent may have changed the host as `failed` and
/// drops its routing record (`websocket_nodes` for `websocket`) in one transaction (ported from
/// Orbit's `NodeRoleRemovalProjection`).
pub async fn fail_role_removal(node: &str, role: &str, now: DateTime<Utc>) -> Result<()> {
    crate::db::transaction(async |_| {
        set_role(node, role, "failed", now).await?;
        if role == "websocket" {
            sql("DELETE FROM websocket_nodes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
                .bind(node)
                .delete()
                .await?;
        }
        Ok(())
    })
    .await
}

/// Deletes a role from a node, with the record the role keeps there: the websocket role's applied registry and
/// listener (`websocket_nodes`), so no Instance is pointed at a listener that is gone.
pub async fn delete_role(node: &str, role: &str) -> Result<()> {
    crate::db::transaction(async |_| {
        if let Some((kind, name)) = crate::vpn_zone::role_answer(node, role)
            && get_role(node, role)
                .await?
                .is_some_and(|r| r.status == "active")
        {
            vpn::retire_role_answer(node, kind, name).await?;
            crate::state::refresh_vpn_after_commit().await?;
        }
        sql("DELETE FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role = ?2")?
            .bind(node)
            .bind(role)
            .delete()
            .await?;
        realtime::updated(Record::Node(node)).await?;
        if role == "websocket" {
            sql("DELETE FROM websocket_nodes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
                .bind(node)
                .delete()
                .await?;
        }
        Ok(())
    })
    .await
}

// ---- operations ----

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    /// Whether the Operation can still run or finish.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    /// The state a phase still `running` takes when the Operation ends with this status: `done` when it succeeded, and
    /// `interrupted` when it failed, as the phase that failed reported `failed` itself. None while it runs.
    pub fn settled_phase(self) -> Option<&'static str> {
        match self {
            Status::Queued | Status::Running => None,
            Status::Succeeded => Some("done"),
            Status::Failed => Some("interrupted"),
            Status::Cancelled => Some("cancelled"),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Status::Queued),
            "running" => Some(Status::Running),
            "succeeded" => Some(Status::Succeeded),
            "failed" => Some(Status::Failed),
            "cancelled" => Some(Status::Cancelled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Operation {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub input: serde_json::Value,
    pub status: Status,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Inserts `op`, registers its holds and FIFO node ownership atomically inside a transaction
/// before commit, and flips `op.status` to [`Status::Queued`] when earlier Hub FIFO entries precede
/// it. Never commits the SQLite row before the lock map knows about it.
pub async fn insert_operation_admitted(op: &mut Operation) -> Result<()> {
    Box::pin(async move {
        if !crate::locks::in_transaction() {
            // Ensure the AppState singleton is initialized before opening the SQLite write
            // transaction so test/startup singleton factories that touch SQLite never run inside
            // this transaction.
            let _ = laravel::container::resolve::<crate::AppState>().await;
            let mut owned = op.clone();
            let status = transaction(async |_| {
                insert_operation_in_tx(&mut owned).await?;
                Ok(owned.status)
            })
            .await?;
            op.status = status;
            Ok(())
        } else {
            insert_operation_in_tx(op).await
        }
    })
    .await
}

async fn insert_operation_in_tx(op: &mut Operation) -> Result<()> {
    let rowid = store_operation(op).await?;
    let granted = crate::operations::hold_at(op, rowid).await?;
    if !granted && op.status == Status::Running {
        op.status = Status::Queued;
        sql("UPDATE operations SET status = 'queued' WHERE id = ?1")?
            .bind(op.id.to_string())
            .update()
            .await?;
    }
    realtime::created(Record::Operation(op.id)).await?;
    if !op.status.is_open() {
        counters::count_operation(op).await?;
    }
    Ok(())
}

pub async fn insert_operation(op: &Operation) -> Result<()> {
    let mut copy = op.clone();
    insert_operation_admitted(&mut copy).await
}

/// The Operation's record and, for a keyed request, its Idempotency-Key ([`idempotency::admitting`]). `orders_pinned` says
/// that this Hub saves the transport of each of its orders ([`order_transports`]), and `listeners_kept` that it keeps what its
/// containers were given ([`kept_access`]).
/// Returns the SQLite `rowid` assigned to this Operation (its stable Hub acceptance sequence).
async fn store_operation(op: &Operation) -> Result<i64> {
    let (node, input) = node_ids::store(op).await?;
    let rowid = sql(
        "INSERT INTO operations (id, node, kind, params, status, result, error, created_at, finished_at, error_code,
                                 orders_pinned, listeners_kept)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11)
         RETURNING rowid",
    )?
    .bind(op.id.to_string())
    .bind(&node)
    .bind(&op.kind)
    .bind(input.to_string())
    .bind(op.status.as_str())
    .bind(op.result.as_ref().map(|v| v.to_string()))
    .bind(&op.error)
    .bind(ts(op.created_at))
    .bind(op.finished_at.map(ts))
    .bind(&op.error_code)
    .bind(kept_access::RECORDED)
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert operation returned no rowid"))?;
    idempotency::admit(op).await?;
    if op.status.is_open() {
        counters::expect_operation(&op.kind, &node).await?;
    }
    Ok(rowid)
}

/// Claims a queued Operation before its runner can send orders. A superseded one cannot start.
pub async fn claim_operation(id: Uuid) -> Result<bool> {
    crate::db::transaction(async |_| claim_operation_in_tx(id).await).await
}

/// [`claim_operation`] in the caller's transaction, so a check and the claim commit together.
pub async fn claim_operation_in_tx(id: Uuid) -> Result<bool> {
    let updated =
        sql("UPDATE operations SET status = 'running' WHERE id = ?1 AND status = 'queued'")?
            .bind(id.to_string())
            .update()
            .await?;
    if updated != 0 {
        schedules::start_operation_run(id, Utc::now()).await?;
        realtime::updated(Record::Operation(id)).await?;
    }
    Ok(updated != 0)
}

/// The Instances whose manual deploy is queued behind copies of their seed.
pub async fn seed_waiting_deploys() -> Result<Vec<i64>> {
    sql("SELECT json_extract(params, '$.instance_id') FROM operations
         WHERE status = 'queued' AND kind = 'instance.deploy' AND json_extract(params, '$.waits_for_seed') = 1")?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// The queued deploy currently holding this Instance, if any.
pub async fn queued_deploy(instance_id: i64) -> Result<Option<Operation>> {
    let row = sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE status = 'queued' AND kind = 'instance.deploy'
           AND json_extract(params, '$.instance_id') = ?1 LIMIT 1",
    )?
    .bind(instance_id)
    .select_one()
    .await?;
    named_operation(row).await
}

/// The targets covered by the node lifecycle admission check in [`has_running_node_operation`].
fn node_operation_targets(op: &Operation) -> Vec<&str> {
    use crate::operations::{kind, kinds};
    match op.kind.as_str() {
        kind::NODE_CONVERGE if op.node == kinds::CONVERGE_MANY => op.input["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect(),
        kinds::ROLE_RELOCATE => std::iter::once(op.node.as_str())
            .chain(op.input["from"].as_str())
            .collect(),
        kind::NODE_ADD
        | kind::NODE_REMOVE
        | kind::NODE_AGENT_REMOVE
        | kind::ROLE_ADD
        | kind::ROLE_REMOVE
        | kind::NODE_CONVERGE
        | kind::NODE_POOL_EXPAND
        | kinds::tools::INSTALL
        | kinds::tools::UPDATE
        | kinds::tools::REMOVE
        | kinds::tools::CONVERGE
        | kinds::tools::APT_REPOSITORY_ADD
        | kinds::tools::APT_REPOSITORY_REMOVE => {
            vec![op.node.as_str()]
        }
        _ => Vec::new(),
    }
}

/// Records an Operation's outcome and forgets its steps ([`put_operation_step`]).
pub async fn finish_operation(op: &Operation) -> Result<()> {
    crate::db::transaction(async |_| finish_operation_in_tx(op).await).await
}

/// Records an Operation's outcome in the caller's transaction.
pub async fn finish_operation_in_tx(op: &Operation) -> Result<()> {
    let updated = sql("UPDATE operations SET status = ?2, result = ?3, error = ?4, finished_at = ?5, error_code = ?6,
                           listeners_kept = ?7
                       WHERE id = ?1 AND status IN ('queued', 'running')")?
        .bind(op.id.to_string())
        .bind(op.status.as_str())
        .bind(op.result.as_ref().map(|v| v.to_string()))
        .bind(&op.error)
        .bind(op.finished_at.map(ts))
        .bind(&op.error_code)
        .bind(kept_access::KEPT)
        .update()
        .await?;
    if updated == 0 {
        return Ok(());
    }
    schedules::finish_operation_run(op).await?;
    held_paths::end(op.id).await?;
    // A finished Operation has no running phase: a phase that never reported its end takes the Operation's outcome.
    if let Some(settled) = op.status.settled_phase() {
        sql("UPDATE operation_progress SET state = ?2, updated_at = ?3 WHERE operation_id = ?1 AND state = 'running'")?
            .bind(op.id.to_string())
            .bind(settled)
            .bind(ts(op.finished_at.unwrap_or_else(Utc::now)))
            .update()
            .await?;
    }
    let id = op.id;
    let mut instances: Vec<i64> =
        crate::operations::kinds::instances::held_instances(&op.kind, &op.input)
            .into_iter()
            .filter_map(|instance| instance.1.parse().ok())
            .collect();
    // A copy's end frees its default's seed: a deploy that waited for it can start.
    instances.extend(crate::operations::kinds::instances::seed_instance(
        &op.kind, &op.input,
    ));
    let nodes = node_operation_targets(op);
    let retry_replica_nodes: Vec<String> = nodes.iter().map(|node| (*node).to_owned()).collect();
    if !nodes.is_empty() {
        let defaults = instances::auto_deploying()
            .await?
            .into_iter()
            .filter_map(|i| (i.is_default() && nodes.contains(&i.node.as_str())).then_some(i.id));
        instances.extend(defaults);
    }
    let hub_release = op.kind == crate::operations::kinds::HUB_RELEASE;
    let auto_handover_pending = if hub_release
        && op.status == Status::Succeeded
        && op.input["trigger"].as_str() == Some("auto")
    {
        sql("SELECT 1
             FROM hub_release_automation a
             JOIN hub_fleet_rollout f ON f.id = 1
             WHERE a.id = 1
               AND a.enabled = 1
               AND a.pause IS NULL
               AND COALESCE(f.last_rolled_out_hub_sha, '') != COALESCE(?1, '')
             LIMIT 1")?
        .bind(op.input["commit"].as_str())
        .scalar::<i64>()
        .await?
        .is_some()
    } else {
        false
    };
    let retry_deferred_replicas = hub_release && !auto_handover_pending;
    let wake_reason = if matches!(
        op.kind.as_str(),
        crate::operations::kinds::instances::DEPLOY | crate::operations::kinds::INSTANCE_ROLLBACK
    ) {
        crate::state::AutoDeployWakeReason::DeploymentFinished
    } else {
        crate::state::AutoDeployWakeReason::OperationFinished
    };
    let seeded = admission_instance(op);
    let cleanup = matches!(
        op.kind.as_str(),
        orbit_proto::action::INSTANCE_REPLICA | crate::operations::kinds::instances::DESTROY
    ) || crate::operations::kinds::instances::seed_instance(&op.kind, &op.input)
        .is_some();
    // A deploy can commit its seed before releasing its hold. Recheck deferred work
    // even if a later deployment step failed.
    let refresh_source = match op.kind.as_str() {
        crate::operations::kinds::instances::DEPLOY => seeded,
        crate::operations::kinds::instances::CREATE
            if op.status == Status::Succeeded && op.input["name"] == instances::ARM_DEFAULT =>
        {
            seeded
        }
        orbit_proto::action::INSTANCE_REPLICA if op.input["enabled"] == true => {
            op.input["source_instance_id"].as_i64()
        }
        _ => None,
    };
    // A pre-cutover failure/cancellation of a restricted Linux task transfer frees the slot that
    // `incoming_linux_task_slots` reserved on the destination node; wake queued Linux tasks once
    // this transaction commits and holds have been released.
    let released_incoming_task_slot = if op.kind == crate::operations::kinds::INSTANCE_TRANSFER
        && op.status != Status::Succeeded
        && let (Some(instance_id), Some(destination)) = (
            op.input["instance_id"].as_i64(),
            op.input["destination"].as_str(),
        ) {
        instances::holds_incoming_task_slot(instance_id, destination).await?
    } else {
        false
    };
    // A live release that settled: its record is already filled in, by the deploy or rollback job before it returned
    // (`deployments::finish`, or `interrupt::release` for a rollback a restart ended) or earlier in this transaction by
    // the release's settle hook (`hub_release::records::finish`). Tell the extensions once it commits.
    let transfer = matches!(
        op.kind.as_str(),
        crate::operations::kinds::INSTANCE_TRANSFER | crate::operations::kinds::ROLE_RELOCATE
    );
    let deployment_settled = deployments::settled(&op.kind, &op.id.to_string()).await?;
    laravel::db::after_commit(move || async move {
        // The Operation ended: its holds go, and every waiter checks again.
        if let Ok(state) = laravel::container::resolve::<crate::AppState>().await {
            state.locks.release(id);
            if transfer {
                state.egress_changed.notify_one();
            }
            if cleanup {
                state.replica_cleanup.notify_one();
            }
            if let Some(source) = refresh_source
                && let Some(refresh) = state.hooks.refresh_replicas
            {
                refresh((*state).clone(), source);
            }
            if !retry_replica_nodes.is_empty()
                && let Some(retry) = state.hooks.retry_replicas
            {
                for node in retry_replica_nodes {
                    retry((*state).clone(), node);
                }
            }
            if retry_deferred_replicas
                && let Some(retry_deferred) = state.hooks.retry_deferred_replicas
            {
                retry_deferred((*state).clone());
            }
            if let Some(wake) = state.hooks.wake_auto_deploy {
                for instance in instances {
                    wake(instance, wake_reason).await;
                }
            }
        }
        // Only after the holds went: a waiting copy that rechecks admission must not find this Operation running.
        if let Some(instance) = seeded {
            crate::extensions::spawn_copy_admission_signal(instance).await;
        }
        if let Some(event) = deployment_settled {
            crate::extensions::spawn_deployment_settled(event).await;
        }
        Ok(())
    })
    .await?;
    // Also fires when a freeze-only sleep resumes after restart, with no park waiter left.
    let parked = if op.kind == crate::operations::power::SLEEP
        && op.status == Status::Succeeded
        && let Some(instance) = op.input["instance_id"].as_i64()
    {
        instances::vm_template(instance).await?.is_some()
    } else {
        false
    };
    if parked
        || (op.kind == crate::operations::kind::NODE_CONVERGE
            && op.input["provider_template"].is_object())
    {
        crate::extensions::vm_capacity_raised(&op.node).await?;
    }
    // A refresh that ended without a verified replica leaves its node out of placement: a task start that waits for that
    // node only checks again.
    let lost_replica =
        op.kind == orbit_proto::action::INSTANCE_REPLICA && op.status != Status::Succeeded;
    // The wake of a sleeping task Instance holds a slot of its node from its record on, so one that failed gives it back.
    // A feature Instance's wake holds none.
    let failed_task_wake = op.kind == crate::operations::kinds::INSTANCE_WAKE
        && matches!(op.status, Status::Failed | Status::Cancelled)
        && match op.input["instance_id"].as_i64() {
            Some(instance) => instances::is_sleeping_linux_task_copy(instance).await?,
            None => false,
        };
    // A task start waits while an app-dev relocation empties its node, however the relocation ends.
    let relocated =
        op.kind == crate::operations::kinds::ROLE_RELOCATE && op.input["role"] == "app-dev";
    if released_incoming_task_slot || lost_replica || failed_task_wake || relocated {
        crate::extensions::linux_task_capacity_changed().await?;
    }
    realtime::updated(Record::Operation(op.id)).await?;
    sql("DELETE FROM operation_steps WHERE operation = ?1")?
        .bind(op.id.to_string())
        .delete()
        .await?;
    counters::count_operation(op).await
}

/// The Instance whose ended create or deploy may have changed whether copies of its Project's default are admitted.
/// A failed one counts too: copy admission decides whether the failure keeps copies waiting.
fn admission_instance(op: &Operation) -> Option<i64> {
    use crate::operations::kinds::instances::{CREATE, DEPLOY};
    matches!(op.kind.as_str(), CREATE | DEPLOY)
        .then(|| op.input["instance_id"].as_i64())
        .flatten()
}

/// One step a running Operation finished: its result and when it was done.
#[derive(Debug, Clone, PartialEq)]
pub struct OperationStep {
    pub result: serde_json::Value,
    pub done_at: DateTime<Utc>,
}

/// Records that a running Operation finished `step`, so a resumed job skips it. A step is recorded once; a second
/// record keeps the first.
pub async fn put_operation_step(
    operation: Uuid,
    step: &str,
    result: &serde_json::Value,
    done_at: DateTime<Utc>,
) -> Result<()> {
    sql(
        "INSERT INTO operation_steps (operation, step, result, done_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (operation, step) DO NOTHING",
    )?
    .bind(operation.to_string())
    .bind(step)
    .bind(result.to_string())
    .bind(ts(done_at))
    .insert()
    .await?;
    Ok(())
}

/// The step [`put_operation_step`] recorded for a running Operation.
pub async fn operation_step(operation: Uuid, step: &str) -> Result<Option<OperationStep>> {
    sql("SELECT result, done_at FROM operation_steps WHERE operation = ?1 AND step = ?2")?
        .bind(operation.to_string())
        .bind(step)
        .select_one()
        .await?
        .map(|r| {
            Ok(OperationStep {
                result: json(&r, 0)?,
                done_at: time(&r, 1)?,
            })
        })
        .transpose()
}

/// Stored Operations with their rowids, which order them. `gone` decides the name of a node that is gone.
async fn operations_of(rows: &[Row], gone: node_ids::Gone) -> Result<Vec<(i64, Operation)>> {
    let mut operations: Vec<(i64, Operation)> =
        rows.iter().map(operation_row).collect::<Result<_>>()?;
    node_ids::load(operations.iter_mut().map(|(_, op)| op), gone).await?;
    Ok(operations)
}

/// One stored Operation for people: a node that is gone has its last name.
pub(crate) async fn named_operation(row: Option<Row>) -> Result<Option<Operation>> {
    let row: Vec<Row> = row.into_iter().collect();
    Ok(operations_of(&row, node_ids::Gone::Named)
        .await?
        .pop()
        .map(|(_, op)| op))
}

/// Reads one row, with the identities of its nodes ([`operations_of`]).
fn operation_row(r: &Row) -> Result<(i64, Operation)> {
    let json = |s: String| serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s));
    let id: String = r.try_get(1)?;
    Ok((
        r.try_get(0)?,
        Operation {
            id: id.parse().unwrap_or_default(),
            node: r.try_get(2)?,
            kind: r.try_get(3)?,
            input: json(r.try_get(4)?),
            status: Status::parse(&r.try_get::<String>(5)?).unwrap_or(Status::Failed),
            result: r.try_get::<Option<String>>(6)?.map(json),
            error: r.try_get(7)?,
            created_at: time(r, 8)?,
            finished_at: opt_time(r, 9)?,
            error_code: r.try_get(10)?,
        },
    ))
}

pub async fn get_operation(id: Uuid) -> Result<Option<Operation>> {
    let row = sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE id = ?1",
    )?
    .bind(id.to_string())
    .select_one()
    .await?;
    named_operation(row).await
}

/// The Operations of `ids` that have not ended, in one query.
pub async fn still_running(ids: &[Uuid]) -> Result<Vec<Uuid>> {
    sql("SELECT id FROM operations
         WHERE id IN (SELECT value FROM json_each(?1)) AND status IN (?2, ?3)")?
    .bind(json_list(ids)?)
    .bind(Status::Queued.as_str())
    .bind(Status::Running.as_str())
    .select()
    .await?
    .iter()
    .map(|r| {
        r.try_get::<String>(0)?
            .parse()
            .map_err(|e| laravel::Error::msg(format!("stored Operation id: {e}")))
    })
    .collect()
}

/// `values` as the JSON list a `json_each` parameter reads, so one statement takes any number of them.
pub(crate) fn json_list(values: &(impl serde::Serialize + ?Sized)) -> Result<String> {
    serde_json::to_string(values).map_err(|e| laravel::Error::msg(format!("query list: {e}")))
}

#[derive(Debug, Default)]
pub struct OperationFilter<'a> {
    pub node: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub status: Option<Status>,
    /// Only operations older than this rowid (the list cursor).
    pub before: Option<i64>,
}

/// The columns of an [`OperationSummary`], after one that orders the list.
macro_rules! operation_summary {
    () => {
        "id, COALESCE((SELECT name FROM node_names WHERE id = node), node), kind, status, error, created_at, finished_at, error_code"
    };
}

/// The condition that an Operation is one of the node called `?1`, if that is given.
macro_rules! operation_node {
    () => {
        "(?1 IS NULL
             OR node = (SELECT id FROM nodes WHERE name = ?1)
             OR (NOT EXISTS (SELECT 1 FROM nodes WHERE name = ?1)
                 AND (node = ?1 OR node IN (SELECT id FROM former_nodes WHERE name = ?1))))"
    };
}

/// One row of the Operation list: the record without its input and result, which can be large (a `database.read`
/// result, a converge log), so a page stays within client reply limits. [`get_operation`] reads the whole record.
#[derive(Debug, Clone, Serialize)]
pub struct OperationSummary {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub status: Status,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// A filter by node finds what the node that has the name now did, and only that. When no node has it, it finds what the
/// ones that are gone did under it.
///
/// Newest first, without input and result (see [`OperationSummary`]); the rowid backs list cursors.
pub async fn list_operations(
    f: &OperationFilter<'_>,
    limit: usize,
) -> Result<Vec<(i64, OperationSummary)>> {
    sql(concat!(
        "SELECT rowid, ",
        operation_summary!(),
        " FROM operations WHERE ",
        operation_node!(),
        " AND (?2 IS NULL OR kind = ?2)
           AND (?3 IS NULL OR status = ?3) AND (?4 IS NULL OR rowid < ?4)
         ORDER BY rowid DESC LIMIT ?5"
    ))?
    .bind(f.node)
    .bind(f.kind)
    .bind(f.status.map(Status::as_str))
    .bind(f.before)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, operation_summary(r)?)))
    .collect()
}

/// The nodes that run an Orbit Agent.
pub async fn nodes_with_agent() -> Result<std::collections::HashSet<Uuid>> {
    sql("SELECT id FROM nodes WHERE agent")?
        .select()
        .await?
        .iter()
        .map(|row| {
            let id: String = row.try_get(0)?;
            Uuid::parse_str(&id).map_err(|_| laravel::Error::msg("a node's ID is unreadable"))
        })
        .collect()
}

/// Which finished Operations [`finished_operations`] finds.
#[derive(Debug, Clone)]
pub struct FinishedFilter<'a> {
    /// The final status.
    pub status: Status,
    /// When they finished, half-open.
    pub window: std::ops::Range<DateTime<Utc>>,
    /// The nodes whose Operations count. `None` is all of them, with those on several nodes.
    pub nodes: Option<&'a [Uuid]>,
    pub node: Option<&'a str>,
    pub kind: Option<&'a str>,
    /// Only those after this place.
    pub after: Option<&'a FinishedPlace>,
}

/// The Operations that finished in a span, the last one first and by ID when several finished at once, each with its place.
///
/// An index leads to the first one of each node that counts (`operations_node_finished`), or of all (`operations_finished`), and
/// at most `limit` of each are read when no other filter leaves some out. The planner may take either for one node, so each
/// query names its own.
pub async fn finished_operations(
    f: &FinishedFilter<'_>,
    limit: usize,
) -> Result<Vec<(FinishedPlace, OperationSummary)>> {
    // The end of the span is outside it, and no ID sorts before an empty one.
    let after = f.after.cloned().unwrap_or_else(|| FinishedPlace {
        at: ts(f.window.end),
        id: String::new(),
    });
    macro_rules! page {
        ($index:literal, $nodes:literal) => {
            concat!(
                "SELECT id FROM operations INDEXED BY ",
                $index,
                " WHERE ",
                $nodes,
                " AND status = ?3 AND finished_at >= ?4 AND finished_at <= ?5
                   AND (finished_at < ?5 OR id < ?6) AND (?2 IS NULL OR kind = ?2) AND ",
                operation_node!(),
                " ORDER BY finished_at DESC, id DESC LIMIT ?7"
            )
        };
    }
    let (query, nodes) = match f.nodes {
        None => (
            sql(concat!(
                "SELECT finished_at, ",
                operation_summary!(),
                " FROM operations WHERE ?8 IS NULL AND id IN (",
                page!("operations_finished", "true"),
                ") ORDER BY finished_at DESC, id DESC"
            ))?,
            None,
        ),
        Some(nodes) => (
            sql(concat!(
                "SELECT finished_at, ",
                operation_summary!(),
                " FROM operations WHERE id IN (
                     SELECT o.id FROM json_each(?8) n JOIN operations o ON o.id IN (",
                page!("operations_node_finished", "operations.node = n.value"),
                ")) ORDER BY finished_at DESC, id DESC LIMIT ?7"
            ))?,
            Some(json_list(nodes)?),
        ),
    };
    query
        .bind(f.node)
        .bind(f.kind)
        .bind(f.status.as_str())
        .bind(ts(f.window.start))
        .bind(after.at)
        .bind(after.id)
        .bind(limit as i64)
        .bind(nodes)
        .select()
        .await?
        .iter()
        .map(|r| {
            let place = FinishedPlace {
                at: r.try_get(0)?,
                id: r.try_get(1)?,
            };
            Ok((place, operation_summary(r)?))
        })
        .collect()
}

/// The columns 1 to 8 of a row that [`operation_summary`] reads.
fn operation_summary(r: &Row) -> Result<OperationSummary> {
    let id: String = r.try_get(1)?;
    Ok(OperationSummary {
        id: id.parse().unwrap_or_default(),
        node: r.try_get(2)?,
        kind: r.try_get(3)?,
        status: Status::parse(&r.try_get::<String>(4)?).unwrap_or(Status::Failed),
        error: r.try_get(5)?,
        created_at: time(r, 6)?,
        finished_at: opt_time(r, 7)?,
        error_code: r.try_get(8)?,
    })
}

/// Every open Operation, whole, in Hub acceptance order (`rowid ASC`): a resume rebuilds each job
/// from its input and restores the persisted FIFO queue order. Each names its nodes as they are called now, and one that
/// is gone by its identity, so no job finds another node under the old name.
pub async fn open_operations_ordered() -> Result<Vec<(i64, Operation)>> {
    let rows = sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE status IN ('queued', 'running') ORDER BY rowid ASC",
    )?
    .select()
    .await?;
    operations_of(&rows, node_ids::Gone::Unnamed).await
}

/// Every open Operation, whole, in Hub acceptance order (`rowid ASC`).
pub async fn running_operations() -> Result<Vec<Operation>> {
    Ok(open_operations_ordered()
        .await?
        .into_iter()
        .map(|(_, op)| op)
        .collect())
}

/// Operations a Hub database restore ended (`failed` with `code`) whose records no startup has released yet: the
/// restore leaves their `finished_at` empty until then.
pub async fn unreleased_restored_operations(code: &str) -> Result<Vec<Operation>> {
    let rows = sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE status = 'failed' AND error_code = ?1 AND finished_at IS NULL ORDER BY rowid",
    )?
    .bind(code)
    .select()
    .await?;
    let operations = operations_of(&rows, node_ids::Gone::Unnamed).await?;
    Ok(operations.into_iter().map(|(_, op)| op).collect())
}

/// Records that a startup released the records of restored Operation `id` ([`unreleased_restored_operations`]). The paths it
/// held end here, as they do with every other Operation ([`finish_operation_in_tx`]).
pub async fn mark_restored_operation_released(id: Uuid, now: DateTime<Utc>) -> Result<()> {
    crate::db::transaction(async |_| {
        sql("UPDATE operations SET finished_at = ?2 WHERE id = ?1 AND finished_at IS NULL")?
            .bind(id.to_string())
            .bind(ts(now))
            .update()
            .await?;
        held_paths::end(id).await
    })
    .await
}

/// The newest Operation of `kind` for Instance `instance_id`, if any.
pub async fn latest_instance_operation(instance_id: i64, kind: &str) -> Result<Option<Operation>> {
    let row = sql(
        "SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations
         WHERE kind = ?2 AND json_extract(params, '$.instance_id') = ?1
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(instance_id)
    .bind(kind)
    .select_one()
    .await?;
    named_operation(row).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ended_create_or_deploy_may_reopen_copy_admission() {
        use crate::operations::kinds::instances::{CREATE, DEPLOY};
        let op = |kind: &str, status| Operation {
            id: Uuid::nil(),
            node: "dev".into(),
            kind: kind.into(),
            input: serde_json::json!({"instance_id": 4}),
            status,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        assert_eq!(admission_instance(&op(DEPLOY, Status::Succeeded)), Some(4));
        assert_eq!(admission_instance(&op(CREATE, Status::Succeeded)), Some(4));
        assert_eq!(admission_instance(&op(DEPLOY, Status::Failed)), Some(4));
        assert_eq!(
            admission_instance(&op("instance.destroy", Status::Succeeded)),
            None
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn only_a_keyed_node_is_admitted_and_its_seal_key_is_recorded_once() {
        assert_eq!(
            admit_presence("ghost", "k1", "v1", None).await.unwrap(),
            None
        );
        assert!(get_node("ghost").await.unwrap().is_none());
        assert!(
            insert_node("a", "h", &["database".into()], Utc::now())
                .await
                .unwrap()
        );
        assert!(!insert_node("a", "h", &[], Utc::now()).await.unwrap());
        assert_eq!(
            admit_presence("a", "k1", "v1", None).await.unwrap(),
            None,
            "no NATS key yet"
        );
        assert!(!get_node("a").await.unwrap().unwrap().has_checked_in());
        assert!(set_nats_key("a", "nkey").await.unwrap());
        assert_eq!(
            admit_presence("a", "k1", "v1", None).await.unwrap(),
            Some(SealKeyRecord::Recorded)
        );
        assert_eq!(
            admit_presence("a", "k2", "v2", None).await.unwrap(),
            Some(SealKeyRecord::Different)
        );
        let n = get_node("a").await.unwrap().unwrap();
        assert_eq!(n.seal_key.as_deref(), Some("k1"));
        assert_eq!(n.version.as_deref(), Some("v2"));
        assert!(n.has_checked_in());
        // New credentials clear the seal key; the node still checked in before.
        assert!(set_nats_key("a", "nkey2").await.unwrap());
        assert!(get_node("a").await.unwrap().unwrap().has_checked_in());
        assert_eq!(n.roles[0].status, "pending");
        assert!(node_removal::delete("a", false).await.unwrap());
        assert!(list_roles("a").await.unwrap().is_empty());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_self_enrolled_node_gets_the_agent_tool_and_its_version() {
        assert!(
            access::insert_operator_node("mac", "10.44.0.6", "macos", Utc::now())
                .await
                .unwrap()
        );
        assert!(
            tools::find("mac", tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
                .await
                .unwrap()
                .is_none()
        );
        assert!(enable_node_agent("mac", "nkey").await.unwrap());
        assert!(enable_node_agent("mac", "nkey2").await.unwrap());
        let agent = tools::find("mac", tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();
        assert!(agent.is_core() && agent.owned);
        assert_eq!(agent.status, "installed");
        assert_eq!(agent.installed_version, None);
        admit_presence("mac", "k1", "v1", Some("0.9.0"))
            .await
            .unwrap();
        let agent = tools::find("mac", tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(agent.installed_version.as_deref(), Some("0.9.0"));
        assert!(!enable_node_agent("ghost", "nkey").await.unwrap());
        assert!(
            tools::find("ghost", tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn timestamps_keep_their_stored_text() {
        let at = DateTime::parse_from_rfc3339("2026-12-07T11:45:01.375724Z")
            .unwrap()
            .with_timezone(&Utc);
        insert_node("a", "h", &[], at).await.unwrap();
        let stored: String = sql("SELECT created_at FROM nodes WHERE name = 'a'")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored, "2026-12-07 11:45:01.375724+00:00");
        assert_eq!(get_node("a").await.unwrap().unwrap().created_at, at);
    }
}
