//! Operator firewall rules: one allow or deny per node, port, protocol and source, with its lifecycle status and the
//! drift last read from the node.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::{Deserialize, Serialize};

use orbit_proto::firewall::exposure::Access;
use orbit_proto::firewall::switch::Failure;
use orbit_proto::firewall::{Applied, Digest, Snapshot};
use uuid::Uuid;

use super::{Result, opt_time, sql, time, ts};
use crate::node_id::NodeId;

/// Where a rule is in its lifecycle.
pub mod status {
    /// Recorded; the agent has not applied it yet, or it waits ([`super::Rule::waiting`]).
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

/// What a node's row keeps of its firewall snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Numbered {
    /// The last revision and digest the Hub gave out: what the node should report. None before the first one.
    pub wanted: Option<Applied>,
    /// The rule change `wanted` carries out, until the node's answer or report settles it.
    pub change: Option<Change>,
    /// Something `wanted` was built from changed since ([`lan_changed`]), so no node is in sync with it.
    pub stale: bool,
    /// The node said it holds something this Hub never sent it. That stands, whatever the node says before or after, until
    /// an operator's converge gives out a higher number.
    pub conflict: bool,
    /// The node's addresses that `wanted` named for its peers, none of them while no peer could reach it. Its digest leaves
    /// them out ([`orbit_proto::firewall::Snapshot::digest`]). None while its agent takes none.
    pub peer_addresses: Option<BTreeSet<Ipv4Addr>>,
    /// The access the node confirmed last, which every ordinary snapshot carries. What somebody asked for since is in
    /// [`Self::switch`] alone, until the node confirms that too.
    pub access: Access,
    /// The [`Snapshot::strict_digest`] of `wanted`. None while the node's agent takes no exposures.
    pub exposures: Option<Digest>,
    /// What `wanted` held without the paths of running Operations.
    pub recorded: Option<Recorded>,
    /// What the Hub that a restore stopped gave the node after the backup, until this one decided about it.
    pub ahead: Option<Given>,
    /// The WireGuard addresses in the source sets of `wanted`. None while the node's agent takes no exposures.
    pub sources: Option<BTreeSet<IpAddr>>,
    /// The switch of the access, or the retirement of `ufw`, that runs or that the node has yet to settle. Nothing else is sent
    /// meanwhile.
    pub switch: Option<Box<Switch>>,
    /// The highest number ever given out or reserved here, also one that was taken back. The next one is above it.
    pub highest: u64,
}

/// A switch of a node's access, or with [`Self::retires`] of who decides on it, saved with its Operation before its order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switch {
    /// The Operation that carries it out.
    pub operation: Uuid,
    /// The id of its one order, under which the node keeps what became of it. It is never sent again.
    pub order: String,
    /// The access somebody asked for.
    pub access: Access,
    /// Its snapshot. The node may ask to have it confirmed for as long as the switch is open ([`issued`]).
    pub candidate: Given,
    /// What the node held, and confirmed, when this began. The row has the same for as long as this is open, or a later number that
    /// the node could not take ([`reserve_switch`]).
    pub former: Applied,
    pub former_access: Access,
    /// Whether the order may have gone out.
    pub sent: bool,
    /// Why the order never ran, once the node said so. It is not `sent` then.
    pub refused: Option<Failure>,
    /// What it retires `ufw` with. None for a switch of the access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retires: Option<Retires>,
}

/// What a retirement of `ufw` was asked for with. The node keeps its access, and Orbit's own table decides there afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retires {
    /// The waiting allows that the candidate holds ([`Rule::waiting`]). They wait until the node said that it kept the candidate.
    pub allows: BTreeSet<i64>,
    /// The digest of the rules in `ufw` that somebody accepted to lose, also when there are none.
    pub ufw_rules_sha256: Digest,
}

/// A number with what it was given for: that of a [`Switch`], or the one that a node got after the backup this database was
/// restored from (`hub_release::backup`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Given {
    #[serde(flatten)]
    pub applied: Applied,
    /// As [`Numbered::exposures`].
    pub exposures: Option<Digest>,
    /// As [`Numbered::peer_addresses`].
    pub peer_addresses: Option<BTreeSet<Ipv4Addr>>,
    /// As [`Numbered::sources`].
    pub sources: Option<BTreeSet<IpAddr>>,
    pub recorded: Recorded,
}

/// Leaves the number of `node` from the backup as it is, and forgets the one it got since.
pub async fn forget_ahead(node: &str) -> Result<()> {
    sql("UPDATE nodes SET firewall_ahead = NULL WHERE name = ?1")?
        .bind(node)
        .update()
        .await?;
    Ok(())
}

/// The policy that a node's records alone give it. The paths that running Operations opened come and go with them, and those of an
/// unresolved websocket listener with the doubt, so two numbers with the same one differ in nothing that anybody decided about the
/// node. The path of an unfinished attachment stays, so it counts as a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    /// The digest of what every node uses: the operator rules, the transport ports and the Cluster LAN.
    pub common: Digest,
    /// The [`Snapshot::strict_digest`]. None while the node's agent takes no exposures.
    pub strict: Option<Digest>,
}

