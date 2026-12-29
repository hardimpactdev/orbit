//! The Hub's persisted NATS broker address settings: one row naming who owns the broker, the URL the Hub dials and the
//! URL agents are told to dial.
//!
//! The two URLs stay split because a Hub that hosts the broker dials it on loopback while agents reach it over
//! WireGuard. The row holds addresses only: no credentials, no seeds (`ORBIT_NATS_SEED` stays in the environment), and
//! nothing about `ORBIT_REALTIME_URL`, which API clients use and [`crate::nats_config`] owns.
//!
//! The Hub reads the row before it connects to NATS, which is before it migrates the database, so [`read_stored`]
//! opens the file read-only on its own and treats a missing file or table like a missing row. [`get`] and [`put`] run
//! on the Hub's connection once it has migrated.
//!
//! [`adopt`] and [`unadopt`] serve `orbit-hub broker-adopt` and `broker-unadopt`: once the read-only probe
//! ([`crate::broker_probe`]) has verified an installed broker, [`adopt`] records the node's `nats` placement and the
//! verified settings in one `BEGIN IMMEDIATE` transaction, with what it changed (provenance) on this same row, and
//! [`unadopt`] puts back exactly that when nothing changed since. Neither touches the broker itself.

use std::path::Path;

use super::{Result, sql};

/// The singleton table.
pub const TABLE: &str = "hub_broker_settings";

/// The table's schema, applied by the `hub_broker_settings` migration.
pub const CREATE_TABLE: &str = "CREATE TABLE hub_broker_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    owner TEXT NOT NULL,
    hub_url TEXT NOT NULL,
    agent_url TEXT NOT NULL,
    updated_at TEXT NOT NULL
)";

/// The pending handoff of a `nats` relocation: the broker the Hub moves to, while [`TABLE`] still names the old one.
pub const HANDOFF_TABLE: &str = "hub_broker_handoff";

/// The handoff table's schema, applied by the `hub_broker_handoff` migration.
pub const CREATE_HANDOFF_TABLE: &str = "CREATE TABLE hub_broker_handoff (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    operation_id TEXT NOT NULL,
    hub_url TEXT NOT NULL,
    agent_url TEXT NOT NULL,
    created_at TEXT NOT NULL
)";

/// Keeps the `nats` role on one node at most, whatever its status, applied by the `broker_adoption` migration.
pub const NATS_SINGLETON_INDEX: &str =
    "CREATE UNIQUE INDEX node_roles_single_nats ON node_roles (role) WHERE role = 'nats'";

/// The adoption provenance on the singleton row, added by the `broker_adoption` migration: when [`adopt`] recorded
/// the row (`NULL` when no adoption is recorded), whether it created the node's `nats` placement, and the settings it
/// replaced as JSON (`NULL` when there were none).
pub const ADOPTION_COLUMNS: [&str; 3] = [
    "ALTER TABLE hub_broker_settings ADD COLUMN adopted_at TEXT",
    "ALTER TABLE hub_broker_settings ADD COLUMN adopted_placement INTEGER",
    "ALTER TABLE hub_broker_settings ADD COLUMN prior_settings TEXT",
];

/// Who runs the NATS broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerOwner {
    /// The Hub's host runs the broker beside the Hub, as every env-only deployment does.
    Hub,
    /// The broker runs apart from the Hub; the Hub only dials it.
    External,
}

impl BrokerOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::External => "external",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "hub" => Some(Self::Hub),
            "external" => Some(Self::External),
            _ => None,
        }
    }
}

/// A valid broker settings record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerSettings {
    owner: BrokerOwner,
    hub_url: String,
    agent_url: String,
}

impl BrokerSettings {
    /// Checks both URLs the way their clients parse them.
    ///
    /// # Errors
    /// Names the field and what a valid value looks like.
    pub fn new(owner: BrokerOwner, hub_url: &str, agent_url: &str) -> anyhow::Result<Self> {
        check_url("hub_url", hub_url)?;
        check_url("agent_url", agent_url)?;
        Ok(Self {
            owner,
            hub_url: hub_url.to_owned(),
            agent_url: agent_url.to_owned(),
        })
    }

    pub fn owner(&self) -> BrokerOwner {
        self.owner
    }

    /// The URL the Hub dials.
    pub fn hub_url(&self) -> &str {
        &self.hub_url
    }

    /// The URL agents are told to dial.
    pub fn agent_url(&self) -> &str {
        &self.agent_url
    }

    fn from_columns(owner: &str, hub_url: &str, agent_url: &str) -> anyhow::Result<Self> {
        let owner = BrokerOwner::parse(owner)
            .ok_or_else(|| anyhow::anyhow!("owner must be hub or external, not {owner:?}"))?;
        Self::new(owner, hub_url, agent_url)
    }
}

/// A NATS server URL as `async_nats` and the agent accept it, carrying no credentials.
fn check_url(field: &str, url: &str) -> anyhow::Result<()> {
    let scheme_ok = ["nats://", "tls://", "ws://", "wss://"]
        .iter()
        .any(|scheme| url.starts_with(scheme));
    let chars_ok = !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\'');
    let addr_ok = url
        .parse::<async_nats::ServerAddr>()
        .is_ok_and(|addr| !addr.host().is_empty() && addr.port() != 0);
    anyhow::ensure!(
        scheme_ok && chars_ok && addr_ok,
        "{field} must be a nats, tls, ws or wss URL with a host, such as nats://10.0.0.1:4222"
    );
    let credentials = url::Url::parse(url)
        .map(|parsed| !parsed.username().is_empty() || parsed.password().is_some())
        .unwrap_or(true);
    anyhow::ensure!(
        !credentials,
        "{field} must not carry credentials; the Hub authenticates with ORBIT_NATS_SEED"
    );
    Ok(())
}

