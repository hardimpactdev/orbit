//! Stored Clusters and their exclusive node memberships.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;

use super::firewall::{Lan, lan_changed};
use super::{Result, json, sql, time, ts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Inactive,
    Active,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Active => "active",
        }
    }
}

/// How clients reach a Cluster's private names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The Cluster's Router answers its private names. Without an active Router, an active Cluster serves none.
    #[default]
    Router,
    /// Each private name answers its owning member's address over direct HTTPS. Only `cluster:mode:set` records it,
    /// after it proves every name: losing or clearing a Router never selects it.
    Direct,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Router => "router",
            Self::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Cluster {
    pub id: i64,
    pub name: String,
    pub tld: Option<String>,
    pub state: State,
    /// The explicit routing mode (`router` for every Cluster that never switched).
    pub mode: Mode,
    pub router: Option<String>,
    pub router_status: Option<String>,
    pub retiring_router: Option<String>,
    pub nodes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Cluster {
    /// Whether a Router change could be needed to apply a new state.
    pub fn has_router(&self) -> bool {
        self.router.is_some() || self.retiring_router.is_some()
    }

    pub fn active_router(&self) -> Option<&str> {
        (self.state == State::Active && self.router_status.as_deref() == Some("active"))
            .then_some(self.router.as_deref())
            .flatten()
    }

    /// [`answering`] for the member `owner`. A Router, one that is to be and one that goes answer for their own Routes all along.
    pub fn answering<'a>(&'a self, owner: &'a str) -> Option<&'a str> {
        if [self.router.as_deref(), self.retiring_router.as_deref()].contains(&Some(owner)) {
            return Some(owner);
        }
        let settled = self.retiring_router.is_none()
            && matches!(self.router_status.as_deref(), None | Some("active"));
        settled.then(|| self.active_router().unwrap_or(owner))
    }
}

/// The node that answers the clients of `owner`'s private Routes: the active Router of its Cluster, else itself. None while a
/// Cluster change decides that.
pub async fn answering(owner: &str) -> Result<Option<String>> {
    let Some(cluster) = for_member(owner).await? else {
        return Ok(Some(owner.to_owned()));
    };
    Ok(cluster.answering(owner).map(str::to_owned))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fields {
    pub name: String,
    pub tld: Option<String>,
}

impl From<&Cluster> for Fields {
    fn from(cluster: &Cluster) -> Self {
        Self {
            name: cluster.name.clone(),
            tld: cluster.tld.clone(),
        }
    }
}

async fn read(id: Option<i64>) -> Result<Vec<Cluster>> {
    sql(
        "SELECT c.id, c.name, c.tld, c.state, (SELECT name FROM nodes WHERE id = c.router), c.router_status,
                (SELECT name FROM nodes WHERE id = c.retiring_router), c.created_at, c.updated_at,
                (SELECT json_group_array(name) FROM
                    (SELECT n.name FROM cluster_nodes m JOIN nodes n ON n.id = m.node WHERE m.cluster_id = c.id
                     ORDER BY n.name)),
                c.routing_mode
         FROM clusters c WHERE ?1 IS NULL OR c.id = ?1 ORDER BY c.name, c.id",
    )?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

fn row(row: &Row) -> Result<Cluster> {
    let state = match row.try_get::<String>(3)?.as_str() {
        "inactive" => State::Inactive,
        "active" => State::Active,
        _ => return Err(laravel::Error::msg("invalid stored Cluster state")),
    };
    let mode = match row.try_get::<String>(10)?.as_str() {
        "router" => Mode::Router,
        "direct" => Mode::Direct,
        _ => return Err(laravel::Error::msg("invalid stored Cluster routing mode")),
    };
    Ok(Cluster {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        tld: row.try_get(2)?,
        state,
        mode,
        router: row.try_get(4)?,
        router_status: row.try_get(5)?,
        retiring_router: row.try_get(6)?,
        nodes: json(row, 9)?,
        created_at: time(row, 7)?,
        updated_at: time(row, 8)?,
    })
}

pub async fn list() -> Result<Vec<Cluster>> {
    read(None).await
}

pub async fn get(id: i64) -> Result<Option<Cluster>> {
    Ok(read(Some(id)).await?.pop())
}

/// Checks unique fields in the same transaction that will write them.
pub async fn conflicts(fields: &Fields, except: Option<i64>) -> Result<(bool, bool)> {
    let row = sql("SELECT
        EXISTS (SELECT 1 FROM clusters WHERE name = ?1 AND (?3 IS NULL OR id <> ?3)),
        EXISTS (SELECT 1 FROM clusters WHERE tld = ?2 AND (?3 IS NULL OR id <> ?3))")?
    .bind(&fields.name)
    .bind(&fields.tld)
    .bind(except)
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("Cluster conflict check returned no row"))?;
    Ok((row.try_get::<i64>(0)? != 0, row.try_get::<i64>(1)? != 0))
}

pub async fn insert(fields: &Fields, now: DateTime<Utc>) -> Result<i64> {
    sql("INSERT INTO clusters (name, tld, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3) RETURNING id")?
    .bind(&fields.name)
    .bind(&fields.tld)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert cluster returned no id"))
}

pub async fn update(id: i64, fields: &Fields, now: DateTime<Utc>) -> Result<()> {
    // The retired `old_orbit_upstream` column requires a TLD while it is set, so an update clears it.
    sql("UPDATE clusters SET name = ?2, tld = ?3, old_orbit_upstream = NULL, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(&fields.name)
        .bind(&fields.tld)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

pub async fn delete(id: i64) -> Result<()> {
    lan_changed(Lan::Cluster(id)).await?;
    sql("DELETE FROM clusters WHERE id = ?1")?
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

pub async fn set_state(id: i64, state: State, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE clusters SET state = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(state.as_str())
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

async fn touch(id: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE clusters SET updated_at = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

#[derive(Debug)]
pub struct Membership {
    pub cluster_id: Option<i64>,
    pub lan_ip: Option<String>,
}

pub async fn membership(node: &str) -> Result<Option<Membership>> {
    sql("SELECT m.cluster_id, n.lan_ip FROM nodes n
         LEFT JOIN cluster_nodes m ON m.node = n.id WHERE n.name = ?1")?
    .bind(node)
    .select_one()
    .await?
    .map(|r| {
        Ok(Membership {
            cluster_id: r.try_get(0)?,
            lan_ip: r.try_get(1)?,
        })
    })
    .transpose()
}

pub async fn lan_ip_holder(id: i64, node: &str, ip: &str) -> Result<Option<String>> {
    sql(
        "SELECT n.name FROM cluster_nodes m JOIN nodes n ON n.id = m.node
         WHERE m.cluster_id = ?1 AND n.name <> ?2 AND n.lan_ip = ?3 ORDER BY n.name LIMIT 1",
    )?
    .bind(id)
    .bind(node)
    .bind(ip)
    .scalar::<String>()
    .await
}

/// Includes pending Routes so a publication in progress is subject to the same guard.
pub async fn has_private_routes(id: i64, candidate: Option<&str>) -> Result<bool> {
    let found = sql("SELECT 1 FROM routes r WHERE r.publication = 'private'
         AND r.status IN ('pending', 'active') AND (r.node = (SELECT id FROM nodes WHERE name = ?2) OR EXISTS
           (SELECT 1 FROM cluster_nodes m WHERE m.cluster_id = ?1 AND m.node = r.node))
         LIMIT 1")?
    .bind(id)
    .bind(candidate)
    .scalar::<i64>()
    .await?;
    Ok(found.is_some())
}

/// Cluster records whose membership or Router names refer to this node.
pub async fn referencing_node(node: &str) -> Result<Vec<i64>> {
    sql("SELECT cluster_id FROM cluster_nodes WHERE node = (SELECT id FROM nodes WHERE name = ?1)
         UNION SELECT id FROM clusters WHERE router = (SELECT id FROM nodes WHERE name = ?1) OR retiring_router = (SELECT id FROM nodes WHERE name = ?1) ORDER BY 1")?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

pub async fn add_member(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO cluster_nodes (node, cluster_id, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3)")?
        .bind(node)
        .bind(id)
        .bind(ts(now))
        .statement()
        .await?;
    lan_changed(Lan::Cluster(id)).await?;
    touch(id, now).await
}

pub async fn remove_member(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    lan_changed(Lan::Cluster(id)).await?;
    sql("DELETE FROM cluster_nodes WHERE cluster_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2)")?
        .bind(id)
        .bind(node)
        .statement()
        .await?;
    touch(id, now).await
}

pub async fn for_member(node: &str) -> Result<Option<Cluster>> {
    match membership(node).await?.and_then(|m| m.cluster_id) {
        Some(id) => get(id).await,
        None => Ok(None),
    }
}

pub async fn set_router(
    id: i64,
    router: Option<&str>,
    status: Option<&str>,
    retiring: Option<&str>,
    state: State,
    now: DateTime<Utc>,
) -> Result<()> {
    sql(
        "UPDATE clusters SET router = COALESCE((SELECT id FROM nodes WHERE name = ?2), ?2), router_status = ?3, retiring_router = COALESCE((SELECT id FROM nodes WHERE name = ?4), ?4),
            state = ?5, updated_at = ?6 WHERE id = ?1",
    )?
    .bind(id)
    .bind(router)
    .bind(status)
    .bind(retiring)
    .bind(state.as_str())
    .bind(ts(now))
    .statement()
    .await?;
    lan_changed(Lan::Cluster(id)).await
}

/// Records a Cluster's routing mode with its Router fields in one statement.
pub async fn set_routing(
    id: i64,
    mode: Mode,
    router: Option<&str>,
    status: Option<&str>,
    retiring: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql(
        "UPDATE clusters SET routing_mode = ?2, router = COALESCE((SELECT id FROM nodes WHERE name = ?3), ?3), router_status = ?4, retiring_router = COALESCE((SELECT id FROM nodes WHERE name = ?5), ?5),
            updated_at = ?6 WHERE id = ?1",
    )?
    .bind(id)
    .bind(mode.as_str())
    .bind(router)
    .bind(status)
    .bind(retiring)
    .bind(ts(now))
    .statement()
    .await?;
    lan_changed(Lan::Cluster(id)).await
}

pub async fn private_routes(id: i64) -> Result<Vec<(String, String)>> {
    sql(
        "SELECT r.domain, (SELECT name FROM nodes WHERE id = r.node) FROM routes r JOIN cluster_nodes m ON m.node = r.node
         WHERE m.cluster_id = ?1 AND r.status = 'active' AND r.publication = 'private'
         ORDER BY r.domain",
    )?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// The ID of every private Route by its domain, also of those on a node that is about to join a Cluster.
pub async fn private_route_ids() -> Result<std::collections::BTreeMap<String, i64>> {
    sql("SELECT domain, id FROM routes WHERE publication = 'private'")?
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// Records that `node` holds, or is about to get, a configuration of Cluster `id` it is no member of, as the holder of the fleet
/// Mailpit does around its membership change. Its firewall admits the Routers there until [`finish_departure`].
pub async fn record_departure(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "INSERT INTO cluster_departures (node, cluster_id, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3)
         ON CONFLICT (node, cluster_id) DO NOTHING",
    )?
    .bind(node)
    .bind(id)
    .bind(ts(now))
    .statement()
    .await?;
    lan_changed(Lan::Node(node)).await
}

/// Records that a Router of Cluster `id`, the active or a former one, may hold another configuration than the records give it.
/// It is the same durable record as a departure and opens no firewall: only [`departing_mail_holders`] do.
pub async fn router_pending(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "INSERT INTO cluster_departures (node, cluster_id, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3)
         ON CONFLICT (node, cluster_id) DO NOTHING",
    )?
    .bind(node)
    .bind(id)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Since when `node` owes Cluster `id` something ([`router_pending`], [`rule_owed`]).
pub async fn owes_since(id: i64, node: &str) -> Result<Option<DateTime<Utc>>> {
    sql("SELECT created_at FROM cluster_departures
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND cluster_id IN (?2, -?2) ORDER BY created_at LIMIT 1")?
        .bind(node)
        .bind(id)
        .select_one()
        .await?
        .map(|row| super::time(&row, 0))
        .transpose()
}

/// Ends [`router_pending`]: `node` confirmed the configuration that the records of Cluster `id` give it.
pub async fn router_settled(id: i64, node: &str) -> Result<()> {
    sql("DELETE FROM cluster_departures WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND cluster_id = ?2")?
        .bind(node)
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// Records that `node` has yet to confirm the access rule that the records of Cluster `id` give its private Routes, as a member or
/// after it left. That is another record than [`router_pending`]: such a node has no proxies and never was a Router, so
/// nobody may admit it as one. It is stored under the negated id, which no Cluster has.
pub async fn rule_owed(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    router_pending(-id, node, now).await
}

/// Ends [`rule_owed`]: `node` confirmed its final rule.
pub async fn rule_confirmed(id: i64, node: &str) -> Result<()> {
    router_settled(-id, node).await
}

/// Where the records of [`site_closed`] begin, below those of [`rule_owed`]. No Cluster id gets this far.
const CLOSED: i64 = 1 << 40;

/// Records that Cluster `id` keeps the private production sites of `node` to WireGuard while it is no member that a Router fronts. The
/// node keeps that rule whatever becomes of the public Route or the role it was given for, so only this record can tell that
/// it has it. It is neither a departure nor a rule that is owed: nothing is due for it, and it opens nothing.
pub async fn site_closed(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    router_pending(-(CLOSED + id), node, now).await
}

/// Ends [`site_closed`]: `node` confirmed a final rule of the Cluster that is another one.
pub async fn site_opened(id: i64, node: &str) -> Result<()> {
    router_settled(-(CLOSED + id), node).await
}

/// Whether `node` is on record as closed by Cluster `id` ([`site_closed`]).
pub async fn is_site_closed(id: i64, node: &str) -> Result<bool> {
    let closed = sql("SELECT 1 FROM cluster_departures WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND cluster_id = ?2")?
        .bind(node)
        .bind(-(CLOSED + id))
        .select()
        .await?;
    Ok(!closed.is_empty())
}

/// The nodes that owe a rule ([`rule_owed`]), each with the Cluster.
pub async fn owed_rules() -> Result<Vec<(String, i64)>> {
    sql(
        "SELECT n.name, -d.cluster_id FROM cluster_departures d JOIN nodes n ON n.id = d.node
         WHERE d.cluster_id < 0 AND d.cluster_id > ?1 ORDER BY n.name, d.cluster_id",
    )?
    .bind(-CLOSED)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

pub async fn finish_departure(id: i64, node: &str) -> Result<()> {
    lan_changed(Lan::Node(node)).await?;
    sql("DELETE FROM cluster_departures WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND cluster_id = ?2")?
        .bind(node)
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// The Clusters whose configuration `node` has yet to drop or, as their Router, to take. A rule it owes is none ([`rule_owed`]).
pub async fn departures(node: &str) -> Result<Vec<i64>> {
    sql("SELECT cluster_id FROM cluster_departures WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND cluster_id > 0 ORDER BY cluster_id")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// The nodes that have yet to drop or take a Cluster's configuration, each with that Cluster.
pub async fn departing_nodes() -> Result<Vec<(String, i64)>> {
    departing(false).await
}

/// Those of [`departing_nodes`] that the Routers of a Cluster may still bring visitors though they are no members: the holder of
/// the fleet Mailpit serves both paths around its membership change. A Router that kept its configuration is none.
pub async fn departing_mail_holders() -> Result<Vec<(String, i64)>> {
    departing(true).await
}

async fn departing(mail_holders: bool) -> Result<Vec<(String, i64)>> {
    sql("SELECT n.name, d.cluster_id FROM cluster_departures d JOIN nodes n ON n.id = d.node
         WHERE d.cluster_id > 0 AND (NOT ?1 OR EXISTS (SELECT 1 FROM routes r WHERE r.node = d.node AND r.fleet_mailpit = 1)
             AND NOT EXISTS (SELECT 1 FROM cluster_nodes m WHERE m.node = d.node AND m.cluster_id = d.cluster_id))
         ORDER BY n.name, d.cluster_id")?
        .bind(i64::from(mail_holders))
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// The domain and status of every private Route whose site `node` may serve: also one that is being removed, until its Caddy
/// confirmed that.
pub async fn served_private_routes(node: &str) -> Result<Vec<(String, String)>> {
    sql(
        "SELECT domain, status FROM routes WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND publication = 'private'
         AND status IN ('pending', 'activating', 'active', 'removing') ORDER BY domain",
    )?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// The private domains the Cluster's members are withdrawing now.
pub async fn removing_private_domains(id: i64) -> Result<Vec<String>> {
    sql(
        "SELECT r.domain FROM routes r JOIN cluster_nodes m ON m.node = r.node
         WHERE m.cluster_id = ?1 AND r.status = 'removing' AND r.publication = 'private'
         ORDER BY r.domain",
    )?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// The fleet Mailpit's Route while it is active: its domain.
pub async fn fleet_mailpit() -> Result<Option<String>> {
    sql("SELECT domain FROM routes WHERE fleet_mailpit = 1 AND status = 'active' LIMIT 1")?
        .scalar::<String>()
        .await
}

/// The joining Node is checked alongside existing members before it has a membership row.
pub async fn routing_busy(id: i64, candidate: Option<&str>) -> Result<bool> {
    Ok(sql("WITH members(node) AS (
           SELECT node FROM cluster_nodes WHERE cluster_id = ?1
           UNION ALL SELECT id FROM nodes WHERE name = ?2
         )
         SELECT 1 FROM members m WHERE (
           EXISTS (SELECT 1 FROM routes r WHERE r.node = m.node AND r.status IN ('pending', 'activating')
                   AND r.publication = 'private')
           OR EXISTS (SELECT 1 FROM operations o WHERE o.status = 'running' AND (
                (o.node = m.node AND o.kind IN ('route.create', 'route.update', 'route.destroy',
                    'route.target_set', 'route.certificate_set', 'route.certificate_renew',
                    'route.caddy_converge', 'instance.destroy'))
                OR (o.kind = 'instance.transfer'
                    AND (o.node = m.node OR json_extract(o.params, '$.destination') = m.node))
                OR (o.kind = 'node.role_relocate' AND json_extract(o.params, '$.role') IN ('app-dev', 'app-prod')
                    AND (o.node = m.node OR json_extract(o.params, '$.from') = m.node))
           ))
         ) LIMIT 1")?
        .bind(id).bind(candidate).scalar::<i64>().await?.is_some())
}

pub async fn node_private_routes(node: &str) -> Result<Vec<(String, String)>> {
    sql("SELECT domain, (SELECT name FROM nodes WHERE id = node) FROM routes
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status = 'active' AND publication = 'private'
         ORDER BY domain")?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Covers the intervals before a joining Node and after a leaving Node has a membership row.
pub async fn membership_busy(node: &str) -> Result<bool> {
    Ok(sql("SELECT 1 FROM operations WHERE status = 'running'
         AND kind IN ('cluster.node_add', 'cluster.node_remove')
         AND json_extract(params, '$.node') = (SELECT id FROM nodes WHERE name = ?1) LIMIT 1")?
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
}

pub async fn router_busy(id: i64) -> Result<bool> {
    Ok(sql("SELECT 1 FROM operations WHERE status = 'running'
         AND kind IN ('cluster.router_set', 'cluster.router_unset', 'cluster.activate', 'cluster.deactivate',
                      'cluster.node_add', 'cluster.node_remove', 'cluster.mode_set')
         AND json_extract(params, '$.cluster_id') = ?1 LIMIT 1")?
        .bind(id).scalar::<i64>().await?.is_some())
}

/// Whether `node` ever was, or was about to be, the Router of Cluster `id`. Operations stay on record for good.
pub async fn was_router(id: i64, node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?2)
         AND (kind IN ('cluster.router_set', 'cluster.activate')
              OR kind = 'cluster.mode_set' AND json_extract(params, '$.mode') = 'router')
         AND json_extract(params, '$.cluster_id') = ?1 LIMIT 1",
    )?
    .bind(id)
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether `node` owns a private Route that is being published or is published.
pub async fn owns_private_routes(node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT 1 FROM routes WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND publication = 'private'
         AND status IN ('pending', 'activating', 'active') LIMIT 1",
    )?
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
}

/// A member's committed LAN address change its active Router Cluster has not converged on yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanRefresh {
    pub cluster_id: i64,
    /// Earlier LAN addresses the Router keeps admitting until the refresh succeeds.
    pub obsolete: Vec<String>,
    /// The upstream (`address:port`) the Router last applied for the member's sites. Live Router rebuilds keep it
    /// until the refresh has probed the member's new upstream. `None` when the member served no private Route
    /// through the Router.
    pub applied_upstream: Option<String>,
}

pub async fn lan_refresh(node: &str) -> Result<Option<LanRefresh>> {
    sql("SELECT cluster_id, obsolete, applied_upstream FROM cluster_lan_refreshes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .select_one()
        .await?
        .map(|r| {
            Ok(LanRefresh {
                cluster_id: r.try_get(0)?,
                obsolete: json(&r, 1)?,
                applied_upstream: r.try_get(2)?,
            })
        })
        .transpose()
}

/// Records a member's LAN change from `previous` to `next` for its Cluster's refresh, in the transaction that writes
/// the address. `applied` is the upstream the Router proxies the member's sites to before the change. An unfinished
/// refresh of the same member keeps its obsolete addresses and applied upstream: the Router
/// has not taken an unprobed upstream since.
pub async fn record_lan_refresh(
    id: i64,
    node: &str,
    previous: Option<&str>,
    next: Option<&str>,
    applied: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let pending = lan_refresh(node)
        .await?
        .filter(|pending| pending.cluster_id == id);
    let mut obsolete = pending
        .as_ref()
        .map_or_else(Vec::new, |pending| pending.obsolete.clone());
    if let Some(previous) = previous
        && !obsolete.iter().any(|ip| ip == previous)
    {
        obsolete.push(previous.to_owned());
    }
    obsolete.retain(|ip| Some(ip.as_str()) != next);
    obsolete.sort_unstable();
    let applied = match &pending {
        Some(pending) => pending.applied_upstream.clone(),
        None => applied.map(str::to_owned),
    };
    sql(
        "INSERT INTO cluster_lan_refreshes (node, cluster_id, obsolete, applied_upstream, created_at)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5)
         ON CONFLICT (node) DO UPDATE SET cluster_id = excluded.cluster_id, obsolete = excluded.obsolete,
             applied_upstream = excluded.applied_upstream,
             created_at = excluded.created_at",
    )?
    .bind(node)
    .bind(id)
    .bind(serde_json::to_string(&obsolete).expect("strings serialize"))
    .bind(applied)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Records that the Router now proxies an unfinished refresh's member at `upstream`, after it passed its probe.
pub async fn applied_lan_refresh_upstream(node: &str, upstream: Option<&str>) -> Result<()> {
    sql("UPDATE cluster_lan_refreshes SET applied_upstream = ?2 WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .bind(upstream)
        .statement()
        .await?;
    Ok(())
}

/// The nodes whose changed addresses their Cluster has not converged on yet: a member, or its Router. Until then no record says
/// where the Router's Caddy dials that member, or the Router's members.
pub async fn unfinished_address_changes() -> Result<Vec<String>> {
    sql("SELECT n.name FROM nodes n WHERE n.id IN (
             SELECT r.node FROM cluster_lan_refreshes r
             JOIN cluster_nodes m ON m.node = r.node AND m.cluster_id = r.cluster_id
             UNION SELECT node FROM cluster_router_lan_changes)")?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// The upstreams the Router last applied for the Cluster's current members whose refresh is unfinished, by member.
pub async fn applied_lan_upstreams(id: i64) -> Result<Vec<(String, String)>> {
    sql(
        "SELECT (SELECT name FROM nodes WHERE id = r.node), r.applied_upstream FROM cluster_lan_refreshes r
         JOIN cluster_nodes m ON m.node = r.node AND m.cluster_id = r.cluster_id
         WHERE r.cluster_id = ?1 AND r.applied_upstream IS NOT NULL ORDER BY (SELECT name FROM nodes WHERE id = r.node)",
    )?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Ends a member's refresh once its Cluster converged on its LAN address.
pub async fn finish_lan_refresh(node: &str) -> Result<()> {
    sql("DELETE FROM cluster_lan_refreshes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .statement()
        .await?;
    Ok(())
}

/// Ends every member's unfinished LAN refresh in the Cluster after a full Router apply.
pub async fn finish_cluster_lan_refreshes(id: i64) -> Result<()> {
    sql("DELETE FROM cluster_lan_refreshes WHERE cluster_id = ?1")?
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// The obsolete LAN addresses of the Cluster's current members, by member, that its Router still admits.
pub async fn obsolete_lan_sources(id: i64) -> Result<Vec<(String, Vec<String>)>> {
    sql(
        "SELECT (SELECT name FROM nodes WHERE id = r.node), r.obsolete FROM cluster_lan_refreshes r
         JOIN cluster_nodes m ON m.node = r.node AND m.cluster_id = r.cluster_id
         WHERE r.cluster_id = ?1 ORDER BY (SELECT name FROM nodes WHERE id = r.node)",
    )?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, json(r, 1)?)))
    .collect()
}

/// The active Router's committed LAN address change its Cluster has not converged on yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterLanChange {
    pub cluster_id: i64,
    /// The Router, which stays selected throughout the change.
    pub node: String,
    /// The Router's earlier LAN addresses that Route owners keep admitting until the change ends.
    pub obsolete: Vec<String>,
    pub recorded_at: DateTime<Utc>,
}

fn router_lan_change_row(r: &Row) -> Result<RouterLanChange> {
    Ok(RouterLanChange {
        cluster_id: r.try_get(0)?,
        node: r.try_get(1)?,
        obsolete: json(r, 2)?,
        recorded_at: super::time(r, 3)?,
    })
}

/// The Cluster's unfinished Router LAN change.
pub async fn router_lan_change(id: i64) -> Result<Option<RouterLanChange>> {
    sql("SELECT cluster_id, (SELECT name FROM nodes WHERE id = node), obsolete, created_at FROM cluster_router_lan_changes WHERE cluster_id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .map(|r| router_lan_change_row(&r))
        .transpose()
}

/// The unfinished Router LAN change of the Router `node`.
pub async fn router_lan_change_of(node: &str) -> Result<Option<RouterLanChange>> {
    sql("SELECT cluster_id, (SELECT name FROM nodes WHERE id = node), obsolete, created_at FROM cluster_router_lan_changes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .select_one()
        .await?
        .map(|r| router_lan_change_row(&r))
        .transpose()
}

/// Every unfinished Router LAN change, for recovery after a Hub restart.
pub async fn router_lan_changes() -> Result<Vec<RouterLanChange>> {
    sql("SELECT cluster_id, (SELECT name FROM nodes WHERE id = node), obsolete, created_at FROM cluster_router_lan_changes ORDER BY cluster_id")?
        .select()
        .await?
        .iter()
        .map(router_lan_change_row)
        .collect()
}

/// Records the Router's LAN change from `previous` to `next`, in the transaction that writes the address. An
/// unfinished change keeps the earlier addresses until Route owners accept the new sources.
pub async fn record_router_lan_change(
    id: i64,
    node: &str,
    previous: Option<&str>,
    next: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let pending = router_lan_change(id)
        .await?
        .filter(|pending| pending.node == node);
    let mut obsolete = pending
        .as_ref()
        .map_or_else(Vec::new, |pending| pending.obsolete.clone());
    if let Some(previous) = previous
        && !obsolete.iter().any(|ip| ip == previous)
    {
        obsolete.push(previous.to_owned());
    }
    obsolete.retain(|ip| Some(ip.as_str()) != next);
    obsolete.sort_unstable();
    sql(
        "INSERT INTO cluster_router_lan_changes (cluster_id, node, obsolete, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4)
         ON CONFLICT (cluster_id) DO UPDATE SET node = excluded.node, obsolete = excluded.obsolete,
             created_at = excluded.created_at",
    )?
    .bind(id)
    .bind(node)
    .bind(serde_json::to_string(&obsolete).expect("strings serialize"))
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Ends the Cluster's Router LAN change once the Cluster converged on the Router's current addresses.
pub async fn finish_router_lan_change(id: i64) -> Result<()> {
    sql("DELETE FROM cluster_router_lan_changes WHERE cluster_id = ?1")?
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// Ends any unfinished Router LAN change of `node`, outside an active Router Cluster.
pub async fn finish_router_lan_change_of(node: &str) -> Result<()> {
    sql("DELETE FROM cluster_router_lan_changes WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .statement()
        .await?;
    Ok(())
}

/// The members that own a private Route being published or published in the Cluster.
pub async fn private_route_owners(id: i64) -> Result<Vec<String>> {
    sql(
        "SELECT DISTINCT (SELECT name FROM nodes WHERE id = r.node) FROM routes r JOIN cluster_nodes m ON m.node = r.node
         WHERE m.cluster_id = ?1 AND r.publication = 'private'
         AND r.status IN ('pending', 'activating', 'active') ORDER BY (SELECT name FROM nodes WHERE id = r.node)",
    )?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}