impl std::fmt::Display for Recorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.common)?;
        self.strict
            .iter()
            .try_for_each(|strict| write!(f, " {strict}"))
    }
}

impl Serialize for Recorded {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Recorded {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl std::str::FromStr for Recorded {
    type Err = &'static str;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        let (common, strict) = match text.split_once(' ') {
            Some((common, strict)) => (common, Some(strict)),
            None => (text, None),
        };
        Ok(Self {
            common: common.parse()?,
            strict: strict.map(str::parse).transpose()?,
        })
    }
}

/// `nodes.firewall_sources`: [`Numbered::sources`], and the revision they are of. An earlier release gives numbers too, without
/// them.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Sources {
    pub revision: u64,
    pub addresses: BTreeSet<IpAddr>,
}

/// The access a node's row names.
pub(super) fn access(name: &str) -> Result<Access> {
    match name {
        "legacy" => Ok(Access::Legacy),
        "strict" => Ok(Access::Strict),
        other => Err(laravel::Error::msg(format!(
            "stored firewall access {other:?}"
        ))),
    }
}

/// Records the access that `node` itself said it confirmed. Nothing else changes it.
pub async fn confirm_access(node: &str, access: Access) -> Result<()> {
    let name = match access {
        Access::Legacy => "legacy",
        Access::Strict => "strict",
    };
    super::transaction(async |_| {
        // The last number was given for the former access.
        keep_revision(node).await?;
        sql("UPDATE nodes SET firewall_access = ?2 WHERE name = ?1")?
            .bind(node)
            .bind(name)
            .update()
            .await?;
        super::realtime::updated(super::realtime::Record::Node(node)).await
    })
    .await
}

/// Gives `node` another access as if it had confirmed it.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn set_access(node: &str, access: Access) -> Result<()> {
    confirm_access(node, access).await
}

impl Numbered {
    /// Whether `wanted` is the number of this `content`.
    #[must_use]
    pub fn names(&self, content: &Snapshot) -> bool {
        let addresses = self.peer_addresses.iter().flatten();
        addresses.eq(&content.peer_addresses)
            // An agent that takes no exposures misses none.
            && content
                .strict_digest()
                .is_none_or(|exposures| self.exposures == Some(exposures))
            && self
                .wanted
                .is_some_and(|wanted| wanted.digest == content.digest())
    }
}

/// A rule change sent to a node, saved before its order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// The Operation that carries it out.
    pub operation: Uuid,
    pub rule: i64,
    /// Whether it removes the rule rather than adds it.
    pub removes: bool,
    /// Whether the node held the rule before.
    pub held: bool,
}

/// How a [`Change`] ended, kept as a step of its Operation, so the job reads the same outcome after a Hub restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    /// The node holds the snapshot with it.
    Applied(Outcome),
    /// The node's own policy already opens what the rule asks for, so it holds no rule.
    Protected,
    /// The node does not hold it, for the reason this code names. An added rule stays out, a removed one stays in.
    Refused(String),
}

/// What the node holds after a change it applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Whether it held the rule before.
    pub held: bool,
    pub table: String,
    /// How many operator rules it holds.
    pub rules: usize,
    pub revision: u64,
}

/// How a [`Switch`] ended, kept as a step of its Operation, as [`Ended`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Switched {
    /// The node confirmed the access that was asked for, with this revision.
    Confirmed(u64),
    /// The node kept the access it had.
    Reverted(Failure),
}

/// The Operation step [`settle`] records.
const ENDED: &str = "firewall.ended";

/// How the change of Operation `operation` ended, once [`settle`] recorded it.
pub async fn ended(operation: Uuid) -> Result<Option<Ended>> {
    outcome(operation, ENDED).await
}

async fn outcome<T: serde::de::DeserializeOwned>(operation: Uuid, step: &str) -> Result<Option<T>> {
    super::operation_step(operation, step)
        .await?
        .map(|step| {
            serde_json::from_value(step.result).map_err(|e| {
                laravel::Error::msg(format!("the firewall outcome does not read: {e}"))
            })
        })
        .transpose()
}

/// The Operation step that [`confirm_switch`] and [`take_back_switch`] record.
const SWITCHED: &str = "firewall.switched";

/// How the switch of Operation `operation` ended, once it did.
pub async fn switched(operation: Uuid) -> Result<Option<Switched>> {
    outcome(operation, SWITCHED).await
}

fn switch_json(switch: &Switch) -> Result<String> {
    serde_json::to_string(switch)
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall switch: {e}")))
}

