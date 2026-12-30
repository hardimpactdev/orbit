//! Operator firewall rules: one allow or deny per node, port, protocol and source, with its lifecycle status and the
//! drift last read from the node.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::{Deserialize, Serialize};

use orbit_proto::firewall::exposure::Access;
use orbit_proto::firewall::{Applied, Digest, Snapshot};
use uuid::Uuid;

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
    /// The access that the node confirmed last. Every snapshot carries it but the one of a [`Switch`].
    pub access: Access,
    /// The [`Snapshot::strict_digest`] of `wanted`. None while the node's agent takes no exposures.
    pub exposures: Option<Digest>,
    /// What `wanted` held without the paths of running Operations.
    pub recorded: Option<Recorded>,
    /// What the Hub that a restore stopped gave the node after the backup, until this one decided about it.
    pub ahead: Option<Ahead>,
    /// The WireGuard addresses in the source sets of `wanted`. None while the node's agent takes no exposures.
    pub sources: Option<BTreeSet<IpAddr>>,
    /// The change of the access that was sent, or is about to be, until the node's own report settles it.
    pub switch: Option<Switch>,
    /// The highest revision that a [`Switch`] ever took. No later number is as low, also when the node put that one back.
    pub reserved: u64,
}

/// A snapshot with another access than the confirmed one, saved before its order. It is no number of the node yet: `wanted` stays
/// what it was, so nothing else ever sends its access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switch {
    /// The Operation that carries it out.
    pub operation: Uuid,
    pub access: Access,
    pub candidate: Ahead,
    /// The Hub gave it up, and confirms it no more. Only whether it confirmed it before is left to find out.
    #[serde(default)]
    pub retired: bool,
}

/// A number beside the one of the node's row, with everything the row keeps of one: what a node got after the backup this
/// database was restored from (`hub_release::backup`), or the candidate of a [`Switch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ahead {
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

/// Records the access that `node` itself said the Hub confirmed. Nothing else changes it: a [`Switch`] keeps its own apart
/// until the node says so.
pub async fn set_access(node: &str, access: Access) -> Result<()> {
    super::transaction(async |_| {
        let changed =
            sql("UPDATE nodes SET firewall_access = ?2 WHERE name = ?1 AND firewall_access <> ?2")?
                .bind(node)
                .bind(access.as_str())
                .update()
                .await?;
        if changed > 0 {
            super::realtime::updated(super::realtime::Record::Node(node)).await?;
        }
        Ok(())
    })
    .await
}

/// Reserves the candidate of `switch` for its running Operation, before anything of it is sent: from here on the Hub confirms it to
/// `node`, and no other number is as low. Answers whether it did: not when the Operation ended meanwhile, nor when the row is no
/// longer as it was `read`.
pub async fn reserve(node: &str, read: &Numbered, switch: &Switch) -> Result<bool> {
    let revision = revision_of(switch.candidate.applied)?;
    let saved = text(switch)?;
    super::transaction(async |_| {
        let now = super::get_node(node).await?;
        if now.is_none_or(|now| now.firewall != *read) {
            return Ok(false);
        }
        let reserved = sql(
            "UPDATE nodes SET firewall_switch = ?2, firewall_reserved = max(firewall_reserved, ?3)
             WHERE name = ?1 AND EXISTS (SELECT 1 FROM operations WHERE id = ?4 AND node = nodes.id AND status = 'running')",
        )?
        .bind(node)
        .bind(&saved)
        .bind(revision)
        .bind(switch.operation.to_string())
        .update()
        .await?;
        Ok(reserved > 0)
    })
    .await
}

/// Confirms the candidate of the saved switch no more. The node can have the answer already, so its next word still decides.
pub async fn retire(node: &str, switch: &Switch) -> Result<()> {
    sql(
        "UPDATE nodes SET firewall_switch = json_set(firewall_switch, '$.retired', json('true'))
         WHERE name = ?1 AND json_extract(firewall_switch, '$.operation') = ?2",
    )?
    .bind(node)
    .bind(switch.operation.to_string())
    .update()
    .await?;
    Ok(())
}

/// How a [`Switch`] ended, kept as a step of its Operation like [`Ended`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Switched {
    /// The node confirmed this revision with the access that was asked for.
    Confirmed { revision: u64 },
    /// The node has the access that it confirmed before, for this reason.
    Kept {
        access: Access,
        code: String,
        reason: String,
    },
}

/// The Operation step that ends a switch.
const SWITCHED: &str = "firewall.switched";