/// Reads the record from the SQLite file at `path` without the Hub's connection, before migrations run.
///
/// A missing file, a database without the table (one the Hub has not migrated yet) and a table without the row all
/// answer `None`.
///
/// # Errors
/// Fails when the file cannot be read, or when the stored record is invalid; the error says how to correct it.
pub fn read_stored(path: &Path) -> anyhow::Result<Option<BrokerSettings>> {
    read_row(
        path,
        TABLE,
        "SELECT owner, hub_url, agent_url FROM hub_broker_settings WHERE id = 1",
    )
}

/// Reads the pending handoff's destination ([`HANDOFF_TABLE`]) from the SQLite file at `path` without the Hub's
/// connection, as [`read_stored`] does. Its owner is always [`BrokerOwner::External`].
///
/// # Errors
/// As [`read_stored`].
pub fn read_stored_handoff(path: &Path) -> anyhow::Result<Option<BrokerSettings>> {
    read_row(
        path,
        HANDOFF_TABLE,
        "SELECT 'external', hub_url, agent_url FROM hub_broker_handoff WHERE id = 1",
    )
}

fn read_row(path: &Path, table: &str, query: &str) -> anyhow::Result<Option<BrokerSettings>> {
    use rusqlite::{OpenFlags, OptionalExtension};

    if !path.exists() {
        return Ok(None);
    }
    let read = || -> rusqlite::Result<Option<(String, String, String)>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let table: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if !table {
            return Ok(None);
        }
        conn.query_row(query, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()
    };
    let Some((owner, hub_url, agent_url)) = read().map_err(|err| {
        anyhow::anyhow!(
            "read the stored NATS broker settings from {}: {err}",
            path.display()
        )
    })?
    else {
        return Ok(None);
    };
    BrokerSettings::from_columns(&owner, &hub_url, &agent_url)
        .map(Some)
        .map_err(|err| {
            anyhow::anyhow!(
                "the stored NATS broker settings ({table} in {}) are invalid: {err:#}. Correct the row, or delete it to \
                 use ORBIT_NATS_URL and ORBIT_AGENT_NATS_URL",
                path.display()
            )
        })
}

/// The record on the Hub's connection.
pub async fn get() -> Result<Option<BrokerSettings>> {
    let Some(row) = sql("SELECT owner, hub_url, agent_url FROM hub_broker_settings WHERE id = 1")?
        .select_one()
        .await?
    else {
        return Ok(None);
    };
    BrokerSettings::from_columns(
        &row.try_get::<String>(0)?,
        &row.try_get::<String>(1)?,
        &row.try_get::<String>(2)?,
    )
    .map(Some)
    .map_err(|err| laravel::Error::msg(format!("stored NATS broker settings: {err:#}")))
}

/// Stores the record. The Hub resolves its broker at startup, so a new record applies from its next start.
pub async fn put(settings: &BrokerSettings) -> Result<()> {
    sql("INSERT INTO hub_broker_settings (id, owner, hub_url, agent_url, updated_at) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET owner = excluded.owner, hub_url = excluded.hub_url,
             agent_url = excluded.agent_url, updated_at = excluded.updated_at")?
    .bind(settings.owner.as_str())
    .bind(settings.hub_url.as_str())
    .bind(settings.agent_url.as_str())
    .bind(super::ts(chrono::Utc::now()))
    .statement()
    .await?;
    Ok(())
}

/// Records, at a `nats` relocation's cutover, the broker the Hub moves to. The stored settings keep naming the old
/// broker until [`finish_handoff`], so a Hub that starts in between dials whichever of the two answers.
pub async fn begin_handoff(operation: uuid::Uuid, settings: &BrokerSettings) -> Result<()> {
    sql("INSERT INTO hub_broker_handoff (id, operation_id, hub_url, agent_url, created_at) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET operation_id = excluded.operation_id, hub_url = excluded.hub_url,
             agent_url = excluded.agent_url, created_at = excluded.created_at")?
    .bind(operation.to_string())
    .bind(settings.hub_url.as_str())
    .bind(settings.agent_url.as_str())
    .bind(super::ts(chrono::Utc::now()))
    .statement()
    .await?;
    Ok(())
}

/// The pending handoff's destination, if any.
pub async fn handoff() -> Result<Option<BrokerSettings>> {
    let Some(row) = sql("SELECT hub_url, agent_url FROM hub_broker_handoff WHERE id = 1")?
        .select_one()
        .await?
    else {
        return Ok(None);
    };
    BrokerSettings::new(
        BrokerOwner::External,
        &row.try_get::<String>(0)?,
        &row.try_get::<String>(1)?,
    )
    .map(Some)
    .map_err(|err| laravel::Error::msg(format!("pending NATS broker handoff: {err:#}")))
}

/// The node that the pending handoff moves the broker away from: the source of its relocation. None without one.
pub async fn handoff_source() -> Result<Option<String>> {
    sql(
        "SELECT n.name FROM hub_broker_handoff h JOIN operations o ON o.id = h.operation_id
         JOIN nodes n ON n.id = json_extract(o.params, '$.from') WHERE h.id = 1",
    )?
    .scalar()
    .await
}

/// Makes the handoff's destination the stored broker and ends the handoff, in one transaction. Runs only once the
/// old broker is fenced and the destination accepts connections.
pub async fn finish_handoff(settings: &BrokerSettings) -> Result<()> {
    super::transaction(async |_| {
        put(settings).await?;
        sql("DELETE FROM hub_broker_handoff WHERE id = 1")?
            .statement()
            .await?;
        Ok(())
    })
    .await
}

// ---- adoption -----------------------------------------------------------------------------------------------------

/// The node record the probe verified: adoption re-reads it inside its write transaction and refuses when any of it
/// changed in between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIdentity {
    pub name: String,
    pub host: String,
    pub platform: String,
    /// Whether the node runs an Orbit Agent; `false` for the agentless serving Hub.
    pub agent: bool,
    pub wireguard_ip: Option<String>,
    pub seal_key: Option<String>,
}

/// The node's identity as recorded now, or `None` when there is no such node.
pub async fn node_identity(name: &str) -> Result<Option<NodeIdentity>> {
    let Some(row) = sql(
        "SELECT name, host, platform, agent, wireguard_ip, seal_key FROM nodes WHERE name = ?1",
    )?
    .bind(name)
    .select_one()
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(NodeIdentity {
        name: row.try_get(0)?,
        host: row.try_get(1)?,
        platform: row.try_get(2)?,
        agent: row.try_get(3)?,
        wireguard_ip: row.try_get(4)?,
        seal_key: row.try_get(5)?,
    }))
}