/// Reserves the number of `switch` for `node`, in the transaction that records its Operation. From then on the node may have
/// it confirmed, and nobody else gets that number, whatever becomes of the switch.
///
/// An open one goes in the same write, and only when it is the one that this `replaces`. When the node said that it holds that
/// one's snapshot, that is what `switch` begins from: it is the last one the Hub gave out, with its access, before anything is
/// asked of the node again. So the row always has what the node keeps when `switch` comes to nothing. Otherwise nobody confirms
/// that snapshot any more.
///
/// The way back from strict access can also begin from an earlier snapshot of this Hub: the node holds that one because it could not take
/// the last. When `switch` comes to nothing, the row still wants the last one.
///
/// # Errors
///
/// When another switch of the node is open, or `switch` begins from something else than the row has then.
pub async fn reserve_switch(node: &str, switch: &Switch, replaces: Option<&Switch>) -> Result<()> {
    super::transaction(async |_| {
        if let Some(open) = replaces.filter(|open| open.candidate.applied == switch.former) {
            hold_candidate(node, open).await?;
        }
        let row = super::get_node(node).await?.map(|row| row.firewall);
        let goes_back = (switch.former_access, switch.access) == (Access::Strict, Access::Legacy);
        let is_earlier = goes_back && issued(node, switch.former).await?;
        let begins = row.is_some_and(|row| {
            row.access == switch.former_access
                && (row.wanted == Some(switch.former) || is_earlier && !row.conflict)
        });
        if !begins {
            return Err(laravel::Error::msg(
                "the switch of the firewall's access begins from another snapshot than the node's row",
            ));
        }
        put_switch(node, switch, replaces).await
    })
    .await
}

async fn put_switch(node: &str, switch: &Switch, replaces: Option<&Switch>) -> Result<()> {
    let revision = revision_of(switch.candidate.applied)?;
    let reserved = sql(
        "UPDATE nodes SET firewall_switch = ?2, firewall_highest = max(firewall_highest, ?3)
         WHERE name = ?1 AND json_extract(firewall_switch, '$.operation') IS ?4",
    )?
    .bind(node)
    .bind(switch_json(switch)?)
    .bind(revision)
    .bind(replaces.map(|open| open.operation.to_string()))
    .update()
    .await?;
    if reserved == 0 {
        return Err(laravel::Error::msg(
            "another switch of the firewall's access is open",
        ));
    }
    Ok(())
}