/// How the switch of Operation `operation` ended, once the node said so.
pub async fn switched(operation: Uuid) -> Result<Option<Switched>> {
    let step = super::operation_step(operation, SWITCHED).await?;
    let read = |step: super::OperationStep| {
        serde_json::from_value(step.result)
            .map_err(|e| laravel::Error::msg(format!("the end of the switch does not read: {e}")))
    };
    step.map(read).transpose()
}

/// Ends the saved `switch` as the node said. Its candidate becomes the node's number with its access, or nothing of it stays but the
/// reserved revision, and the node has the access it named.
pub async fn end_switch(node: &str, switch: &Switch, ended: &Switched) -> Result<()> {
    let step = serde_json::to_value(ended)
        .map_err(|e| laravel::Error::msg(format!("serialize the end of the switch: {e}")))?;
    super::transaction(async |_| {
        sql("UPDATE nodes SET firewall_switch = NULL WHERE name = ?1")?
            .bind(node)
            .update()
            .await?;
        let access = match ended {
            Switched::Confirmed { .. } => switch.access,
            Switched::Kept { access, .. } => *access,
        };
        set_access(node, access).await?;
        if let Switched::Confirmed { .. } = ended {
            // A change of the LAN records since the candidate was built still counts.
            let row = super::get_node(node).await?;
            let stale = row.is_some_and(|row| row.firewall.stale);
            let applied = switch.candidate.applied;
            let beside = Beside {
                access: Some(access),
                ..Beside::of(&switch.candidate)
            };
            number(node, applied, beside, None).await?;
            if stale {
                sql("UPDATE nodes SET firewall_stale = 1 WHERE name = ?1")?
                    .bind(node)
                    .update()
                    .await?;
            }
            super::address_waits::confirmed(node, applied).await?;
        }
        if access == Access::Legacy {
            super::address_waits::forget(node).await?;
        }
        super::put_operation_step(switch.operation, SWITCHED, &step, Utc::now()).await?;
        super::realtime::updated(super::realtime::Record::Node(node)).await
    })
    .await
}

/// The nodes whose firewall an Operation has to wait for before it uses a new path to them: those with strict access, and those
/// that a running or unsettled switch gives it, from the moment it is recorded.
pub async fn guarded() -> Result<BTreeSet<String>> {
    sql(
        "SELECT name FROM nodes WHERE firewall_access = 'strict' OR json_extract(firewall_switch, '$.access') = 'strict'
             OR EXISTS (SELECT 1 FROM operations WHERE node = nodes.id AND kind = 'firewall.access'
                 AND status IN ('queued', 'running') AND json_extract(params, '$.access') = 'strict')",
    )?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

fn revision_of(applied: Applied) -> Result<i64> {
    i64::try_from(applied.revision)
        .map_err(|_| laravel::Error::msg("the firewall revision is out of range"))
}

fn text(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value)
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall record: {e}")))
}