/// Why [`adopt`] or [`unadopt`] wrote nothing, with a stable code such as `broker.adopt_busy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Refusal {}

/// What [`adopt`] or [`unadopt`] answers: a refusal that wrote nothing, or a database failure.
#[derive(Debug)]
pub enum AdoptError {
    Refused(Refusal),
    Database(laravel::Error),
}

impl std::fmt::Display for AdoptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Database(err) => write!(f, "the Hub database: {err}"),
        }
    }
}

impl std::error::Error for AdoptError {}

impl AdoptError {
    /// The refusal's code, `None` for a database failure.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Refused(refusal) => Some(refusal.code),
            Self::Database(_) => None,
        }
    }

    /// Sorts a transaction's error: a [`Refusal`] stays one, another writer holding SQLite's write lock past the busy
    /// timeout is `broker.adopt_busy`, and the singleton index refusing a second `nats` row is `broker.adopt_role_conflict`.
    fn of(err: laravel::Error) -> Self {
        if let Some(refusal) = err.downcast_ref::<Refusal>() {
            return Self::Refused(refusal.clone());
        }
        if let Some(db) = err.downcast_ref::<laravel::db::DatabaseError>() {
            if db.as_server_error().is_some_and(|server| {
                matches!(
                    server.kind,
                    laravel::db::ErrorKind::Busy | laravel::db::ErrorKind::Locked
                )
            }) {
                return Self::Refused(Refusal::new(
                    "broker.adopt_busy",
                    "another writer holds the Hub database; nothing was recorded, run the command again",
                ));
            }
            if db.is_unique_violation() {
                return Self::Refused(Refusal::new(
                    "broker.adopt_role_conflict",
                    "another node holds the nats role; nothing was recorded",
                ));
            }
        }
        Self::Database(err)
    }
}

fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T> {
    Err(laravel::Error::from(Refusal::new(code, message)))
}

/// What [`adopt`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adopted {
    /// It recorded the adoption; `placement_created` says whether it added the node's `nats` role row.
    Recorded { placement_created: bool },
    /// The same adoption was already recorded; nothing changed.
    Unchanged,
}

/// The settings row with its provenance, inside a transaction.
struct Stored {
    settings: BrokerSettings,
    updated_at: String,
    adopted_at: Option<String>,
    adopted_placement: Option<bool>,
    prior_settings: Option<String>,
}

async fn stored() -> Result<Option<Stored>> {
    let Some(row) = sql(
        "SELECT owner, hub_url, agent_url, updated_at, adopted_at, adopted_placement, prior_settings
         FROM hub_broker_settings WHERE id = 1",
    )?
    .select_one()
    .await?
    else {
        return Ok(None);
    };
    let settings = BrokerSettings::from_columns(
        &row.try_get::<String>(0)?,
        &row.try_get::<String>(1)?,
        &row.try_get::<String>(2)?,
    )
    .map_err(|err| laravel::Error::msg(format!("stored NATS broker settings: {err:#}")))?;
    Ok(Some(Stored {
        settings,
        updated_at: row.try_get(3)?,
        adopted_at: row.try_get(4)?,
        adopted_placement: row.try_get::<Option<i64>>(5)?.map(|v| v != 0),
        prior_settings: row.try_get(6)?,
    }))
}

/// The prior settings as `prior_settings` keeps them.
fn prior_json(stored: &Stored) -> String {
    serde_json::json!({
        "owner": stored.settings.owner.as_str(),
        "hub_url": stored.settings.hub_url,
        "agent_url": stored.settings.agent_url,
        "updated_at": stored.updated_at,
    })
    .to_string()
}