/// Records before the order of `switch` goes out that it may have, or afterwards that the node `refused` it before it began.
/// Answers the switch as it is on record now.
///
/// # Errors
///
/// When that switch is not open any more.
pub async fn mark_switch(node: &str, switch: Switch, refused: Option<Failure>) -> Result<Switch> {
    let marked = Switch {
        sent: refused.is_none(),
        refused,
        ..switch
    };
    let updated = sql("UPDATE nodes SET firewall_switch = ?2
         WHERE name = ?1 AND json_extract(firewall_switch, '$.operation') = ?3")?
    .bind(node)
    .bind(switch_json(&marked)?)
    .bind(marked.operation.to_string())
    .update()
    .await?;
    if updated == 0 {
        return Err(laravel::Error::msg("the firewall switch is not open"));
    }
    Ok(marked)
}

/// Closes `switch` when it is the open one of `node`, with how it `ended`. Answers whether it was.
async fn close_switch(node: &str, switch: &Switch, ended: &Switched) -> Result<bool> {
    let closed = sql("UPDATE nodes SET firewall_switch = NULL
         WHERE name = ?1 AND json_extract(firewall_switch, '$.operation') = ?2")?
    .bind(node)
    .bind(switch.operation.to_string())
    .update()
    .await?;
    if closed == 0 {
        return Ok(false);
    }
    let step = serde_json::to_value(ended)
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall outcome: {e}")))?;
    super::put_operation_step(switch.operation, SWITCHED, &step, Utc::now()).await?;
    Ok(true)
}

/// The node said that it confirmed `switch`: it has that access from now on, and its snapshot is the last one the Hub gave out.
/// The allows that waited for a retirement are on the node with it. Answers whether `switch` was open until now.
pub async fn confirm_switch(node: &str, switch: &Switch) -> Result<bool> {
    super::transaction(async |_| {
        let ended = Switched::Confirmed(switch.candidate.applied.revision);
        if !close_switch(node, switch, &ended).await? {
            return Ok(false);
        }
        hold_candidate(node, switch).await?;
        if let Some(retires) = &switch.retires {
            activate_waiting(node, &retires.allows).await?;
        }
        Ok(true)
    })
    .await
}

/// The `allows` of `node` wait no more: it holds them.
async fn activate_waiting(node: &str, allows: &BTreeSet<i64>) -> Result<()> {
    let ids = serde_json::to_string(allows)
        .map_err(|e| laravel::Error::msg(format!("serialize the waiting allows: {e}")))?;
    sql(
        "UPDATE firewall_rules SET status = ?3, waiting = 0, held = 1, error_code = NULL, updated_at = ?4
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND id IN (SELECT value FROM json_each(?2)) AND waiting",
    )?
    .bind(node)
    .bind(ids)
    .bind(status::ACTIVE)
    .bind(ts(Utc::now()))
    .update()
    .await?;
    Ok(())
}

/// Records that `node` holds the snapshot of `switch`, with its access.
async fn hold_candidate(node: &str, switch: &Switch) -> Result<()> {
    let Some(before) = super::get_node(node).await? else {
        return Ok(());
    };
    let given = &switch.candidate;
    confirm_access(node, switch.access).await?;
    let beside = Beside {
        peer_addresses: given.peer_addresses.as_ref(),
        exposures: given.exposures,
        recorded: Some(given.recorded),
        sources: given.sources.clone(),
    };
    number(node, given.applied, beside, None).await?;
    // The snapshot is from before a change of the LAN records that came meanwhile.
    if before.firewall.stale {
        sql("UPDATE nodes SET firewall_stale = 1 WHERE name = ?1")?
            .bind(node)
            .update()
            .await?;
    }
    Ok(())
}

/// The node kept the access it had, for the reason `failure`. Nobody confirms the snapshot of `switch` any more, and its number
/// stays taken.
pub async fn take_back_switch(node: &str, switch: &Switch, failure: Failure) -> Result<()> {
    super::transaction(async |_| {
        close_switch(node, switch, &Switched::Reverted(failure)).await?;
        Ok(())
    })
    .await
}

/// Forgets the switch of an Operation that a restore of the database ended. What the node confirmed since is its own to say.
pub async fn forget_switch(node: &str, operation: Uuid) -> Result<()> {
    sql("UPDATE nodes SET firewall_switch = NULL WHERE name = ?1 AND json_extract(firewall_switch, '$.operation') = ?2")?
        .bind(node)
        .bind(operation.to_string())
        .update()
        .await?;
    Ok(())
}

/// The nodes whose Cluster LAN peers a record change touches.
#[derive(Debug, Clone, Copy)]
pub enum Lan<'a> {
    /// The members of this Cluster, and the nodes leaving it.
    Cluster(i64),
    /// This node, and everyone in its Cluster.
    Around(&'a str),
    /// This node alone.
    Node(&'a str),
    /// Every member of every Cluster.
    All,
    /// No Cluster: only the addresses at which nodes reach each other.
    Peers,
}

/// Marks the snapshots of the nodes in `lan` as built from other Cluster LAN records than the current ones, in the
/// transaction that changes them. Such a node is not in sync until the Hub numbered what it wants now. That happens once
/// the change is committed, or with the node's next report, whatever becomes of the VPN's own publication.
///
/// The addresses a node's peers dial depend on what every other node can reach, so each of these changes marks every node
/// whose agent takes them, also one that nobody could reach so far.
///
/// A change that takes a member away calls this before it does.
pub async fn lan_changed(lan: Lan<'_>) -> Result<()> {
    let (cluster, around, node) = match lan {
        Lan::Cluster(id) => (Some(id), None, None),
        Lan::Around(node) => (None, Some(node), Some(node)),
        Lan::Node(node) => (None, None, Some(node)),
        Lan::All | Lan::Peers => (None, None, None),
    };
    let marked = sql(
        "WITH lan (node, cluster_id) AS (
             SELECT node, cluster_id FROM cluster_nodes UNION SELECT node, cluster_id FROM cluster_departures WHERE cluster_id > 0
         )
         UPDATE nodes SET firewall_stale = 1 WHERE firewall_digest IS NOT NULL AND (
             firewall_peer_addresses IS NOT NULL OR id IN (
                 SELECT node FROM lan WHERE cluster_id = ?1
                     OR cluster_id IN (SELECT cluster_id FROM lan WHERE node = (SELECT id FROM nodes WHERE name = ?2))
                     OR node = (SELECT id FROM nodes WHERE name = ?3)
                     OR ?4
             )
         ) RETURNING name",
    )?
    .bind(cluster)
    .bind(around)
    .bind(node)
    .bind(i64::from(matches!(lan, Lan::All)))
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect::<Result<Vec<String>>>()?;
    for node in &marked {
        super::realtime::updated(super::realtime::Record::Node(node)).await?;
    }
    if marked.is_empty() {
        return Ok(());
    }
    laravel::db::after_commit(move || async move {
        crate::firewall::snapshot::renumber(marked).await;
        Ok(())
    })
    .await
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
    /// The rule is an allow for a node where an active `ufw` decides ([`wait`]). No Operation carries it out and no snapshot holds
    /// it, until `ufw` is retired with it ([`confirm_switch`]) or somebody creates it again on a node that takes it.
    pub waiting: bool,
    pub error_code: Option<String>,
    pub drift: String,
    /// When the drift was last read from the node.
    pub drift_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Whether the last snapshot the node acknowledged held the rule. None for a rule recorded before snapshots, until
    /// the node's own list says so.
    #[serde(skip)]
    pub held: Option<bool>,
}

/// `SELECT <every column> FROM firewall_rules <tail>`. A Hub rolled back to a release that does not know `waiting` can have applied such
/// a rule since, so only a `provisioning` one waits.
macro_rules! select {
    ($tail:literal) => {
        concat!(
            "SELECT id, (SELECT name FROM nodes WHERE id = node), label, action, source, protocol, port, status, error_code, drift, drift_at, created_at, \
             updated_at, held, waiting AND status = 'provisioning' FROM firewall_rules ",
            $tail
        )
    };
}

fn row(r: &Row) -> Result<Rule> {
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
        held: r.try_get::<Option<i64>>(13)?.map(|held| held != 0),
        waiting: r.try_get::<i64>(14)? != 0,
    })
}