impl Numbered {
    /// The snapshot of the open [`Switch`].
    #[must_use]
    pub fn switching(&self) -> Option<Applied> {
        self.switch.as_ref().map(|switch| switch.candidate.applied)
    }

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

/// The Operation step [`settle`] records.
const ENDED: &str = "firewall.ended";

/// How the change of Operation `operation` ended, once [`settle`] recorded it.
pub async fn ended(operation: Uuid) -> Result<Option<Ended>> {
    super::operation_step(operation, ENDED)
        .await?
        .map(|step| {
            serde_json::from_value(step.result).map_err(|e| {
                laravel::Error::msg(format!("the firewall outcome does not read: {e}"))
            })
        })
        .transpose()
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

/// `SELECT <every column> FROM firewall_rules <tail>`.
macro_rules! select {
    ($tail:literal) => {
        concat!(
            "SELECT id, (SELECT name FROM nodes WHERE id = node), label, action, source, protocol, port, status, error_code, drift, drift_at, created_at, \
             updated_at, held FROM firewall_rules ",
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
    /// The access it gives. None when nobody said.
    pub access: Option<Access>,
}

impl<'a> Beside<'a> {
    /// What lies beside the digest of `given`.
    #[must_use]
    pub fn of(given: &'a Ahead) -> Self {
        Self {
            peer_addresses: given.peer_addresses.as_ref(),
            exposures: given.exposures,
            recorded: Some(given.recorded),
            sources: given.sources.clone(),
            access: None,
        }
    }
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
        access,
    } = beside;
    let sources = sources
        .map(|addresses| {
            text(&Sources {
                revision: wanted.revision,
                addresses,
            })
        })
        .transpose()?;
    let revision = revision_of(wanted)?;
    let change = change.map(text).transpose()?;
    let addresses = peer_addresses.map(text).transpose()?;
    super::transaction(async |_| {
        // The same number comes again with the same content only. One that an earlier release gave has no access on record: it is a
        // legacy one when it holds nothing but what every node uses.
        sql(
            "INSERT INTO firewall_revisions (node, revision, digest, access)
             SELECT id, firewall_revision, firewall_digest,
                    CASE WHEN firewall_recorded GLOB firewall_revision || ' ' || firewall_digest || '*' THEN 'legacy' END
             FROM nodes WHERE name = ?1 AND firewall_digest IS NOT NULL
             ON CONFLICT (node, revision) DO NOTHING",
        )?
        .bind(node)
        .statement()
        .await?;
        sql("DELETE FROM firewall_revisions WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND revision < ?2")?
            .bind(node)
            .bind(revision.saturating_sub(FORMER_REVISIONS))
            .delete()
            .await?;
        sql(
            "INSERT INTO firewall_revisions (node, revision, digest, access) SELECT id, ?2, ?3, ?4 FROM nodes WHERE name = ?1
             ON CONFLICT (node, revision) DO UPDATE SET access = excluded.access WHERE digest = excluded.digest",
        )?
        .bind(node)
        .bind(revision)
        .bind(wanted.digest.to_string())
        .bind(access.map(Access::as_str))
        .statement()
        .await?;
        // What the last snapshot names and nobody has, before this one takes its place.
        super::address_waits::unowned(node).await?;
        sql(
            "UPDATE nodes SET firewall_revision = ?2, firewall_digest = ?3, firewall_change = ?4, firewall_stale = 0,
                 firewall_conflict = 0, firewall_peer_addresses = ?5, firewall_exposures = ?6,
                 firewall_recorded = ?7, firewall_ahead = NULL, firewall_sources = ?8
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

/// Whether the Hub gave out the snapshot `applied` to `node` as one with legacy access, by its own records.
pub async fn issued_legacy(node: &str, applied: Applied) -> Result<bool> {
    let Ok(revision) = i64::try_from(applied.revision) else {
        return Ok(false);
    };
    Ok(sql(
        "SELECT 1 FROM firewall_revisions WHERE node = (SELECT id FROM nodes WHERE name = ?1)
             AND revision = ?2 AND digest = ?3 AND access = 'legacy'",
    )?
    .bind(node)
    .bind(revision)
    .bind(applied.digest.to_string())
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Whether the Hub gave out the snapshot `applied` to the enrolled `node`, now or before, or is about to as the candidate of a
/// switch it did not give up.
pub async fn issued(node: &str, applied: Applied) -> Result<bool> {
    let Ok(revision) = i64::try_from(applied.revision) else {
        return Ok(false);
    };
    Ok(sql(
        "SELECT 1 FROM nodes WHERE name = ?1 AND nats_key IS NOT NULL
         AND ((firewall_revision = ?2 AND firewall_digest = ?3)
             OR (json_extract(firewall_switch, '$.candidate.revision') = ?2
                 AND json_extract(firewall_switch, '$.candidate.digest') = ?3
                 AND NOT coalesce(json_extract(firewall_switch, '$.retired'), 0))
             OR EXISTS (SELECT 1 FROM firewall_revisions WHERE node = nodes.id AND revision = ?2 AND digest = ?3))",
    )?
    .bind(node)
    .bind(revision)
    .bind(applied.digest.to_string())
    .scalar::<i64>()
    .await?
    .is_some())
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

/// Ends the saved change of `node`: the rule takes its status and its place in the node's snapshot, and the change's
/// Operation keeps how it ended ([`ended`]). When a later change of the same rule runs already, the record and its status
/// are that one's: only the place counts.
pub async fn settle(node: &str, change: &Change, ended: &Ended) -> Result<()> {
    let step = serde_json::to_value(ended)
        .map_err(|e| laravel::Error::msg(format!("serialize the firewall outcome: {e}")))?;
    super::transaction(async |_| {
        let own = change.operation.to_string();
        let later = running(node)
            .await?
            .iter()
            .any(|(operation, rule)| *rule == Some(change.rule) && *operation != own);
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

/// Whether a firewall Operation still runs on `node`: a rule change (`firewall.allow`, `firewall.deny`, `firewall.remove`) or a
/// switch of its access (`firewall.access`).
pub async fn change_running(node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status = 'running'
         AND kind IN ('firewall.allow', 'firewall.deny', 'firewall.remove', 'firewall.access') LIMIT 1",
    )?
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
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