/// Every `nats` row: node and status.
async fn nats_rows() -> Result<Vec<(String, String, String)>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node), status, created_at FROM node_roles WHERE role = 'nats' ORDER BY (SELECT name FROM nodes WHERE id = node)")?
        .select()
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect()
}

/// Refuses lifecycle work that holds `node` or moves the `nats` role.
async fn refuse_running_work(node: &str, code: &'static str) -> Result<()> {
    if super::has_running_node_operation(node).await?
        || super::role_relocation_running("nats", None).await?
    {
        return refuse(
            code,
            format!("an Operation is changing node {node} or the nats role; wait for it to end"),
        );
    }
    Ok(())
}

/// Records an installed broker that the probe verified on `identity`'s node: the node's `active` `nats` placement and
/// `settings`, with the provenance [`unadopt`] needs, in one `BEGIN IMMEDIATE` transaction.
///
/// Inside the transaction it re-reads the node and refuses when it is gone or its identity changed since the probe,
/// when an Operation holds it, when another node has any `nats` row (a `failed` one too, since nobody can tell
/// whether its host ran a broker), when the node's own `nats` row is not `active`, when the stored settings name
/// another owner, or when another adoption is recorded. Adopting again with the same settings changes nothing.
///
/// # Errors
/// A [`Refusal`] (`broker.adopt_*`) or a database failure; either way nothing was written.
pub async fn adopt(
    identity: &NodeIdentity,
    settings: &BrokerSettings,
    now: chrono::DateTime<chrono::Utc>,
) -> std::result::Result<Adopted, AdoptError> {
    super::transaction(async |_| {
        let node = &identity.name;
        match node_identity(node).await? {
            None => return refuse("broker.adopt_node_missing", format!("node {node} is gone")),
            Some(current) if current != *identity => {
                return refuse(
                    "broker.adopt_node_changed",
                    format!("node {node}'s record changed since the probe; probe it again"),
                );
            }
            Some(_) => {}
        }
        refuse_running_work(node, "broker.adopt_operation_running").await?;
        if let Some(holder) = super::other_role_holder("nats", node).await? {
            return refuse(
                "broker.adopt_role_conflict",
                format!("node {holder} holds the nats role"),
            );
        }
        let rows = nats_rows().await?;
        if let Some((other, status, _)) = rows.iter().find(|(n, _, _)| n != node) {
            return refuse(
                "broker.adopt_placement_ambiguous",
                format!(
                    "node {other} has a {status} nats role; remove it with node:role:remove before adopting"
                ),
            );
        }
        let placed = match rows.first() {
            None => false,
            Some((_, status, _)) if status == "active" => true,
            Some((_, status, _)) => {
                return refuse(
                    "broker.adopt_placement_ambiguous",
                    format!("node {node}'s nats role is {status}, not active"),
                );
            }
        };
        let current = stored().await?;
        if let Some(current) = &current {
            if current.adopted_at.is_some() {
                if placed && current.settings == *settings {
                    return Ok(Adopted::Unchanged);
                }
                return refuse(
                    "broker.adopt_settings_conflict",
                    "another broker adoption is recorded; undo it with broker-unadopt first",
                );
            }
            if current.settings.owner != settings.owner {
                return refuse(
                    "broker.adopt_settings_conflict",
                    format!(
                        "the stored broker settings name owner {}, not {}",
                        current.settings.owner.as_str(),
                        settings.owner.as_str()
                    ),
                );
            }
        }
        let at = super::ts(now);
        if !placed {
            super::set_role(node, "nats", "active", now).await?;
        }
        sql("INSERT INTO hub_broker_settings
                 (id, owner, hub_url, agent_url, updated_at, adopted_at, adopted_placement, prior_settings)
             VALUES (1, ?1, ?2, ?3, ?4, ?4, ?5, ?6)
             ON CONFLICT (id) DO UPDATE SET owner = excluded.owner, hub_url = excluded.hub_url,
                 agent_url = excluded.agent_url, updated_at = excluded.updated_at, adopted_at = excluded.adopted_at,
                 adopted_placement = excluded.adopted_placement, prior_settings = excluded.prior_settings")?
        .bind(settings.owner.as_str())
        .bind(settings.hub_url.as_str())
        .bind(settings.agent_url.as_str())
        .bind(at.as_str())
        .bind(i64::from(!placed))
        .bind(current.as_ref().map(prior_json))
        .statement()
        .await?;
        // `set_role` writes nothing when the node went away; the placement must be there before this commits.
        if !super::access::has_active_role(node, "nats").await? {
            return refuse(
                "broker.adopt_node_missing",
                format!("node {node} has no active nats role after the write"),
            );
        }
        Ok(Adopted::Recorded {
            placement_created: !placed,
        })
    })
    .await
    .map_err(AdoptError::of)
}

/// What [`unadopt`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unadopted {
    /// Whether it removed the `nats` placement the adoption had created.
    pub placement_removed: bool,
    /// The settings it put back; `None` when it removed the row, so the environment applies again.
    pub restored: Option<BrokerSettings>,
}