/// The rule `id` of `node`.
pub async fn get(node: &str, id: i64) -> Result<Option<Rule>> {
    sql(select!(
        "WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND id = ?2"
    ))?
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
        "WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND port = ?2 AND source = ?3 ORDER BY id"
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
    sql(select!("WHERE ?1 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY (SELECT name FROM nodes WHERE id = node), id"))?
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
    sql("INSERT INTO firewall_rules (node, action, port, protocol, source, label, status, drift, created_at, updated_at, held)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, 0) RETURNING id")?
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
    sql("UPDATE firewall_rules SET status = ?4, waiting = 0, error_code = NULL, label = coalesce(?2, label), updated_at = ?3
         WHERE id = ?1")?
    .bind(id)
    .bind(label)
    .bind(ts(now))
    .bind(status::PROVISIONING)
    .statement()
    .await?;
    Ok(())
}

/// Has rule `id`, which its node does not hold, wait ([`Rule::waiting`]). Whatever was read of the node says nothing about it.
pub async fn wait(id: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE firewall_rules SET status = ?2, waiting = 1, error_code = NULL, drift = ?3, drift_at = NULL, updated_at = ?4
         WHERE id = ?1")?
    .bind(id)
    .bind(status::PROVISIONING)
    .bind(drift::UNVERIFIABLE)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Sets the status, and the rule waits no more; `error_code` is kept only for `failed`.
pub async fn set_status(
    id: i64,
    status: &str,
    error_code: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE firewall_rules SET status = ?2, waiting = 0, error_code = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(error_code)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// The change of rule `id` failed with `code`. What the node holds is another matter ([`settle`]).
pub async fn fail(id: i64, code: &str) -> Result<()> {
    set_status(id, status::FAILED, Some(code), Utc::now()).await
}

/// How many revisions back a node may still hold one and have it confirmed. It misses as many changes in a row before.
const FORMER_REVISIONS: i64 = 100;

/// What a numbered snapshot holds that a legacy digest leaves out.
#[derive(Debug, Clone, Default)]
pub struct Beside<'a> {
    /// The addresses its peers dial. None while the node's agent takes none.
    pub peer_addresses: Option<&'a BTreeSet<Ipv4Addr>>,
    /// The [`Snapshot::strict_digest`]. None while the node's agent takes no exposures.
    pub exposures: Option<Digest>,
    /// None when nobody said.
    pub recorded: Option<Recorded>,
    /// The WireGuard addresses in its source sets. None while the node's agent takes no exposures.
    pub sources: Option<BTreeSet<IpAddr>>,
}

/// [`number`], unless the row of `node` is no longer as it was `read`: a change of the LAN records can have marked it since, and a
/// number built from older records would take that mark away. Answers whether it gave the number.
pub async fn number_unless_changed(
    node: &str,
    read: &Numbered,
    wanted: Applied,
    beside: Beside<'_>,
    change: Option<&Change>,
) -> Result<bool> {
    super::transaction(async |_| {
        let now = super::get_node(node).await?;
        if now.is_none_or(|now| now.firewall != *read) {
            return Ok(false);
        }
        number(node, wanted, beside, change).await?;
        Ok(true)
    })
    .await
}

/// Gives `node` the number `wanted`, with what lies `beside` its digest, and saves the rule change it carries out.
pub async fn number(
    node: &str,
    wanted: Applied,
    beside: Beside<'_>,
    change: Option<&Change>,
) -> Result<()> {
    let Beside {
        peer_addresses,
        exposures,
        recorded,
        sources,
    } = beside;
    let sources = sources
        .map(|addresses| {
            serde_json::to_string(&Sources {
                revision: wanted.revision,
                addresses,
            })
        })
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall sources: {e}")))?;
    let revision = revision_of(wanted)?;
    let change = change
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall change: {e}")))?;
    let addresses = peer_addresses
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("serialize the peer addresses: {e}")))?;
    super::transaction(async |_| {
        keep_revision(node).await?;
        sql("DELETE FROM firewall_revisions WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND revision < ?2")?
            .bind(node)
            .bind(revision.saturating_sub(FORMER_REVISIONS))
            .delete()
            .await?;
        // What the last snapshot names and nobody has, before this one takes its place.
        super::address_waits::unowned(node).await?;
        sql(
            "UPDATE nodes SET firewall_revision = ?2, firewall_digest = ?3, firewall_change = ?4, firewall_stale = 0,
                 firewall_conflict = 0, firewall_peer_addresses = ?5, firewall_exposures = ?6,
                 firewall_recorded = ?7, firewall_ahead = NULL, firewall_sources = ?8,
                 firewall_highest = max(firewall_highest, ?2)
             WHERE name = ?1",
        )?
        .bind(node)
        .bind(revision)
        .bind(wanted.digest.to_string())
        .bind(&change)
        .bind(&addresses)
        .bind(exposures.map(|digest| format!("{revision} {digest}")))
        .bind(recorded.map(|recorded| format!("{revision} {recorded}")))
        .bind(&sources)
        .update()
        .await?;
        super::address_waits::numbered(node).await?;
        super::realtime::updated(super::realtime::Record::Node(node)).await
    })
    .await
}

