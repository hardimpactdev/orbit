//! Operator firewall rules: one allow or deny per node, port, protocol and source, with its lifecycle status and the
//! drift last read from the node.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::Serialize;

use super::{Result, opt_time, sql, time, ts};

/// Where a rule is in its lifecycle.
pub mod status {
    /// Recorded; the agent has not applied it yet.
    pub const PROVISIONING: &str = "provisioning";
    /// The agent applied it.
    pub const ACTIVE: &str = "active";
    /// The agent could not apply or remove it; `error_code` says why.
    pub const FAILED: &str = "failed";
    /// The agent is removing it.
    pub const REMOVING: &str = "removing";
}

/// How the node's table compares with a rule.
pub mod drift {
    pub const IN_SYNC: &str = "in_sync";
    pub const CHANGED_ON_NODE: &str = "changed_on_node";
    pub const MISSING_ON_NODE: &str = "missing_on_node";
    pub const UNMANAGED_ON_NODE: &str = "unmanaged_on_node";
    pub const UNVERIFIABLE: &str = "unverifiable";
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rule {
    pub id: i64,
    pub node: String,
    pub label: Option<String>,
    /// `allow` or `deny`.
    pub action: String,
    /// `any`, an address or a CIDR, in canonical form.
    pub source: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: String,
    /// One port or a range `first:last`.
    pub port: String,
    pub status: String,
    pub error_code: Option<String>,
    pub drift: String,
    /// When the drift was last read from the node.
    pub drift_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// `SELECT <every column> FROM firewall_rules <tail>`.
macro_rules! select {
    ($tail:literal) => {
        concat!(
            "SELECT id, node, label, action, source, protocol, port, status, error_code, drift, drift_at, created_at, \
             updated_at FROM firewall_rules ",
            $tail
        )
    };
}

fn row(r: &AnyRow) -> Result<Rule> {
    Ok(Rule {
        id: r.try_get(0)?,
        node: r.try_get(1)?,
        label: r.try_get(2)?,
        action: r.try_get(3)?,
        source: r.try_get(4)?,
        protocol: r.try_get(5)?,
        port: r.try_get(6)?,
        status: r.try_get(7)?,
        error_code: r.try_get(8)?,
        drift: r.try_get(9)?,
        drift_at: opt_time(r, 10)?,
        created_at: time(r, 11)?,
        updated_at: time(r, 12)?,
    })
}

/// The rule `id` of `node`.
pub async fn get(node: &str, id: i64) -> Result<Option<Rule>> {
    sql(select!("WHERE node = ?1 AND id = ?2"))?
        .bind(node)
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

/// The node's rules on this port and source, any protocol: the rules a new rule's identity meets.
pub async fn on_port(node: &str, port: &str, source: &str) -> Result<Vec<Rule>> {
    sql(select!(
        "WHERE node = ?1 AND port = ?2 AND source = ?3 ORDER BY id"
    ))?
    .bind(node)
    .bind(port)
    .bind(source)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Every rule of `node`, or of every node, by node then id.
pub async fn list(node: Option<&str>) -> Result<Vec<Rule>> {
    sql(select!("WHERE ?1 IS NULL OR node = ?1 ORDER BY node, id"))?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

/// A new rule, `provisioning`, with its drift unverifiable until the node is read.
pub struct NewRule<'a> {
    pub node: &'a str,
    pub action: &'a str,
    pub port: &'a str,
    pub protocol: &'a str,
    pub source: &'a str,
    pub label: Option<&'a str>,
}

pub async fn insert(r: &NewRule<'_>, now: DateTime<Utc>) -> Result<i64> {
    let now = ts(now);
    sql("INSERT INTO firewall_rules (node, action, port, protocol, source, label, status, drift, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9) RETURNING id")?
    .bind(r.node)
    .bind(r.action)
    .bind(r.port)
    .bind(r.protocol)
    .bind(r.source)
    .bind(r.label)
    .bind(status::PROVISIONING)
    .bind(drift::UNVERIFIABLE)
    .bind(&now)
    .scalar::<i64>()
    .await?
    .ok_or_else(|| laravel::Error::msg("firewall rule insert returned no id"))
}

/// A repeat of a rule's identity and action: `provisioning` again, with the new label when one is given.
pub async fn reprovision(id: i64, label: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE firewall_rules SET status = ?4, error_code = NULL, label = coalesce(?2, label), updated_at = ?3
         WHERE id = ?1")?
    .bind(id)
    .bind(label)
    .bind(ts(now))
    .bind(status::PROVISIONING)
    .statement()
    .await?;
    Ok(())
}

/// Sets the status; `error_code` is kept only for `failed`.
pub async fn set_status(
    id: i64,
    status: &str,
    error_code: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE firewall_rules SET status = ?2, error_code = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(error_code)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Records the drift read from the node.
pub async fn set_drift(id: i64, drift: &str, at: DateTime<Utc>) -> Result<()> {
    sql("UPDATE firewall_rules SET drift = ?2, drift_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(drift)
        .bind(ts(at))
        .statement()
        .await?;
    Ok(())
}

pub async fn delete(id: i64) -> Result<()> {
    sql("DELETE FROM firewall_rules WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
}

/// The published ports of the database servers on `node`.
pub async fn database_ports(node: &str) -> Result<Vec<u16>> {
    sql("SELECT port FROM database_servers WHERE node = ?1 ORDER BY port")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(|r| {
            let port: i64 = r.try_get(0)?;
            u16::try_from(port)
                .map_err(|_| laravel::Error::msg(format!("database server port {port}")))
        })
        .collect()
}

/// Whether a firewall Operation (`firewall.allow`, `firewall.deny`, `firewall.remove`) still runs on `node`.
pub async fn change_running(node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT 1 FROM operations WHERE node = ?1 AND status = 'running'
         AND kind IN ('firewall.allow', 'firewall.deny', 'firewall.remove') LIMIT 1",
    )?
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// The input of the node's newest `node.add` Operation, where node add recorded its SSH, HTTP and HTTPS ports.
pub async fn node_add_input(node: &str) -> Result<serde_json::Value> {
    let params = sql(
        "SELECT params FROM operations WHERE node = ?1 AND kind = 'node.add' ORDER BY created_at DESC LIMIT 1",
    )?
    .bind(node)
    .scalar::<String>()
    .await?;
    Ok(params
        .and_then(|p| serde_json::from_str(&p).ok())
        .unwrap_or(serde_json::Value::Null))
}

/// What the Gateway protects on `node`: the ports Orbit keeps open there, derived from the
/// Gateway's live configuration, `node.add`'s ports, any adopted Caddy, the node's roles, and
/// its database servers.
pub async fn protected(
    node: &crate::db::Node,
    gateway: crate::firewall::GatewayPorts,
) -> Result<Vec<crate::firewall::Protected>> {
    let roles: Vec<String> = node.roles.iter().map(|r| r.role.clone()).collect();
    let mut ports = crate::firewall::NodePorts::from_node_add(&node_add_input(&node.name).await?);
    ports.adopted_https = crate::db::caddy::get(&node.name)
        .await?
        .filter(|a| {
            a.status == crate::db::caddy::status::ADOPTED
                || a.status == crate::db::caddy::status::RELOCATED
        })
        .and_then(|a| u16::try_from(a.https_port).ok())
        .filter(|p| *p > 0);
    Ok(crate::firewall::protected(
        &roles,
        gateway,
        ports,
        &database_ports(&node.name).await?,
    ))
}