/// Undoes the adoption recorded for `node`, record only: puts back the prior settings (or removes the row) and
/// removes the `nats` placement only when the adoption created it. The node, its broker, config, credentials and
/// `JetStream` store stay as they are.
///
/// Refuses in a `BEGIN IMMEDIATE` transaction, writing nothing, when no adoption is recorded, when the settings
/// changed since (their `updated_at` is no longer the adoption's), when the `nats` placement is not the one the
/// adoption left (another node holds `nats`, the node's role is missing or not `active`, or a created placement was
/// replaced), or when an Operation holds the node.
///
/// # Errors
/// A [`Refusal`] (`broker.unadopt_*`, `broker.adopt_busy`) or a database failure; either way nothing was written.
pub async fn unadopt(node: &str) -> std::result::Result<Unadopted, AdoptError> {
    super::transaction(async |_| {
        let Some(current) = stored().await? else {
            return refuse("broker.unadopt_not_adopted", "no broker adoption is recorded");
        };
        let (Some(adopted_at), Some(created)) = (&current.adopted_at, current.adopted_placement)
        else {
            return refuse("broker.unadopt_not_adopted", "no broker adoption is recorded");
        };
        if current.updated_at != *adopted_at {
            return refuse(
                "broker.unadopt_drift",
                "the broker settings changed after the adoption; nothing was undone",
            );
        }
        let rows = nats_rows().await?;
        match rows.as_slice() {
            [(holder, status, created_at)]
                if holder == node
                    && status == "active"
                    && (!created || created_at == adopted_at) => {}
            _ => {
                return refuse(
                    "broker.unadopt_drift",
                    format!(
                        "the nats placement is not the one the adoption left on node {node}; nothing was undone"
                    ),
                );
            }
        }
        refuse_running_work(node, "broker.unadopt_operation_running").await?;
        let restored = match &current.prior_settings {
            None => {
                sql("DELETE FROM hub_broker_settings WHERE id = 1")?
                    .delete()
                    .await?;
                None
            }
            Some(prior) => {
                let prior: serde_json::Value = serde_json::from_str(prior).map_err(|err| {
                    laravel::Error::msg(format!("stored prior broker settings: {err}"))
                })?;
                let field = |name: &str| prior[name].as_str().unwrap_or_default().to_owned();
                let settings = BrokerSettings::from_columns(
                    &field("owner"),
                    &field("hub_url"),
                    &field("agent_url"),
                )
                .map_err(|err| {
                    laravel::Error::msg(format!("stored prior broker settings: {err:#}"))
                })?;
                sql("UPDATE hub_broker_settings SET owner = ?1, hub_url = ?2, agent_url = ?3, updated_at = ?4,
                         adopted_at = NULL, adopted_placement = NULL, prior_settings = NULL
                     WHERE id = 1")?
                .bind(settings.owner.as_str())
                .bind(settings.hub_url.as_str())
                .bind(settings.agent_url.as_str())
                .bind(field("updated_at"))
                .statement()
                .await?;
                Some(settings)
            }
        };
        if created {
            super::delete_role(node, "nats").await?;
        }
        Ok(Unadopted {
            placement_removed: created,
            restored,
        })
    })
    .await
    .map_err(AdoptError::of)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database(dir: &tempfile::TempDir, statements: &[&str]) -> std::path::PathBuf {
        let path = dir.path().join("orbit.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        for statement in statements {
            conn.execute_batch(statement).unwrap();
        }
        path
    }

    const SPLIT: &str = "INSERT INTO hub_broker_settings VALUES
        (1, 'external', 'nats://127.0.0.1:4322', 'nats://10.8.0.1:4322', '2026-12-18 12:00:00+00:00')";

    #[test]
    fn a_missing_file_or_table_reads_like_a_missing_row() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_stored(&dir.path().join("absent.db")).unwrap(), None);
        assert!(
            !dir.path().join("absent.db").exists(),
            "the read creates no file"
        );

        let unmigrated = database(&dir, &["CREATE TABLE nodes (name TEXT)"]);
        assert_eq!(read_stored(&unmigrated).unwrap(), None);
    }

    #[test]
    fn a_migrated_database_answers_its_row_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(&dir, &[CREATE_TABLE]);
        assert_eq!(read_stored(&path).unwrap(), None);

        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(SPLIT).unwrap();
        let stored = read_stored(&path).unwrap().unwrap();
        assert_eq!(stored.owner(), BrokerOwner::External);
        assert_eq!(stored.hub_url(), "nats://127.0.0.1:4322");
        assert_eq!(stored.agent_url(), "nats://10.8.0.1:4322");
    }

    #[test]
    fn invalid_stored_values_fail_with_an_actionable_error() {
        for (owner, hub, agent, field) in [
            (
                "hub",
                "http://127.0.0.1:4222",
                "nats://10.8.0.1:4222",
                "hub_url",
            ),
            (
                "hub",
                "nats://127.0.0.1:4222",
                "nats://a b:4222",
                "agent_url",
            ),
            (
                "hub",
                "nats://user:pass@127.0.0.1:4222",
                "nats://10.8.0.1:4222",
                "credentials",
            ),
            (
                "hub",
                "nats://127.0.0.1:4222",
                "nats://token@10.8.0.1:4222",
                "credentials",
            ),
            (
                "somebody",
                "nats://127.0.0.1:4222",
                "nats://10.8.0.1:4222",
                "owner",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = database(&dir, &[CREATE_TABLE]);
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "INSERT INTO hub_broker_settings VALUES (1, ?1, ?2, ?3, '')",
                    [owner, hub, agent],
                )
                .unwrap();
            let err = format!("{:#}", read_stored(&path).unwrap_err());
            assert!(err.contains(field), "{err}");
            assert!(err.contains("delete it to use ORBIT_NATS_URL"), "{err}");
            assert!(!err.contains("pass"), "{err}");
        }
    }

    /// The startup order: the Hub resolves its broker before it migrates, so the read sees a fresh database first
    /// and, after the real migrations and a stored record, the record, while the Hub's own WAL connection is open.
    #[test]
    fn the_pre_connect_read_follows_the_real_migrations() {
        use laravel::crypt::{Cipher, Encrypter};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        assert_eq!(read_stored(&path).unwrap(), None);
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let app = crate::testing::file_builder(&path, &key, agent).create();
        laravel::testing::__run(app.scope(async || {
            assert_eq!(get().await.ok(), None, "no table before migrations");
            assert_eq!(
                read_stored(&path).unwrap(),
                None,
                "an unmigrated database reads like no row"
            );
            crate::app::migrate().await.unwrap();
            assert_eq!(
                read_stored(&path).unwrap(),
                None,
                "a migrated database without a row"
            );
            let settings = BrokerSettings::new(
                BrokerOwner::External,
                "nats://127.0.0.1:4322",
                "nats://10.8.0.1:4323",
            )
            .unwrap();
            put(&settings).await.unwrap();
            assert_eq!(read_stored(&path).unwrap(), Some(settings));
        }));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_migrated_table_stores_one_record() {
        assert_eq!(get().await.unwrap(), None);
        let first = BrokerSettings::new(
            BrokerOwner::Hub,
            "nats://127.0.0.1:4222",
            "nats://10.8.0.1:4222",
        )
        .unwrap();
        put(&first).await.unwrap();
        let moved = BrokerSettings::new(
            BrokerOwner::External,
            "tls://broker.orbit:4222",
            "tls://broker.orbit:4222",
        )
        .unwrap();
        put(&moved).await.unwrap();
        assert_eq!(get().await.unwrap(), Some(moved));
        let columns =
            sql("SELECT group_concat(name, ',') FROM pragma_table_info('hub_broker_settings')")
                .unwrap()
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            columns,
            "id,owner,hub_url,agent_url,updated_at,adopted_at,adopted_placement,prior_settings",
            "addresses and adoption provenance only, no secrets"
        );
    }

    // ---- adoption ----

    const NODE: &str = "hub";

    fn hub_settings() -> BrokerSettings {
        BrokerSettings::new(
            BrokerOwner::Hub,
            "nats://127.0.0.1:4222",
            "nats://10.44.0.1:4222",
        )
        .unwrap()
    }

    async fn agentless_hub() -> NodeIdentity {
        crate::db::access::insert_operator_node(NODE, "10.44.0.1", "linux", chrono::Utc::now())
            .await
            .unwrap();
        node_identity(NODE).await.unwrap().unwrap()
    }

    async fn checked_in(name: &str) -> NodeIdentity {
        crate::db::insert_node(name, "10.0.0.9", &[], chrono::Utc::now())
            .await
            .unwrap();
        sql("UPDATE nodes SET seal_key = 'seal', version = '1' WHERE name = ?1")
            .unwrap()
            .bind(name)
            .statement()
            .await
            .unwrap();
        node_identity(name).await.unwrap().unwrap()
    }

    async fn nats_rows_now() -> Vec<(String, String, String)> {
        nats_rows().await.unwrap()
    }

    async fn provenance() -> Option<(Option<String>, Option<i64>, Option<String>)> {
        sql("SELECT adopted_at, adopted_placement, prior_settings FROM hub_broker_settings WHERE id = 1")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .map(|row| {
                (
                    row.try_get(0).unwrap(),
                    row.try_get(1).unwrap(),
                    row.try_get(2).unwrap(),
                )
            })
    }

    fn code(err: &AdoptError) -> &'static str {
        err.code()
            .unwrap_or_else(|| panic!("a database failure: {err}"))
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn adopt_records_the_placement_settings_and_provenance_then_unadopt_removes_them() {
        let hub = agentless_hub().await;
        let adopted = adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(
            adopted,
            Adopted::Recorded {
                placement_created: true
            }
        );
        let rows = nats_rows_now().await;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), (NODE, "active"));
        assert_eq!(get().await.unwrap(), Some(hub_settings()));
        let (adopted_at, placement, prior) = provenance().await.unwrap();
        assert_eq!(adopted_at.as_deref(), Some(rows[0].2.as_str()));
        assert_eq!(placement, Some(1));
        assert_eq!(prior, None, "no settings were stored before");
        let node = crate::db::get_node(NODE).await.unwrap().unwrap();
        assert!(!node.agent, "the serving Hub stays agentless");
        assert_eq!(node.seal_key, None);

        let undone = unadopt(NODE).await.unwrap();
        assert_eq!(
            undone,
            Unadopted {
                placement_removed: true,
                restored: None
            }
        );
        assert!(nats_rows_now().await.is_empty());
        assert_eq!(get().await.unwrap(), None, "the environment applies again");
        assert!(
            crate::db::get_node(NODE).await.unwrap().is_some(),
            "the node stays"
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn adopt_again_with_the_same_settings_is_idempotent() {
        let hub = agentless_hub().await;
        adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap();
        let first = provenance().await;
        let again = adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(again, Adopted::Unchanged);
        assert_eq!(provenance().await, first, "nothing was rewritten");
        assert_eq!(nats_rows_now().await.len(), 1);

        let other = BrokerSettings::new(
            BrokerOwner::Hub,
            "nats://127.0.0.1:4322",
            "nats://10.44.0.1:4322",
        )
        .unwrap();
        let err = adopt(&hub, &other, chrono::Utc::now()).await.unwrap_err();
        assert_eq!(code(&err), "broker.adopt_settings_conflict");
        assert_eq!(get().await.unwrap(), Some(hub_settings()));
    }

    /// A managed node that already holds an active `nats` role keeps it: adoption records only the settings, and undo
    /// puts back the settings it replaced without removing the placement.
    #[laravel::test(app = crate::testing::testing)]
    async fn adopt_keeps_an_existing_placement_and_unadopt_restores_the_prior_settings() {
        let broker = checked_in("broker-1").await;
        crate::db::set_role("broker-1", "nats", "active", chrono::Utc::now())
            .await
            .unwrap();
        let prior = BrokerSettings::new(
            BrokerOwner::External,
            "nats://10.8.0.5:4222",
            "nats://10.8.0.5:4222",
        )
        .unwrap();
        put(&prior).await.unwrap();
        let prior_updated: String = sql("SELECT updated_at FROM hub_broker_settings")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        let verified = BrokerSettings::new(
            BrokerOwner::External,
            "tls://10.8.0.5:4222",
            "tls://10.8.0.5:4222",
        )
        .unwrap();
        let adopted = adopt(&broker, &verified, chrono::Utc::now()).await.unwrap();
        assert_eq!(
            adopted,
            Adopted::Recorded {
                placement_created: false
            }
        );
        assert_eq!(provenance().await.unwrap().1, Some(0));
        assert_eq!(get().await.unwrap(), Some(verified));

        let undone = unadopt("broker-1").await.unwrap();
        assert_eq!(
            undone,
            Unadopted {
                placement_removed: false,
                restored: Some(prior.clone())
            }
        );
        assert_eq!(get().await.unwrap(), Some(prior));
        assert_eq!(provenance().await.unwrap(), (None, None, None));
        let updated: String = sql("SELECT updated_at FROM hub_broker_settings")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated, prior_updated);
        assert_eq!(
            nats_rows_now().await.len(),
            1,
            "the placement it found stays"
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn adopt_refuses_another_holder_an_ambiguous_placement_and_another_owner() {
        let hub = agentless_hub().await;
        // A failed nats row on a node that never checked in: other_role_holder used to ignore it, adoption does not.
        crate::db::insert_node("old", "10.0.0.7", &["nats".to_owned()], chrono::Utc::now())
            .await
            .unwrap();
        crate::db::fail_pending_roles("old", &["nats".to_owned()])
            .await
            .unwrap();
        let err = adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap_err();
        assert_eq!(code(&err), "broker.adopt_role_conflict");
        crate::db::delete_role("old", "nats").await.unwrap();

        crate::db::set_role(NODE, "nats", "removing", chrono::Utc::now())
            .await
            .unwrap();
        let err = adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap_err();
        assert_eq!(code(&err), "broker.adopt_placement_ambiguous");
        crate::db::delete_role(NODE, "nats").await.unwrap();

        put(&BrokerSettings::new(
            BrokerOwner::External,
            "nats://10.8.0.5:4222",
            "nats://10.8.0.5:4222",
        )
        .unwrap())
        .await
        .unwrap();
        let err = adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap_err();
        assert_eq!(code(&err), "broker.adopt_settings_conflict");
        assert!(nats_rows_now().await.is_empty(), "nothing was written");
        assert_eq!(provenance().await.unwrap().0, None);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn adopt_refuses_a_changed_or_missing_node_and_running_lifecycle_work() {
        let hub = agentless_hub().await;
        let mut stale = hub.clone();
        stale.wireguard_ip = Some("10.44.0.2".into());
        let err = adopt(&stale, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap_err();
        assert_eq!(code(&err), "broker.adopt_node_changed");

        let mut ghost = hub.clone();
        ghost.name = "ghost".into();
        let err = adopt(&ghost, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap_err();
        assert_eq!(code(&err), "broker.adopt_node_missing");

        sql(
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             VALUES ('op', (SELECT id FROM nodes WHERE name = ?1), 'node.converge', '{}', 'running', '2026-12-18 00:00:00+00:00')",
        )
        .unwrap()
        .bind(NODE)
        .statement()
        .await
        .unwrap();
        let err = adopt(&hub, &hub_settings(), chrono::Utc::now())
            .await
            .unwrap_err();
        assert_eq!(code(&err), "broker.adopt_operation_running");
        assert!(nats_rows_now().await.is_empty());
        assert_eq!(get().await.unwrap(), None);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn unadopt_refuses_after_any_drift() {
        let hub = agentless_hub().await;
        let err = unadopt(NODE).await.unwrap_err();
        assert_eq!(code(&err), "broker.unadopt_not_adopted");

        // The settings changed after the adoption.
        adopt(
            &hub,
            &hub_settings(),
            chrono::Utc::now() - chrono::Duration::seconds(5),
        )
        .await
        .unwrap();
        put(&hub_settings()).await.unwrap();
        let err = unadopt(NODE).await.unwrap_err();
        assert_eq!(code(&err), "broker.unadopt_drift");
        assert_eq!(nats_rows_now().await.len(), 1, "nothing was undone");

        // Start again: the placement the adoption created was replaced.
        sql("DELETE FROM hub_broker_settings")
            .unwrap()
            .statement()
            .await
            .unwrap();
        crate::db::delete_role(NODE, "nats").await.unwrap();
        adopt(
            &hub,
            &hub_settings(),
            chrono::Utc::now() - chrono::Duration::seconds(5),
        )
        .await
        .unwrap();
        crate::db::delete_role(NODE, "nats").await.unwrap();
        crate::db::set_role(NODE, "nats", "active", chrono::Utc::now())
            .await
            .unwrap();
        let err = unadopt(NODE).await.unwrap_err();
        assert_eq!(code(&err), "broker.unadopt_drift");

        // The role went to another node, or the wrong node is named.
        crate::db::delete_role(NODE, "nats").await.unwrap();
        let err = unadopt(NODE).await.unwrap_err();
        assert_eq!(code(&err), "broker.unadopt_drift");
        assert!(get().await.unwrap().is_some(), "the settings stay");
    }

    /// SQLite itself refuses a second `nats` row in any status; adoption maps it to a refusal.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_singleton_index_keeps_one_nats_row() {
        agentless_hub().await;
        crate::db::insert_node("b", "10.0.0.8", &[], chrono::Utc::now())
            .await
            .unwrap();
        crate::db::set_role(NODE, "nats", "failed", chrono::Utc::now())
            .await
            .unwrap();
        let err = sql("INSERT INTO node_roles (node, role, status, created_at)
                       VALUES ((SELECT id FROM nodes WHERE name = 'b'), 'nats', 'failed', '2026-12-18 00:00:00+00:00')")
        .unwrap()
        .statement()
        .await
        .unwrap_err();
        let db = err.downcast_ref::<laravel::db::DatabaseError>().unwrap();
        assert!(db.is_unique_violation(), "{err}");
        assert!(matches!(
            AdoptError::of(err),
            AdoptError::Refused(Refusal {
                code: "broker.adopt_role_conflict",
                ..
            })
        ));
        assert_eq!(
            crate::db::other_role_holder("nats", "b")
                .await
                .unwrap()
                .as_deref(),
            Some(NODE),
            "a failed nats row counts as a holder"
        );
        sql("INSERT INTO node_roles (node, role, status, created_at)
             VALUES ((SELECT id FROM nodes WHERE name = 'b'), 'hub', 'active', '2026-12-18 00:00:00+00:00')")
        .unwrap()
        .statement()
        .await
        .expect("other roles stay unconstrained");
    }

    /// Another writer holding SQLite's write lock past the busy timeout is a clean `broker.adopt_busy`, and nothing is
    /// written.
    #[test]
    fn adopt_maps_a_held_write_lock_to_adopt_busy() {
        use laravel::crypt::{Cipher, Encrypter};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let app = crate::testing::file_builder(&path, &key, agent).create();
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let hub = agentless_hub().await;
            let other = rusqlite::Connection::open(&path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            let err = adopt(&hub, &hub_settings(), chrono::Utc::now())
                .await
                .unwrap_err();
            other.execute_batch("ROLLBACK").unwrap();
            assert_eq!(code(&err), "broker.adopt_busy");
            assert!(!err.to_string().contains("database is locked"), "{err}");
            assert!(nats_rows_now().await.is_empty());
            assert_eq!(get().await.unwrap(), None);
            let err = unadopt(NODE).await.unwrap_err();
            assert_eq!(code(&err), "broker.unadopt_not_adopted");
        }));
    }

    /// The migration drops a duplicate `failed` `nats` row of a node that never checked in, and stops on a real
    /// duplicate.
    #[test]
    fn the_migration_resolves_only_stale_duplicate_nats_rows() {
        for (checked_in, migrates) in [(false, true), (true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hub.db");
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
            let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
            let app = crate::testing::file_builder(&path, &key, agent).create();
            laravel::testing::__run(app.scope(async || {
                crate::app::migrate().await.unwrap();
                crate::testing::before_node_ids().await;
            }));
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "DROP INDEX node_roles_single_nats;
                 ALTER TABLE hub_broker_settings DROP COLUMN adopted_at;
                 ALTER TABLE hub_broker_settings DROP COLUMN adopted_placement;
                 ALTER TABLE hub_broker_settings DROP COLUMN prior_settings;
                 DELETE FROM migrations WHERE migration LIKE '%broker_adoption';
                 INSERT INTO nodes (name, host, platform, agent, created_at, seal_key)
                     VALUES ('a', '10.0.0.1', 'linux', 1, '2026-12-01T00:00:00Z', 'seal'),
                            ('b', '10.0.0.2', 'linux', 1, '2026-12-01T00:00:00Z', {});
                 INSERT INTO node_roles VALUES ('a', 'nats', 'active', '2026-12-01T00:00:00Z'),
                                               ('b', 'nats', 'failed', '2026-12-01T00:00:00Z');",
                if checked_in { "'seal'" } else { "NULL" }
            ))
            .unwrap();
            drop(conn);
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
            let app = crate::testing::file_builder(&path, &key, agent).create();
            let result = laravel::testing::__run(app.scope(async || crate::app::migrate().await));
            assert_eq!(result.is_ok(), migrates, "{result:?}");
            let conn = rusqlite::Connection::open(&path).unwrap();
            let rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM node_roles WHERE role = 'nats'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(rows, if migrates { 1 } else { 2 });
            if !migrates {
                assert!(format!("{:?}", result.unwrap_err()).contains("a, b"));
            }
        }
    }
}