fn revision_of(applied: Applied) -> Result<i64> {
    i64::try_from(applied.revision)
        .map_err(|_| laravel::Error::msg("the firewall revision is out of range"))
}

/// Keeps the number of `named`, which `node` itself named, as given out: a Hub restored from a backup may not know of it. The next number is
/// above it, also after a restart.
pub async fn raise_highest(node: &str, named: Applied) -> Result<()> {
    let revision = revision_of(named)?;
    sql("UPDATE nodes SET firewall_highest = ?2 WHERE name = ?1 AND max(firewall_highest, firewall_revision) < ?2")?
        .bind(node)
        .bind(revision)
        .update()
        .await?;
    Ok(())
}

/// Keeps the last number of `node`, with the access it was given for, before another one or another access takes its place.
async fn keep_revision(node: &str) -> Result<()> {
    // The same number comes again with the same content only.
    sql(
        "INSERT INTO firewall_revisions (node, revision, digest, access)
         SELECT id, firewall_revision, firewall_digest, firewall_access FROM nodes WHERE name = ?1 AND firewall_digest IS NOT NULL
         ON CONFLICT (node, revision) DO NOTHING",
    )?
    .bind(node)
    .statement()
    .await?;
    Ok(())
}

/// Whether the Hub gave out the snapshot `applied` to the enrolled `node`, now or before, or has it reserved for the switch that is
/// open. One that was taken back counts no more.
pub async fn issued(node: &str, applied: Applied) -> Result<bool> {
    let Ok(revision) = i64::try_from(applied.revision) else {
        return Ok(false);
    };
    Ok(sql(
        "SELECT 1 FROM nodes WHERE name = ?1 AND nats_key IS NOT NULL
         AND ((firewall_revision = ?2 AND firewall_digest = ?3)
             OR (json_extract(firewall_switch, '$.candidate.revision') = ?2
                 AND json_extract(firewall_switch, '$.candidate.digest') = ?3)
             OR EXISTS (SELECT 1 FROM firewall_revisions WHERE node = nodes.id AND revision = ?2 AND digest = ?3))",
    )?
    .bind(node)
    .bind(revision)
    .bind(applied.digest.to_string())
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether `applied` is a snapshot with legacy access that the Hub gave out to `node`.
pub async fn issued_legacy(node: &str, applied: Applied) -> Result<bool> {
    let Ok(revision) = revision_of(applied) else {
        return Ok(false);
    };
    // A former number knows its own access. The last one has that of the row until either of them changes.
    let access: Option<String> = sql(
        "SELECT coalesce(
             (SELECT access FROM firewall_revisions WHERE node = nodes.id AND revision = ?2 AND digest = ?3),
             CASE WHEN firewall_revision = ?2 AND firewall_digest = ?3 THEN firewall_access END, '')
         FROM nodes WHERE name = ?1",
    )?
    .bind(node)
    .bind(revision)
    .bind(applied.digest.to_string())
    .scalar()
    .await?;
    Ok(access.as_deref() == Some("legacy"))
}

/// Records that `node` said it holds something this Hub never sent it.
pub async fn set_conflict(node: &str) -> Result<()> {
    let marked =
        sql("UPDATE nodes SET firewall_conflict = 1 WHERE name = ?1 AND firewall_conflict = 0")?
            .bind(node)
            .update()
            .await?;
    if marked > 0 {
        super::realtime::updated(super::realtime::Record::Node(node)).await?;
    }
    Ok(())
}

/// The running rule changes of `node`: each Operation and the rule it names.
async fn running(node: &str) -> Result<Vec<(String, Option<i64>)>> {
    sql(
        "SELECT id, json_extract(params, '$.rule_id') FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status = 'running'
         AND kind IN ('firewall.allow', 'firewall.deny', 'firewall.remove')",
    )?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Whether the record of the rule of `change` is a later request's: another change of it runs, or it waits and the node does not
/// turn out to hold it (`holds`).
async fn superseded(node: &str, change: &Change, holds: bool) -> Result<bool> {
    let superseded = sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status = 'running'
             AND kind IN ('firewall.allow', 'firewall.deny', 'firewall.remove')
             AND json_extract(params, '$.rule_id') = ?2 AND id <> ?3)
         OR EXISTS (SELECT 1 FROM firewall_rules WHERE id = ?2 AND waiting AND status = 'provisioning' AND NOT ?4)",
    )?
    .bind(node)
    .bind(change.rule)
    .bind(change.operation.to_string())
    .bind(i64::from(holds))
    .scalar::<i64>()
    .await?;
    Ok(superseded == Some(1))
}

/// Ends the saved change of `node`: the rule takes its status and its place in the node's snapshot, and the change's
/// Operation keeps how it ended ([`ended`]). When a later change of the same rule runs already, the record and its status
/// are that one's: only the place counts. A rule that waits since is a later request's too, unless the node turns out to hold it.
pub async fn settle(node: &str, change: &Change, ended: &Ended) -> Result<()> {
    let step = serde_json::to_value(ended)
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall outcome: {e}")))?;
    super::transaction(async |_| {
        let holds = matches!(ended, Ended::Applied(_)) && !change.removes;
        let later = superseded(node, change, holds).await?;
        match ended {
            Ended::Applied(_) if later => set_held(change.rule, !change.removes).await?,
            Ended::Protected | Ended::Refused(_) if later => {}
            Ended::Applied(_) if change.removes => delete(change.rule).await?,
            Ended::Applied(_) => {
                set_status(change.rule, status::ACTIVE, None, Utc::now()).await?;
                set_held(change.rule, true).await?;
            }
            Ended::Protected => delete(change.rule).await?,
            Ended::Refused(code) => fail(change.rule, code).await?,
        }
        super::put_operation_step(change.operation, ENDED, &step, Utc::now()).await?;
        sql("UPDATE nodes SET firewall_change = NULL WHERE name = ?1")?
            .bind(node)
            .update()
            .await?;
        Ok(())
    })
    .await
}

/// Settles the rules of `node` recorded before snapshots by the ids the node says it `holds`. A rule whose own Operation
/// still runs keeps its status for that one.
pub async fn settle_unknown(node: &str, holds: &[i64]) -> Result<()> {
    super::transaction(async |_| {
        let running = running(node).await?;
        for rule in list(Some(node)).await? {
            if rule.held.is_some() {
                continue;
            }
            let held = holds.contains(&rule.id);
            set_held(rule.id, held).await?;
            if running.iter().any(|(_, id)| *id == Some(rule.id)) {
                continue;
            }
            match (held, rule.status.as_str()) {
                (true, status::REMOVING) => {
                    fail(rule.id, crate::operations::interrupt::CODE).await?;
                }
                (true, _) => set_status(rule.id, status::ACTIVE, None, Utc::now()).await?,
                (false, status::REMOVING) => delete(rule.id).await?,
                (false, status::FAILED) => {}
                (false, status::ACTIVE) => fail(rule.id, MISSING).await?,
                (false, _) => fail(rule.id, crate::operations::interrupt::CODE).await?,
            }
        }
        Ok(())
    })
    .await
}

/// The error code of a rule the Hub took for active and the node did not hold.
const MISSING: &str = "firewall_rule.missing_on_node";

async fn set_held(id: i64, held: bool) -> Result<()> {
    sql("UPDATE firewall_rules SET held = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(i64::from(held))
        .update()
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
    sql("SELECT port FROM database_servers WHERE node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY port")?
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

/// Whether a firewall Operation of `node` (a rule change, a switch of the access or a retirement of `ufw`) is open: it runs, or waits
/// for its turn. Only one is at a time. A retirement that the node has yet to settle counts whatever became of its Operation: its
/// candidate and the allows in it stay as they are until then.
pub async fn change_running(node: &str) -> Result<bool> {
    change_beside(node, None).await
}

/// [`change_running`], leaving out `own`.
pub async fn change_beside(node: &str, own: Option<Uuid>) -> Result<bool> {
    let open = sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status IN ('queued', 'running')
             AND kind IN ('firewall.allow', 'firewall.deny', 'firewall.remove', 'firewall.access', 'firewall.ufw_retire') AND id IS NOT ?2)
         OR EXISTS (SELECT 1 FROM nodes WHERE name = ?1 AND json_extract(firewall_switch, '$.retires') IS NOT NULL
             AND json_extract(firewall_switch, '$.operation') IS NOT ?2)",
    )?
    .bind(node)
    .bind(own.map(|id| id.to_string()))
    .scalar::<i64>()
    .await?;
    Ok(open == Some(1))
}

/// Whether a retirement of `ufw` on `node` is queued, runs or has yet to be settled. What was checked for it has to stay as it is.
pub async fn retiring(node: &str) -> Result<bool> {
    let open = sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status IN ('queued', 'running')
             AND kind = 'firewall.ufw_retire')
         OR EXISTS (SELECT 1 FROM nodes WHERE name = ?1 AND json_extract(firewall_switch, '$.retires') IS NOT NULL)",
    )?
    .bind(node)
    .scalar::<i64>()
    .await?;
    Ok(open == Some(1))
}

/// The step for each node whose switch to strict access an Operation waited for, by the node's identity.
const AWAITED: &str = "firewall.awaited";

/// Records, before `operation` waits for the switch of `node` to strict access, that it does. That stays: whatever becomes of the switch,
/// or of this Hub, everything that the Operation still opens there has to pass the table the node has then.
pub async fn await_switch(operation: Uuid, node: NodeId) -> Result<()> {
    let step = format!("{AWAITED}.{node}");
    super::put_operation_step(operation, &step, &serde_json::Value::Null, Utc::now()).await
}

/// The nodes that [`await_switch`] recorded for `operation`.
pub async fn awaited_switches(operation: Uuid) -> Result<BTreeSet<NodeId>> {
    let steps =
        sql("SELECT step FROM operation_steps WHERE operation = ?1 AND step LIKE ?2 || '.%'")?
            .bind(operation.to_string())
            .bind(AWAITED)
            .select()
            .await?;
    let ids = steps.iter().map(|r| {
        let step: String = r.try_get(0)?;
        let id = step.rsplit('.').next().and_then(|id| id.parse().ok());
        id.ok_or_else(|| laravel::Error::msg("an awaited switch names no node"))
    });
    ids.collect()
}

/// Whether a switch of the access of `node` ended since `operation` began, or its Operation has yet to. One that is still queued
/// comes after whoever has a path there ([`crate::locks::paths`]), so it says nothing yet.
pub async fn switched_since(operation: Uuid, node: &str) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM operations s JOIN operations o ON o.id = ?1
         WHERE s.kind = 'firewall.access' AND s.node = (SELECT id FROM nodes WHERE name = ?2)
         AND s.status <> 'queued' AND (s.finished_at IS NULL OR s.finished_at >= o.created_at) LIMIT 1")?
        .bind(operation.to_string())
        .bind(node)
        .scalar::<i64>()
        .await?
        .is_some(),
    )
}

/// The nodes whose switch to strict access ended after `began`, or has yet to, whatever came of it. As in [`switched_since`] one that
/// is still queued does not count.
pub async fn switches_since(began: DateTime<Utc>) -> Result<BTreeSet<NodeId>> {
    sql(
        "SELECT DISTINCT n.id FROM operations o JOIN nodes n ON n.id = o.node
         WHERE o.kind = 'firewall.access' AND json_extract(o.params, '$.access') = 'strict'
         AND o.status <> 'queued' AND (o.finished_at IS NULL OR o.finished_at >= ?1)",
    )?
    .bind(ts(began))
    .select()
    .await?
    .iter()
    .map(|row| NodeId::read(row, 0))
    .collect()
}

/// The step of an Operation that uses paths to these nodes in more than one order, and the one of its end.
pub const ADMITTED: &str = "firewall.admitted";
pub const ADMITTED_ENDED: &str = "firewall.admitted.ended";

/// The nodes of each [`ADMITTED`] of `operation`, in any step scope, that did not end.
pub async fn admitted_paths(operation: Uuid) -> Result<BTreeSet<NodeId>> {
    let steps = sql(
        "SELECT result FROM operation_steps a WHERE operation = ?1 AND (step = ?2 OR step LIKE '%.' || ?2)
         AND NOT EXISTS (SELECT 1 FROM operation_steps e WHERE e.operation = a.operation AND e.step = a.step || '.ended')",
    )?
    .bind(operation.to_string())
    .bind(ADMITTED)
    .select()
    .await?;
    let mut nodes = BTreeSet::new();
    for step in &steps {
        let ids: Vec<String> = super::json(step, 0)?;
        for id in ids {
            let id = id.parse();
            nodes.insert(id.map_err(|_| laravel::Error::msg("an admission names no node"))?);
        }
    }
    Ok(nodes)
}

/// The input of the node's newest `node.add` Operation, where node add recorded its SSH port.
pub async fn node_add_input(node: &str) -> Result<serde_json::Value> {
    let params = sql(
        "SELECT params FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind = 'node.add' ORDER BY created_at DESC LIMIT 1",
    )?
    .bind(node)
    .scalar::<String>()
    .await?;
    Ok(params
        .and_then(|p| serde_json::from_str(&p).ok())
        .unwrap_or(serde_json::Value::Null))
}

/// What the Hub protects on `node`: the ports Orbit keeps open there.
pub async fn protected(
    state: &crate::AppState,
    node: &crate::db::Node,
) -> Result<Vec<crate::firewall::Protected>> {
    let mut roles: Vec<String> = node.roles.iter().map(|r| r.role.clone()).collect();
    if state.is_serving_node(&node.name) && !roles.iter().any(|r| orbit_proto::is_hub_role(r)) {
        roles.push(orbit_proto::HUB_ROLE.to_owned());
    }
    let mut ports =
        crate::firewall::NodePorts::for_node(&node_add_input(&node.name).await?, &node.settings);
    ports.wireguard = state
        .node_states
        .newest(&node.name)
        .and_then(|(obs, _)| obs.firewall.as_ref()?.wireguard_listen_port);
    Ok(crate::firewall::protected(
        &roles,
        state.firewall_ports,
        ports,
        &database_ports(&node.name).await?,
    ))
}
