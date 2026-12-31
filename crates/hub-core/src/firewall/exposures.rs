//! What each Linux node offers to whom, derived from the Hub's own records: the source sets and exposures of its firewall
//! snapshot ([`orbit_proto::firewall::exposure`]). A `legacy` node ignores them. A `strict` one opens nothing else but SSH,
//! for the `admin` set, and what an operator's rule allows.
//!
//! - [`Records`] is one read of everything the derivation uses. Each kind of record has one function, which names the
//!   [`Opening`]s of one node: [`web`], [`dns`], [`broker`], [`databases`], [`processes`], [`mailpit`], [`reverb`],
//!   [`conn_server`], [`extensions`], [`unfinished`] for those of an attachment that failed on its way, [`in_doubt`] for those of a
//!   side whose listener is unresolved, and [`held`] for the paths that running Operations opened ([`super::paths`]).
//! - Consumers are nodes. An Instance leaves its node with the node's own address, on WireGuard and on the LAN. One on the
//!   same node comes over the Instance bridge, which the node's own policy guards.
//! - Nothing marks the nodes a changed record touches. [`supervise`] derives every node again and compares it with what the
//!   Hub numbered last, so no writer can forget one, and only a node whose content changed gets a new revision. An
//!   Operation does not wait for a turn: it opens its path itself.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::Duration;

use orbit_proto::cluster::UpstreamUrl;
use orbit_proto::firewall::ClusterLanProtocol;
use orbit_proto::firewall::exposure::{
    ADMIN_SET, Access, Destination, Exposure, Path, Protocol, Source, Zone,
};
use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
use orbit_proto::{BUS_ROLE, HUB_ROLE, MAILPIT_SMTP_PORT, MailTarget, is_hub_role};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::HubPorts;
use crate::AppState;
use crate::db::clusters::Cluster;
use crate::db::databases::{Network, left_by_failed_create};
use crate::db::held_paths::{self, Held};
use crate::db::websockets::{NodeRecord, UnresolvedListener};
use crate::db::{self, Node, sql};
use crate::operations::attach::REVERB_PORT;
use crate::operations::cluster_routes::member_upstream;
use crate::operations::{JobError, db_err};
use crate::vpn_zone::{Answer, Zone as Names};

/// How often every node is derived again.
const INTERVAL: Duration = Duration::from_secs(5);

/// The roles whose node serves web pages with its own Caddy (the agent's `serves_web`).
const WEB_ROLES: [&str; 5] = ["ingress", "app-dev", "app-prod", "websocket", "mail-dev"];

/// Those of them that give a legacy node its web ports (the agent's `WEB_ROLES`). The inbox of `mail-dev` is reached over WireGuard.
const LEGACY_WEB_ROLES: [&str; 4] = ["ingress", "app-dev", "app-prod", "websocket"];

/// The port of a Conn Server on its host.
const CONN_PORT: u16 = 3773;

/// One port of `node` and one node that may use it. Openings of the same port are one exposure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Opening {
    pub node: String,
    /// None is everyone in the zone.
    pub consumer: Option<String>,
    /// What answers there, such as `database`: lowercase letters, digits and inner hyphens.
    pub service: String,
    pub zone: Zone,
    pub port: u16,
    pub protocol: Protocol,
    pub path: Path,
    /// The address the consumer dials, when its caller knows it. None is the node's own in the zone. A consumer on the node itself
    /// only names one that the node does not have.
    pub at: Option<IpAddr>,
}

impl Opening {
    /// Whether it leads away from its consumer. What a node has of itself it reaches without its own firewall.
    pub(super) fn leaves(&self) -> bool {
        self.consumer.as_ref() != Some(&self.node) || self.at.is_some()
    }

    /// Whether whoever gets in through `self` gets in through `other` too.
    fn is_within(&self, other: &Self) -> bool {
        let port = |o: &Self| (o.zone, o.port, o.protocol, o.path);
        self.node == other.node
            && port(self) == port(other)
            && (other.consumer.is_none() || other.consumer == self.consumer)
    }

    /// The exposure's name on the node.
    fn name(&self) -> String {
        let protocol = match self.protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        let zone = match self.zone {
            Zone::ClusterLan => "lan",
            zone => zone.as_str(),
        };
        let path = match self.path {
            Path::Host => "",
            Path::Docker => "-docker",
        };
        format!("{}-{}-{protocol}-{zone}{path}", self.service, self.port)
    }
}

/// What needs a port open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// A record of the Hub: a role, a Route, an attachment.
    Record(String),
    /// A running Operation, which uses the path or is about to.
    Operation(Uuid),
    /// A change of this Instance failed after it may have written the environment, or given a side another websocket listener. So
    /// the app may use the path.
    Unfinished(i64),
}

/// [`Records::may_listen`] by these `listeners`.
fn may_listen(listeners: &[NodeRecord], node: &Node) -> bool {
    listeners.iter().any(|l| l.node == node.name)
        || node.roles.iter().any(|held| held.role == "websocket")
}

/// [`Derived::unresolved`] of `node`, by the records as they are in the present transaction.
///
/// # Errors
///
/// When the records do not read.
pub(super) async fn unresolved_on(node: &Node) -> db::Result<Vec<UnresolvedListener>> {
    if may_listen(&db::websockets::every_node_record().await?, node) {
        db::websockets::unresolved_listeners().await
    } else {
        Ok(Vec::new())
    }
}

/// What one record opens.
type Entry = (Opening, Reason);

/// What one kind of record opens on a node, or what the running Operations do.
type Kind = fn(&Records, &Node) -> Vec<Entry>;

/// Every kind but the paths that Operations opened.
const RECORDED: [Kind; 9] = [
    web,
    dns,
    broker,
    databases,
    processes,
    mailpit,
    reverb,
    conn_server,
    extensions,
];

/// One exposure with its consumers by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub exposure: Exposure,
    /// Its consumers that have an address in the zone. None is everyone there.
    pub consumers: Option<BTreeMap<String, IpAddr>>,
    pub reasons: BTreeSet<Reason>,
}

/// What the Hub derives for one node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Derived {
    /// Who reaches SSH on a strict node.
    pub admin: BTreeMap<String, IpAddr>,
    /// By name.
    pub exposures: Vec<Declared>,
    /// The sides that may use a listener of this node, as far as anyone knows. Only a move of Reverb keeps their paths
    /// ([`held_paths`]), so the node must not get strict access before they are settled
    /// ([`db::websockets::unresolved_listeners`]).
    pub unresolved: Vec<UnresolvedListener>,
}

impl Derived {
    /// The members of each source set, as a snapshot carries them.
    #[must_use]
    pub fn source_sets(&self) -> BTreeMap<String, BTreeSet<IpAddr>> {
        let members = |nodes: &BTreeMap<String, IpAddr>| nodes.values().copied().collect();
        let sets = self.exposures.iter().filter_map(|declared| {
            let Source::Set(name) = &declared.exposure.source else {
                return None;
            };
            Some((name.clone(), members(declared.consumers.as_ref()?)))
        });
        let admin = (!self.admin.is_empty()).then(|| (ADMIN_SET.to_owned(), members(&self.admin)));
        sets.chain(admin).collect()
    }

    /// The exposures, as a snapshot carries them.
    #[must_use]
    pub fn exposures(&self) -> Vec<Exposure> {
        self.exposures.iter().map(|d| d.exposure.clone()).collect()
    }
}

/// Gives the exposures that admit the same addresses one source set, named after the first of them: a node takes only so many
/// sets, and one consumer can use many ports. A port whose consumers change gets another set, so the others keep theirs.
fn share_sets(exposures: &mut [Declared]) {
    let mut sets: BTreeMap<BTreeSet<IpAddr>, String> = BTreeMap::new();
    for declared in exposures {
        if let (Source::Set(name), Some(consumers)) =
            (&mut declared.exposure.source, &declared.consumers)
        {
            let members = consumers.values().copied().collect();
            name.clone_from(sets.entry(members).or_insert_with(|| name.clone()));
        }
    }
}

/// A Route that is served, or about to be.
#[derive(Debug, Clone)]
struct Served {
    domain: String,
    node: String,
    public: bool,
    upstream: Option<String>,
    /// Whether it is neither being published nor being removed.
    active: bool,
}

impl Served {
    /// Whether its domain, or its wildcard, is the normalized `host`.
    fn is_named(&self, host: &str) -> bool {
        let domain = crate::vpn_zone::normalize(&self.domain);
        match domain.strip_prefix("*.") {
            Some(suffix) => host
                .split_once('.')
                .is_some_and(|(_, parent)| parent == suffix),
            None => domain == host,
        }
    }
}

/// One place where the Caddy of a Route's node may send the requests for the Route's upstream, on another node of the fleet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Dial {
    /// The port of a Process, which the record of the Route opens.
    Recorded(Opening),
    /// A port that the record of the Route does not open, so something else has to. Without a consumer nobody knows from which
    /// address the node sees the proxy come.
    Existing(Opening),
    Unknown(UnknownDial),
}

/// A place of which no record says where it is, or how the proxy gets there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UnknownDial {
    /// It is one of these.
    pub nodes: Vec<String>,
    /// The address and port that are dialed there. Without a port it is that of the node's own HTTPS.
    pub at: Option<IpAddr>,
    pub port: Option<u16>,
    /// What no record says.
    pub why: String,
}

/// A database server and where it answers.
#[derive(Debug, Clone)]
struct DatabaseServer {
    id: i64,
    slug: String,
    node: String,
    port: u16,
    address: Option<String>,
    lan_address: Option<String>,
    bridge_address: Option<String>,
}

/// A node that runs an Instance, or its workers, with an attached database server.
#[derive(Debug, Clone)]
struct DatabaseUse {
    server: i64,
    network: Network,
    consumer: String,
}

/// A node that runs an Instance, or its workers, with an attached Node Process.
#[derive(Debug, Clone)]
struct ServiceUse {
    process: String,
    node: String,
    address: String,
    port: u16,
    consumer: String,
}

/// A TCP port that a Docker Process of a node publishes.
#[derive(Debug, Clone)]
struct Published {
    process: String,
    node: String,
    address: Ipv4Addr,
    port: u16,
}

/// The nodes and their Clusters: all that a node's table needs without exposures.
#[derive(Debug, Clone)]
pub(super) struct Fleet {
    /// Every node, those on their way out too.
    pub nodes: Vec<Node>,
    /// The nodes a removal claimed. Nobody admits them any more.
    pub removing: BTreeSet<String>,
    pub clusters: Vec<Cluster>,
    /// The leaving nodes that the Routers of their Cluster still bring visitors.
    pub departing: Vec<(String, i64)>,
    /// The nodes whose Caddy may hold another configuration of a Cluster than the records give.
    pub pending: BTreeSet<String>,
    pub vpn: Option<db::vpn::Settings>,
}

impl Fleet {
    /// Reads them, with `planned` in place of the record of that Cluster.
    pub async fn load(planned: Option<Cluster>) -> db::Result<Self> {
        let mut clusters = db::clusters::list().await?;
        if let Some(planned) = planned {
            clusters.retain(|cluster| cluster.id != planned.id);
            clusters.push(planned);
        }
        Ok(Self {
            nodes: db::list_nodes(None, usize::MAX >> 1).await?,
            removing: db::vpn::removing_nodes().await?,
            clusters,
            departing: db::clusters::departing_mail_holders().await?,
            pending: db::clusters::departing_nodes()
                .await?
                .into_iter()
                .map(|(node, _)| node)
                .collect(),
            vpn: db::vpn::settings().await?,
        })
    }
}

/// Everything the derivation reads.
#[derive(Debug, Clone)]
pub struct Records {
    pub(super) fleet: Fleet,
    hub: Option<String>,
    /// Each consumer and the node it may reach.
    grants: Vec<(String, String)>,
    routes: Vec<Served>,
    servers: Vec<DatabaseServer>,
    database_uses: Vec<DatabaseUse>,
    service_uses: Vec<ServiceUse>,
    published: Vec<Published>,
    /// Those whose role is not active, too.
    listeners: Vec<NodeRecord>,
    /// The roles that ran on a node once: they were active, or Reverb answered there ([`Self::holds`]).
    served: BTreeSet<(String, String)>,
    /// Each node that runs a side of an Instance, and the node of the listener that side was given.
    listener_uses: BTreeSet<(String, String)>,
    /// The nodes whose Caddy may hold a Cluster configuration that no record describes any more.
    former_config: BTreeSet<String>,
    /// The nodes whose changed addresses their Cluster has not converged on yet.
    unfinished_addresses: BTreeSet<String>,
    unresolved: Vec<UnresolvedListener>,
    conn_servers: BTreeSet<String>,
    /// The node whose broker the fleet still dials while a `nats` relocation has yet to finish its handoff.
    former_broker: Option<String>,
    ports: HubPorts,
    extensions: Vec<(Reason, orbit_extension::NodeExposure)>,
    /// What the private DNS answers. None while the fleet has no VPN.
    names: Option<Names>,
    held: Vec<Held>,
}

/// Each Instance with every node it runs on.
macro_rules! runs_on {
    () => {
        "(SELECT i.id, n.name AS consumer FROM instances i JOIN nodes n ON n.id IN (i.node, i.worker_node))"
    };
}

impl Records {
    /// Reads the records, with `planned` in place of the record of that Cluster.
    ///
    /// # Errors
    ///
    /// When a record does not read, or an extension cannot say what it uses: an incomplete answer would close what it leaves
    /// out.
    pub async fn load(state: &AppState, planned: Option<Cluster>) -> Result<Self, JobError> {
        // One transaction, so that the records fit each other. The extensions answer about the same nodes, once.
        let read = db::transaction(async |_| Self::read(state, Fleet::load(planned).await?).await);
        let mut records = read.await.map_err(db_err)?;
        records.extensions = declared(state, &records.fleet.nodes).await?;
        Ok(records)
    }

    /// The records as `change` would leave them. Nothing of it stays: its transaction is rolled back.
    ///
    /// # Errors
    ///
    /// As [`Self::load`], and why `change` fails.
    pub(super) async fn planned(
        state: &AppState,
        change: impl AsyncFnOnce() -> db::Result<()>,
    ) -> Result<Self, JobError> {
        let mut planned = None;
        let read = db::transaction(async |_| {
            change().await?;
            planned = Some(Self::read(state, Fleet::load(None).await?).await?);
            Err::<(), _>(laravel::Error::msg("planned records are never kept"))
        })
        .await;
        let mut records = match (planned, read) {
            (Some(records), _) => records,
            (None, Err(error)) => return Err(db_err(error).into()),
            (None, Ok(())) => return Err("the planned records were not read".into()),
        };
        records.extensions = declared(state, &records.fleet.nodes).await?;
        Ok(records)
    }

    async fn read(state: &AppState, fleet: Fleet) -> db::Result<Self> {
        let names = match &fleet.vpn {
            Some(vpn) => {
                let serving = crate::vpn_zone::serving(
                    state.serving_node.as_deref(),
                    state.node_http_address,
                );
                let stays = |node: &&Node| !fleet.removing.contains(&node.name);
                let stay = fleet.nodes.iter().filter(stays);
                let read = crate::vpn_zone::read(&vpn.domain, stay, &fleet.clusters, serving);
                Some(read.await?.zone)
            }
            None => None,
        };
        let grants = sql("SELECT c.name, s.name FROM node_access a JOIN nodes c ON c.id = a.consumer JOIN nodes s ON s.id = a.serving
             ORDER BY 1, 2")?
            .select()
            .await?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect::<db::Result<_>>()?;
        // A Route that is being removed still answers. One that failed is not served.
        let routes = sql(
            "SELECT domain, (SELECT name FROM nodes WHERE id = node), publication = 'public', upstream, status = 'active' FROM routes WHERE status <> 'failed' ORDER BY id",
        )?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(Served {
                domain: r.try_get(0)?,
                node: r.try_get(1)?,
                public: r.try_get::<i64>(2)? != 0,
                upstream: r.try_get(3)?,
                active: r.try_get::<i64>(4)? != 0,
            })
        })
        .collect::<db::Result<_>>()?;
        let servers = sql(
            "SELECT id, slug, (SELECT name FROM nodes WHERE id = node), port, address, lan_address, bridge_address FROM database_servers ORDER BY id",
        )?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(DatabaseServer {
                id: r.try_get(0)?,
                slug: r.try_get(1)?,
                node: r.try_get(2)?,
                port: r.try_get(3)?,
                address: r.try_get(4)?,
                lan_address: r.try_get(5)?,
                bridge_address: r.try_get(6)?,
            })
        })
        .collect::<db::Result<_>>()?;
        let database_uses = sql(concat!(
            "SELECT DISTINCT c.server_id, t.network = 'lan', i.consumer FROM database_connection_targets t
             JOIN database_connections c ON c.id = t.database_connection_id JOIN ",
            runs_on!(),
            " i ON i.id = t.instance_id WHERE NOT ",
            left_by_failed_create!(),
            " ORDER BY 1, 2, 3"
        ))?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(DatabaseUse {
                server: r.try_get(0)?,
                network: if r.try_get::<i64>(1)? != 0 {
                    Network::Lan
                } else {
                    Network::Wireguard
                },
                consumer: r.try_get(2)?,
            })
        })
        .collect::<db::Result<_>>()?;
        let service_uses = sql(concat!(
            "SELECT DISTINCT p.name, (SELECT name FROM nodes WHERE id = t.node), t.address, t.port, i.consumer FROM instance_node_service_targets t
             JOIN processes p ON p.id = t.process_id JOIN ",
            runs_on!(),
            " i ON i.id = t.instance_id ORDER BY 2, 4, 5"
        ))?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(ServiceUse {
                process: r.try_get(0)?,
                node: r.try_get(1)?,
                address: r.try_get(2)?,
                port: r.try_get(3)?,
                consumer: r.try_get(4)?,
            })
        })
        .collect::<db::Result<_>>()?;
        let mut published = Vec::new();
        for r in sql(
            "SELECT name, (SELECT name FROM nodes WHERE id = node), spec FROM processes WHERE runtime = 'docker' AND instance_id IS NULL ORDER BY id",
        )?
        .select()
        .await?
        {
            let (process, node): (String, String) = (r.try_get(0)?, r.try_get(1)?);
            let spec = db::secret_map(&r, 2)?;
            let ports = spec.get("ports").and_then(serde_json::Value::as_array);
            published.extend(
                ports
                    .into_iter()
                    .flatten()
                    .filter_map(|port| listens(port.as_str()?))
                    .map(|(address, port)| Published {
                        process: process.clone(),
                        node: node.clone(),
                        address,
                        port,
                    }),
            );
        }
        let served =
            sql("SELECT n.name, s.role FROM node_roles_served s JOIN nodes n ON n.id = s.node")?
                .select()
                .await?
                .iter()
                .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
                .collect::<db::Result<_>>()?;
        // The Router of an inactive Cluster stays on record. An earlier release did not record that its withdrawal failed.
        let inactive = |cluster: &&Cluster| cluster.state != db::clusters::State::Active;
        let former_config = fleet
            .pending
            .iter()
            .chain(
                fleet
                    .clusters
                    .iter()
                    .filter(inactive)
                    .flat_map(|cluster| cluster.router.iter().chain(&cluster.retiring_router)),
            )
            .cloned()
            .collect();
        Ok(Self {
            fleet,
            former_config,
            unfinished_addresses: db::clusters::unfinished_address_changes()
                .await?
                .into_iter()
                .collect(),
            hub: crate::access::hub_node(state).await?,
            grants,
            routes,
            servers,
            database_uses,
            service_uses,
            published,
            listeners: db::websockets::every_node_record().await?,
            served,
            listener_uses: db::websockets::listener_uses().await?,
            unresolved: db::websockets::unresolved_listeners().await?,
            conn_servers: db::conn::list_node_env_summaries()
                .await?
                .into_iter()
                .map(|server| server.node)
                .collect(),
            former_broker: db::broker::handoff_source().await?,
            ports: state.firewall_ports,
            extensions: Vec::new(),
            names,
            held: held_paths::list().await?,
        })
    }

    pub(super) fn transport(&self) -> orbit_proto::firewall::TransportPorts {
        self.ports.transport()
    }

    #[must_use]
    pub fn node(&self, name: &str) -> Option<&Node> {
        self.fleet.nodes.iter().find(|node| node.name == name)
    }

    /// The node at each WireGuard address.
    #[must_use]
    pub fn names(&self) -> BTreeMap<IpAddr, String> {
        let nodes = self.fleet.nodes.iter();
        nodes
            .filter_map(|node| Some((address(node, Zone::Wireguard)?, node.name.clone())))
            .collect()
    }

    /// What the node `name` would offer with strict access, whatever it has now: [`Self::derive`] of the same records with that alone
    /// put in place, as its snapshot would carry it. Nothing is stored. None when the node is not on record.
    #[must_use]
    pub fn derive_strict(&self, name: &str) -> Option<Derived> {
        let records = self.with_access(name, Access::Strict);
        records.node(name).map(|node| records.derive(node))
    }

    /// The same records with what the row of each node in `rows` says of its firewall.
    pub(super) fn with_firewalls(mut self, rows: Vec<Node>) -> Self {
        for row in rows {
            let mut nodes = self.fleet.nodes.iter_mut();
            if let Some(node) = nodes.find(|node| node.name == row.name) {
                node.firewall = row.firewall;
            }
        }
        self
    }

    /// The same records with `access` for the node `name`, whatever it has.
    #[must_use]
    pub(super) fn with_access(&self, name: &str, access: Access) -> Self {
        let mut records = self.clone();
        let mut nodes = records.fleet.nodes.iter_mut();
        if let Some(node) = nodes.find(|node| node.name == name) {
            node.firewall.access = access;
        }
        records
    }

    /// What `node` offers now.
    #[must_use]
    pub fn derive(&self, node: &Node) -> Derived {
        let kinds = RECORDED.into_iter();
        self.derive_from(node, kinds.chain([unfinished as Kind, in_doubt, held]))
    }

    /// What `node` offers without the paths that come and go with what an Operation did, which nobody decided about the node: those
    /// that end with their Operation, and those of a side whose listener is unresolved, which end when that is certain. That of an
    /// unfinished attachment counts as a record.
    pub(super) fn derive_recorded(&self, node: &Node) -> Derived {
        self.derive_from(node, RECORDED.into_iter().chain([unfinished as Kind]))
    }

    fn derive_from(&self, node: &Node, kinds: impl Iterator<Item = Kind>) -> Derived {
        let mut ports: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
        for (opening, reason) in kinds.flat_map(|kind| kind(self, node)) {
            if opening.leaves() {
                ports
                    .entry(opening.name())
                    .or_default()
                    .push((opening, reason));
            }
        }
        let mut exposures: Vec<Declared> = ports
            .into_iter()
            .filter_map(|(name, entries)| self.declare(node, name, entries))
            .collect();
        share_sets(&mut exposures);
        Derived {
            admin: self.addresses(self.admins(), Zone::Wireguard, &node.name),
            exposures,
            unresolved: if self.may_listen(node) {
                self.unresolved.clone()
            } else {
                Vec::new()
            },
        }
    }

    /// One exposure of everything that opens the same port. None when nobody could use it.
    fn declare(&self, node: &Node, name: String, entries: Vec<Entry>) -> Option<Declared> {
        let first = &entries.first()?.0;
        let (zone, protocol, path) = (first.zone, first.protocol, first.path);
        let port = NonZeroU16::new(first.port)?;
        let named: Option<BTreeSet<&str>> =
            entries.iter().map(|(o, _)| o.consumer.as_deref()).collect();
        let consumers = named.map(|names| self.addresses(names, zone, &node.name));
        if consumers.as_ref().is_some_and(BTreeMap::is_empty) {
            return None;
        }
        let own = |address: Option<IpAddr>| match address {
            Some(IpAddr::V4(address)) => Destination::Address(address),
            _ => Destination::Any,
        };
        Some(Declared {
            exposure: Exposure {
                source: match &consumers {
                    Some(_) => Source::Set(name.clone()),
                    None => Source::Any,
                },
                name,
                zone,
                destination: match zone {
                    Zone::ClusterLan => own(Some(address(node, zone)?)),
                    Zone::Wireguard if consumers.is_some() => own(address(node, zone)),
                    _ => Destination::Any,
                },
                port,
                protocol,
                path,
            },
            consumers,
            reasons: entries.into_iter().map(|(_, reason)| reason).collect(),
        })
    }

    /// The addresses of `names` in `zone`, without `own` and the nodes that are leaving.
    fn addresses<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        zone: Zone,
        own: &str,
    ) -> BTreeMap<String, IpAddr> {
        names
            .into_iter()
            .filter(|name| *name != own && !self.fleet.removing.contains(*name))
            .filter_map(|name| Some((name.to_owned(), address(self.node(name)?, zone)?)))
            .collect()
    }

    /// Who may reach SSH everywhere: the Hub's serving node, and every node with a grant to it.
    fn admins(&self) -> impl Iterator<Item = &str> {
        let hub = self.hub.as_deref();
        let granted = self
            .grants
            .iter()
            .filter(move |(_, serving)| Some(serving.as_str()) == hub)
            .map(|(consumer, _)| consumer.as_str());
        hub.into_iter().chain(granted)
    }

    /// Whether the services of `role` run on `node`, or are about to. A `pending` role has a running Operation, which ends
    /// that. One that is `removing` or `failed` counts when it ran before: that may still run. One whose first install failed
    /// never served, also while it is removed. The Hub's own host holds the Hub's role whether or not it is
    /// recorded.
    fn holds(&self, node: &Node, role: &str) -> bool {
        let served = |held: &db::Role| {
            !["removing", "failed"].contains(&held.status.as_str())
                || self
                    .served
                    .contains(&(node.name.clone(), held.role.clone()))
        };
        let mut held = node.roles.iter().filter(|held| served(held));
        if role == HUB_ROLE {
            held.any(|held| is_hub_role(&held.role)) || self.hub.as_ref() == Some(&node.name)
        } else {
            held.any(|held| held.role == role)
        }
    }

    /// Whether Reverb's listener may run on `node`: one is on record there, or the role in any state. When Instances do not come
    /// back from the target of a move that failed, it keeps a running Reverb in a role that never was active.
    fn may_listen(&self, node: &Node) -> bool {
        may_listen(&self.listeners, node)
    }

    /// The zone in which `node` answers at `address` now. None when it is no address of the node, or no longer: a record can
    /// keep the one from before the node got another, and that opens nothing anywhere else.
    fn zone(node: &Node, address: &str) -> Option<Zone> {
        let is = |own: Option<&str>| own == Some(address);
        if is(node.wireguard_ip.as_deref()) {
            Some(Zone::Wireguard)
        } else if is(node.lan_ip.as_deref()) {
            Some(Zone::ClusterLan)
        } else {
            None
        }
    }

    /// The nodes with the address `at` on WireGuard or on their LAN.
    fn at(&self, at: &str) -> impl Iterator<Item = &Node> {
        let has = move |ip: &Option<String>| ip.as_deref() == Some(at);
        self.fleet
            .nodes
            .iter()
            .filter(move |node| has(&node.wireguard_ip) || has(&node.lan_ip))
    }

    /// The Cluster of the node `name`.
    fn cluster_of(&self, name: &str) -> Option<i64> {
        let of = |cluster: &&Cluster| cluster.nodes.iter().any(|member| member == name);
        self.fleet
            .clusters
            .iter()
            .find(of)
            .map(|cluster| cluster.id)
    }

    /// Whether `consumer` reaches `node` at its address `at`. A WireGuard address is one node's alone. A LAN address is only one
    /// within a Cluster, so `consumer` dials this node there only when the two share that LAN.
    fn reaches(&self, consumer: &str, node: &Node, at: &str) -> bool {
        if node.name == consumer || node.wireguard_ip.as_deref() == Some(at) {
            return true;
        }
        self.node(consumer)
            .is_some_and(|consumer| self.shares_lan(consumer, node))
    }

    /// Whether the two nodes are on one LAN: in one Cluster, or on one /24 unless each is in a Cluster of its own.
    fn shares_lan(&self, a: &Node, b: &Node) -> bool {
        let [a, b] = [a, b].map(|n| (self.cluster_of(&n.name), n.lan_ip.as_deref()));
        crate::lan::peer_host(a.0, a.1, b.0, b.1, None).is_some()
    }

    /// Whether the LAN of `node` can have another node at the address of `consumer`. Only within one Cluster is an address
    /// one node's alone. Anywhere else no record says which of the two a source set would admit.
    fn doubled(&self, consumer: &Node, node: &Node) -> bool {
        let [here, there] = [consumer, node].map(|n| self.cluster_of(&n.name));
        (here.is_none() || here != there)
            && self.fleet.nodes.iter().any(|other| {
                other.name != consumer.name
                    && other.lan_ip == consumer.lan_ip
                    && self.shares_lan(other, node)
            })
    }

    /// Whether the address of `consumer` on the LAN of `node` is there, and its own alone.
    fn is_known_on_lan(&self, consumer: &str, node: &Node) -> bool {
        self.node(consumer)
            .is_some_and(|c| self.shares_lan(c, node) && !self.doubled(c, node))
    }

    /// The way of `consumer` to `port` of `node`, at the address `at` that a record gives its service. None when the node no
    /// longer has that address, and for a consumer that is not on the LAN of it: the worker of an Instance can be in another
    /// Cluster than its web side, where its LAN address is somebody else's.
    fn way(
        &self,
        consumer: &str,
        node: &Node,
        (service, at, port): (&str, &str, u16),
        path: Path,
    ) -> Option<Opening> {
        let zone = Self::zone(node, at)?;
        if zone == Zone::ClusterLan
            && node.name != consumer
            && !self.is_known_on_lan(consumer, node)
        {
            return None;
        }
        Some(Opening {
            consumer: Some(consumer.to_owned()),
            path,
            ..everyone(&node.name, service, zone, port, Protocol::Tcp)
        })
    }

    /// The Process that publishes `port` of `node` at its address `at`.
    fn publishes(&self, node: &Node, at: &str, port: u16) -> Option<&Published> {
        let at: Ipv4Addr = at.parse().ok()?;
        self.published.iter().find(|published| {
            published.node == node.name
                && published.port == port
                && (published.address == at || published.address.is_unspecified())
        })
    }

    /// How a connection to `port` of `node` at its address `at` ends: at a container that publishes it there, or at the
    /// node. A container that publishes it on another address leaves this one to a listener of the node.
    fn path(&self, node: &Node, at: &str, port: u16) -> Path {
        match self.publishes(node, at, port) {
            Some(_) => Path::Docker,
            None => Path::Host,
        }
    }

    /// The IPv4 address that the node `consumer` reaches `host` at: the one it is, or the one the private DNS answers that
    /// node for the name. None when it can be another one ([`Self::resolutions`]).
    fn resolve(&self, consumer: &str, host: &str) -> Option<Ipv4Addr> {
        let mut addresses = self.resolutions(consumer, host).into_iter();
        match (addresses.next(), addresses.next()) {
            (Some(Some(IpAddr::V4(address))), None) => Some(address),
            _ => None,
        }
    }

    /// Every address that the node `consumer` may reach `host` at. None among them is an answer that the private DNS does not have.
    fn resolutions(&self, consumer: &str, host: &str) -> BTreeSet<Option<IpAddr>> {
        if let Some(address) = literal(host) {
            return [Some(address)].into();
        }
        if crate::vpn_zone::normalize(host) == "localhost" {
            return [Some(Ipv4Addr::LOCALHOST.into())].into();
        }
        let (Some(names), Some(node)) = (&self.names, self.node(consumer)) else {
            return [None].into();
        };
        let answer = |asks: IpAddr| match names.answer(host, true, asks) {
            Answer::Address(address) => Some(IpAddr::V4(address)),
            Answer::NoData | Answer::Forward => None,
        };
        self.asks_as(node).into_iter().map(answer).collect()
    }

    /// The addresses that the private DNS may see `node` ask from. It has an answer of a node's own only for the one on WireGuard, and a
    /// resolver on the LAN sees the one there, or that of whatever is in between.
    fn asks_as(&self, node: &Node) -> Vec<IpAddr> {
        // An address nobody has gets the answer for everyone.
        let nobody = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let [wireguard, lan] = [Zone::Wireguard, Zone::ClusterLan].map(|zone| address(node, zone));
        let on_wireguard = |server: &str| {
            let mut nodes = self.fleet.nodes.iter();
            nodes.any(|node| node.wireguard_ip.as_deref() == Some(server))
        };
        let resolver = node.dns_server_override.as_deref();
        if resolver.is_none_or(on_wireguard) {
            return vec![wireguard.or(lan).unwrap_or(nobody)];
        }
        [Some(nobody), lan, wireguard]
            .into_iter()
            .flatten()
            .collect()
    }

    /// The node that `consumer` reaches at `host`, an address or a name, and its address there. None for a host outside the
    /// fleet.
    fn reached(&self, consumer: &str, host: &str) -> Option<(&Node, Ipv4Addr)> {
        let address = self.resolve(consumer, host)?;
        // The consumer's own host, whatever a record calls its address.
        if address.is_loopback() {
            return None;
        }
        let at = address.to_string();
        let mut there = self
            .at(&at)
            .filter(|node| self.reaches(consumer, node, &at));
        // Two nodes at one address on one LAN: no record says which of them answers.
        let (node, None) = (there.next()?, there.next()) else {
            return None;
        };
        Some((node, address))
    }

    /// The connection from the node of a Route to its `upstream`, when a Process of a node publishes that port at that
    /// address, and the name of the Process.
    fn proxied(&self, route_node: &str, upstream: &str) -> Option<(Opening, &str)> {
        let UpstreamUrl { host, port, .. } = UpstreamUrl::parse(upstream).ok()?;
        let (node, address) = self.reached(route_node, &host)?;
        let at = address.to_string();
        let published = self.publishes(node, &at, port)?;
        let opening = self.way(route_node, node, (PROCESS, &at, port), Path::Docker)?;
        Some((opening, &published.process))
    }

    /// Every place where the Caddy of `from` may send the requests for `upstream`, as `orbit_caddy` renders the site: more than one
    /// when no record tells them apart. None is the node itself, or out of the fleet, where no node's firewall is asked. A
    /// `restricted` proxy dials its upstream as it is. Any other one on a Cluster's Router dials the member behind a private
    /// production name.
    pub(super) fn dial(&self, from: &str, upstream: &str, restricted: bool) -> Vec<Dial> {
        // The agent refuses a site with any other upstream.
        let Ok(target) = UpstreamUrl::parse(upstream) else {
            return Vec::new();
        };
        let name = target.production_host().filter(|_| !restricted);
        let routed = name.and_then(|name| self.routed(from, name));
        if let Some(Dial::Existing(_)) = routed {
            return routed.into_iter().collect();
        }
        // A Router whose configuration nobody knows may have no proxy for the name. Then the private DNS leads it.
        let recorded = self.proxied(from, upstream).map(|(opening, _)| opening);
        let addresses = self.resolutions(from, &target.host).into_iter();
        let resolved =
            addresses.flat_map(|address| self.leads(from, &target, address, recorded.as_ref()));
        routed.into_iter().chain(resolved).collect()
    }

    /// Where a connection of `from` to the host and port of `target` leads at `address`, one that the host is or resolves to. None is a
    /// host that no record resolves. `recorded` is what the record of the Route opens for it.
    fn leads(
        &self,
        from: &str,
        target: &UpstreamUrl,
        address: Option<IpAddr>,
        recorded: Option<&Opening>,
    ) -> Vec<Dial> {
        let UpstreamUrl { host, port, .. } = target;
        // Caddy dials an unspecified address on its own host, as it does loopback.
        if address.is_some_and(|ip| ip.is_loopback() || ip.is_unspecified()) {
            return Vec::new();
        }
        if let Some(address) = address {
            let at = address.to_string();
            let nodes = self.closest(from, &at);
            if nodes.iter().any(|node| node.name == from) {
                return Vec::new();
            }
            let hosts = self.at_private_host(from, address, &nodes);
            if !nodes.is_empty() || !hosts.is_empty() {
                let hosts = hosts.into_iter().filter(|node| node.name != from);
                let unplaced = hosts.map(|node| {
                    Dial::Unknown(UnknownDial {
                        nodes: vec![node.name.clone()],
                        at: Some(address),
                        port: Some(*port),
                        why: format!("no record says in which zone it has the address {at}"),
                    })
                });
                let placed = nodes.into_iter().map(|node| {
                    let recorded = recorded.filter(|opening| opening.node == node.name);
                    recorded.map_or_else(
                        || Dial::Existing(self.dials(from, node, &at, *port)),
                        |opening| Dial::Recorded(opening.clone()),
                    )
                });
                return placed.chain(unplaced).collect();
            }
        }
        // At its public address a node sees whatever source the way there leaves.
        let public = self.at_public_host(host, address);
        if !public.is_empty() {
            if public.iter().any(|node| node.name == from) {
                return Vec::new();
            }
            let ways = public.into_iter().map(|node| Opening {
                at: address,
                ..everyone(&node.name, PROCESS, Zone::Wan, *port, Protocol::Tcp)
            });
            return ways.map(Dial::Existing).collect();
        }
        let owner = self.owner(host).filter(|owner| *owner != from);
        let owner = owner.filter(|_| literal(host).is_none());
        let lost = owner.map(|owner| {
            Dial::Unknown(UnknownDial {
                nodes: vec![owner.to_owned()],
                at: None,
                port: Some(*port),
                why: format!("the private DNS leads {host} to none of its addresses"),
            })
        });
        lost.into_iter().collect()
    }

    /// What the Cluster configuration of `from` makes of the private production `name`. Only a Router's has a say, and it
    /// replaces the whole dial, the port included. None leaves the name to the private DNS.
    fn routed(&self, from: &str, name: &str) -> Option<Dial> {
        let unknown = |nodes: &mut dyn Iterator<Item = &String>, why: String| {
            let nodes = nodes.filter(|node| *node != from).cloned().collect();
            Some(Dial::Unknown(UnknownDial {
                nodes,
                at: None,
                port: None,
                why,
            }))
        };
        if self.former_config.contains(from) {
            // It names a member of that time, wherever that is now.
            let mut nodes = self.fleet.nodes.iter().map(|node| &node.name);
            let why = format!("node {from} may hold an earlier Cluster configuration");
            return unknown(&mut nodes, why);
        }
        let mut clusters = self.fleet.clusters.iter();
        let cluster = clusters.find(|cluster| {
            let mut routers = cluster.router.iter().chain(&cluster.retiring_router);
            routers.any(|router| router == from)
        })?;
        // A wildcard in the Router's configuration does not count for a name below it. A name that no other member serves is in none
        // that the Router can have, whatever its Cluster is changing.
        let mut routes = self.routes.iter();
        let route = routes.find(|route| !route.public && route.domain == name)?;
        let owner = &route.node;
        if owner == from || !cluster.nodes.contains(owner) {
            return None;
        }
        if cluster.retiring_router.is_some() || cluster.router_status.as_deref() != Some("active") {
            return Some(changing(cluster, from, "its Router"));
        }
        cluster.active_router()?;
        if !route.active {
            return Some(changing(cluster, from, &format!("the Route of {name}")));
        }
        self.member_dial(cluster, from, owner)
    }

    /// Where `router`, that of `cluster`, dials the private sites of `member`.
    fn member_dial(&self, cluster: &Cluster, router: &str, member: &str) -> Option<Dial> {
        for node in [router, member] {
            if self.unfinished_addresses.contains(node) {
                let what = format!("the address of node {node}");
                return Some(changing(cluster, router, &what));
            }
        }
        let node = self.node(member)?;
        let upstream = member_upstream(self.node(router)?, node);
        let way = upstream.as_deref().and_then(|upstream| {
            let (at, port) = upstream.rsplit_once(':')?;
            Some(self.dials(router, node, at, port.parse().ok()?))
        });
        Some(match way {
            Some(way) => Dial::Existing(way),
            None => Dial::Unknown(UnknownDial {
                nodes: vec![member.to_owned()],
                at: None,
                port: None,
                why: format!("it has no address that node {router} could dial"),
            }),
        })
    }

    /// Where the active Router of the Cluster of `member` dials the private sites there. None without one, and on the Router itself.
    pub(super) fn router_dial(&self, member: &str) -> Option<Dial> {
        let mut clusters = self.fleet.clusters.iter();
        let cluster = clusters.find(|cluster| cluster.nodes.iter().any(|name| name == member))?;
        let router = cluster.active_router().filter(|name| *name != member)?;
        self.member_dial(cluster, router, member)
    }

    /// Takes the records as they are once `node` holds the Cluster configuration that they give, and no other.
    pub(super) fn with_current_config(mut self, node: &str) -> Self {
        self.former_config.remove(node);
        self
    }

    /// Whether `node` may hold another configuration of a Cluster than the records give.
    pub(super) fn is_pending(&self, node: &str) -> bool {
        self.fleet.pending.contains(node)
    }

    /// Whether only a proxy that `from` still has reaches the private production name of another node in `upstream`: the Cluster
    /// configuration on record gives it none, and the private DNS leads `from` to nobody who serves the name.
    pub(super) fn needs_proxy(&self, from: &str, upstream: &str) -> bool {
        let Ok(target) = UpstreamUrl::parse(upstream) else {
            return false;
        };
        let Some(name) = target.production_host() else {
            return false;
        };
        let mut routes = self.private_routes();
        let Some(route) = routes.find(|route| route.domain == name && route.node != from) else {
            return false;
        };
        let answers = self.resolutions(from, name);
        self.routed(from, name).is_none() && answers.into_iter().any(|at| !self.serves(route, at))
    }

    /// The private names of `node` that the private DNS does not lead a client to: neither to the node nor to a Router that has
    /// them.
    pub(super) fn unserved_names(&self, node: &str) -> Vec<&str> {
        let own = self.private_routes().filter(|route| route.node == node);
        own.filter(|route| route.active && !self.serves(route, self.client_answer(&route.domain)))
            .map(|route| route.domain.as_str())
            .collect()
    }

    /// The private names of other nodes that the private DNS leads clients to `node` for, though the Cluster configuration on
    /// record gives it no proxy for them: only one that it kept answers there.
    pub(super) fn led_back(&self, node: &str) -> Vec<&str> {
        let own = |address: Option<IpAddr>| {
            let at = address.map(|address| address.to_string());
            at.is_some_and(|at| self.at(&at).any(|there| there.name == node))
        };
        let others = self.private_routes().filter(|route| route.node != node);
        others
            .filter(|route| route.active && own(self.client_answer(&route.domain)))
            .filter(|route| self.routed(node, &route.domain).is_none())
            .map(|route| route.domain.as_str())
            .collect()
    }

    fn private_routes(&self) -> impl Iterator<Item = &Served> {
        self.routes.iter().filter(|route| !route.public)
    }

    /// What the private DNS answers a client that has no answer of its own for `domain`, or for a name below a wildcard.
    fn client_answer(&self, domain: &str) -> Option<IpAddr> {
        let name = domain.replace("*.", "orbit-probe.");
        let nobody = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        match self.names.as_ref()?.answer(&name, true, nobody) {
            Answer::Address(address) => Some(IpAddr::V4(address)),
            Answer::NoData | Answer::Forward => None,
        }
    }

    /// Whether `address` serves the private `route`: its node does, and the active Router of the node's Cluster. An answer alone
    /// says nothing, since a Cluster's suffix answers every name with its Router. An address that no node has is an operator's own.
    fn serves(&self, route: &Served, address: Option<IpAddr>) -> bool {
        let Some(address) = address.filter(|at| !at.is_unspecified() && !at.is_loopback()) else {
            return false;
        };
        let at = address.to_string();
        let mut there = self.at(&at).peekable();
        there.peek().is_none()
            || there.any(|node| {
                let mut clusters = self.fleet.clusters.iter();
                node.name == route.node
                    || clusters.any(|cluster| {
                        cluster.active_router() == Some(&node.name)
                            && cluster.nodes.contains(&route.node)
                    })
            })
    }

    /// The nodes that `from` can mean by the private `address` because it is their host on record, beside those in `placed`, which have it
    /// on WireGuard or on their LAN. A node can be enrolled that way without a `lan_ip`. As a LAN address it is none of another
    /// Cluster's.
    fn at_private_host(&self, from: &str, address: IpAddr, placed: &[&Node]) -> Vec<&Node> {
        let at = address.to_string();
        let wireguard = |node: &&Node| node.wireguard_ip.as_ref() == Some(&at);
        if !is_private(address) || placed.iter().any(wireguard) {
            return Vec::new();
        }
        let here = self.cluster_of(from);
        let shares = |node: &Node| here.is_some() && self.cluster_of(&node.name) == here;
        // Within the Cluster a `lan_ip` is one node's alone, so it comes before the host of a node that has another one.
        let known = placed.iter().any(|node| shares(node));
        let means = |node: &&Node| {
            let near = shares(node) || here.is_none() || self.cluster_of(&node.name).is_none();
            literal(&node.host) == Some(address)
                && !placed.iter().any(|other| other.name == node.name)
                && near
                && (!known || shares(node) && node.lan_ip.is_none())
        };
        self.fleet.nodes.iter().filter(means).collect()
    }

    /// The nodes that are on record with the public `host`, or with the public `address` that it is.
    fn at_public_host(&self, host: &str, address: Option<IpAddr>) -> Vec<&Node> {
        let host = crate::vpn_zone::normalize(host);
        let has = |node: &&Node| match (address, literal(&node.host)) {
            (Some(address), own) => own == Some(address) && !is_private(address),
            (None, own) => own.is_none() && crate::vpn_zone::normalize(&node.host) == host,
        };
        self.fleet.nodes.iter().filter(has).collect()
    }

    /// The node that a record gives the private name `host`: the Hub's, the one of a private Route, or the node named so.
    fn owner(&self, host: &str) -> Option<&str> {
        let host = crate::vpn_zone::normalize(host);
        if crate::vpn_zone::HUB_NAMES.contains(&host.as_str()) {
            return self.hub.as_deref();
        }
        // An exact name comes before a wildcard.
        let private = self.routes.iter().filter(|route| !route.public);
        let named = private.filter(|route| route.is_named(&host));
        if let Some(route) = named.min_by_key(|route| route.domain.starts_with("*.")) {
            return Some(&route.node);
        }
        let domain = &self.fleet.vpn.as_ref()?.domain;
        let mut nodes = self.fleet.nodes.iter();
        let node = nodes.find(|node| {
            let own = crate::vpn_zone::normalize(&format!("{}.{domain}", node.name));
            let below = host.strip_suffix(&own);
            below.is_some_and(|below| below.is_empty() || below.ends_with('.'))
        });
        node.map(|node| node.name.as_str())
    }

    /// The web ports of `node` from everywhere, for a public Route that it is about to serve. An `ingress` node, also one that
    /// is about to be it, has the public ones too.
    pub(super) fn public_web(&self, node: &str, ingress: bool) -> Vec<Opening> {
        let ports = self
            .node(node)
            .map(|node| caddy_ports(node, ingress || self.holds(node, "ingress")));
        let ports = ports.into_iter().flatten();
        ports
            .map(|(port, protocol)| everyone(node, WEB, Zone::Wan, port, protocol))
            .collect()
    }

    /// The connection of `consumer` to TCP `port` of `node` at the address `at`, whether or not anything lets it in.
    fn dials(&self, consumer: &str, node: &Node, at: &str, port: u16) -> Opening {
        let answers = self.answers(node, at, port);
        let (service, path) = answers.unwrap_or((PROCESS, Path::Host));
        // At an address that the node does not have, nobody gets in anywhere ([`Self::sources`]).
        let zone = Self::zone(node, at).unwrap_or(Zone::Wireguard);
        Opening {
            consumer: Some(consumer.to_owned()),
            path,
            at: at.parse().ok(),
            ..everyone(&node.name, service, zone, port, Protocol::Tcp)
        }
    }

    /// The openings that a container on `consumer` needs for its whole `access` (`operations::attach::access`). An endpoint is an
    /// address and a port, which two Clusters can both use, so `known` names the nodes of those that a record or the change
    /// itself leads to, each of which has to let it through. Any other one is the nearest node there. What answers on the
    /// consumer's own node is reached over its Instance bridge and needs none, unless a database is dialed there at an address that
    /// the node lost. An address that no node has, and that `known` does not name, leads out of the fleet.
    #[must_use]
    pub fn endpoints(
        &self,
        consumer: &str,
        access: &serde_json::Value,
        known: &[EndpointNode],
    ) -> Vec<Opening> {
        let mut out = Vec::new();
        for endpoint in access["endpoints"].as_array().into_iter().flatten() {
            let port = endpoint["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok());
            let (Some(at), Some(port)) = (endpoint["address"].as_str(), port) else {
                continue;
            };
            let known = known.iter().filter(|k| k.address == at && k.port == port);
            let known: BTreeSet<&str> = known.map(|k| k.node.as_str()).collect();
            let nodes = if known.is_empty() {
                self.nearest(consumer, at, port)
            } else {
                known.into_iter().filter_map(|k| self.node(k)).collect()
            };
            let others = nodes
                .into_iter()
                .filter(|node| node.name != consumer || self.lost(node, at, port));
            out.extend(others.map(|node| self.dials(consumer, node, at, port)));
        }
        out
    }

    /// Whether the database server on `port` of `node` is no longer there at `at`: neither the node nor its Instance bridge has that
    /// address, as far as the server's record tells.
    fn lost(&self, node: &Node, at: &str, port: u16) -> bool {
        let mut servers = self.servers.iter();
        let server = servers.find(|server| server.node == node.name && server.port == port);
        Self::zone(node, at).is_none()
            && self.publishes(node, at, port).is_none()
            && server.is_some_and(|server| server.bridge_address.as_deref() != Some(at))
    }

    /// The nodes that `consumer` can mean by `at`: the nearest, and of those the ones where a record says that something answers
    /// on `port`. More than one only outside a Cluster, where no record tells them apart.
    fn nearest(&self, consumer: &str, at: &str, port: u16) -> Vec<&Node> {
        let nodes = self.closest(consumer, at);
        let answers = |node: &&Node| self.answers(node, at, port).is_some();
        let answering: Vec<_> = nodes.iter().copied().filter(answers).collect();
        if answering.is_empty() {
            nodes
        } else {
            answering
        }
    }

    /// The nodes at `at` that are the nearest to `consumer`, whatever answers there.
    fn closest(&self, consumer: &str, at: &str) -> Vec<&Node> {
        let ranked = self
            .at(at)
            .filter_map(|node| Some((self.distance(consumer, node, at)?, node)));
        let ranked: Vec<_> = ranked.collect();
        let nearest = ranked.iter().map(|(rank, _)| *rank).min();
        let nearest = ranked.iter().filter(|(rank, _)| Some(*rank) == nearest);
        nearest.map(|(_, node)| *node).collect()
    }

    /// How near `node` is to `consumer` at its address `at`. None in another Cluster: that LAN is not the one of `consumer`.
    fn distance(&self, consumer: &str, node: &Node, at: &str) -> Option<Distance> {
        if node.name == consumer || node.wireguard_ip.as_deref() == Some(at) {
            return Some(Distance::Unique);
        }
        match (self.cluster_of(consumer), self.cluster_of(&node.name)) {
            (Some(a), Some(b)) => (a == b).then_some(Distance::SameCluster),
            _ if self.reaches(consumer, node, at) => Some(Distance::SameLan),
            _ => Some(Distance::Unknown),
        }
    }

    /// What a record says answers on TCP `port` of `node` at `at`, and whether that is a container.
    fn answers(&self, node: &Node, at: &str, port: u16) -> Option<(&'static str, Path)> {
        let serves = |server: &DatabaseServer| {
            let addresses = [&server.address, &server.lan_address];
            server.node == node.name
                && server.port == port
                && addresses.into_iter().flatten().any(|own| own == at)
        };
        let listens = |l: &NodeRecord| l.node == node.name && l.address == at;
        if self.servers.iter().any(serves) {
            Some((DATABASE, Path::Docker))
        } else if port == REVERB_PORT && self.listeners.iter().any(listens) {
            Some((REVERB, Path::Host))
        } else {
            let published = self.publishes(node, at, port);
            published.map(|_| (PROCESS, Path::Docker))
        }
    }

    /// The way of `consumer` to Reverb's private listener on `node`, also before its role is active and after that failed.
    pub(crate) fn listener_way(&self, consumer: &str, node: &Node) -> Option<Opening> {
        let recorded = self.listeners.iter().find(|l| l.node == node.name);
        // A failed removal drops that record. The listener is at the node's host address (`configure_listener`).
        let address = recorded.map_or(node.host.as_str(), |listener| listener.address.as_str());
        self.way(consumer, node, (REVERB, address, REVERB_PORT), Path::Host)
    }

    /// The ways that the web side of `instance` on `consumer` has now: to what a record gives of its `access`, to the `listener` it
    /// was given last, and those of its unfinished environments. `known` as for [`Self::endpoints`].
    pub(super) fn web_side(
        &self,
        (instance, consumer): (i64, &str),
        access: &serde_json::Value,
        known: &[EndpointNode],
        listener: Option<&str>,
    ) -> Vec<Opening> {
        let listener = listener.and_then(|node| self.listener_way(consumer, self.node(node)?));
        let recorded = self.endpoints(consumer, access, known).into_iter();
        let recorded = recorded.chain(listener).filter(|o| self.opens(o));
        let unfinished = self.held.iter().filter(|held| {
            held.unfinished == Some(instance) && held.opening.consumer.as_deref() == Some(consumer)
        });
        recorded
            .chain(unfinished.map(|held| held.opening.clone()))
            .collect()
    }

    /// The ways to `server` on its `node`, of the nodes whose Instances attach it.
    fn attached(&self, server: &DatabaseServer, node: &Node) -> Vec<Opening> {
        let uses = self.database_uses.iter().filter(|u| u.server == server.id);
        let ways = uses.filter_map(|used| {
            let address = match used.network {
                Network::Wireguard => &server.address,
                Network::Lan => &server.lan_address,
            };
            let service = (DATABASE, address.as_deref()?, server.port);
            let way = self.way(&used.consumer, node, service, Path::Docker)?;
            // Attached over the LAN is never a way in over WireGuard.
            (used.network == Network::Wireguard || way.zone == Zone::ClusterLan).then_some(way)
        });
        ways.collect()
    }

    /// The ways to database server `id` where it is now.
    pub(super) fn current_server(&self, id: i64) -> Vec<Opening> {
        let server = self.servers.iter().find(|server| server.id == id);
        let there = server.and_then(|server| Some((server, self.node(&server.node)?)));
        there.map_or_else(Vec::new, |(server, node)| self.attached(server, node))
    }

    /// The ways that the nodes whose Instances attach database server `id` need once it is on `destination`: at `address` over
    /// WireGuard, and at the node's own address on the LAN. One that no record could open there is named too: its node cannot let it
    /// in ([`Self::sources`]). What runs on `destination` itself needs none.
    pub(super) fn moved_server(&self, id: i64, destination: &str, address: &str) -> Vec<Opening> {
        let server = self.servers.iter().find(|server| server.id == id);
        let Some((server, node)) = server.zip(self.node(destination)) else {
            return Vec::new();
        };
        let uses = self
            .database_uses
            .iter()
            .filter(|used| used.server == id && used.consumer != destination);
        let ways = uses.map(|used| {
            let (zone, at) = match used.network {
                Network::Wireguard => (Self::zone(node, address), address.parse().ok()),
                Network::Lan => (Some(Zone::ClusterLan), None),
            };
            // At an address that the node does not have, nobody gets in anywhere.
            let zone = zone.unwrap_or(Zone::Wireguard);
            Opening {
                consumer: Some(used.consumer.clone()),
                path: Path::Docker,
                at,
                ..everyone(destination, DATABASE, zone, server.port, Protocol::Tcp)
            }
        });
        ways.collect()
    }

    /// Whether a record already gives `opening`, whatever the running Operations and unfinished attachments hold.
    #[must_use]
    pub fn opens(&self, opening: &Opening) -> bool {
        self.node(&opening.node).is_some_and(|node| {
            let mut entries = RECORDED.into_iter().flat_map(|kind| kind(self, node));
            entries.any(|(open, _)| opening.is_within(&open))
        })
    }

    /// The addresses that have to get through `opening`: its consumer's, or, when it is for everyone on WireGuard or on the LAN,
    /// those of the Hub and of every node with an agent there. Empty for everyone in another zone.
    ///
    /// # Errors
    ///
    /// Why nobody can get in: the consumer has no address in the zone, or the node none that the consumer dials.
    pub(super) fn sources(&self, opening: &Opening) -> Result<Vec<IpAddr>, String> {
        let zone = opening.zone;
        let node = self.node(&opening.node);
        let node = node.ok_or_else(|| "it is not on record".to_owned())?;
        // No record has the address of a node on the internet.
        let placed = opening.at.filter(|_| zone != Zone::Wan);
        if let Some(at) = placed.filter(|at| address(node, zone) != Some(*at)) {
            return Err(format!("it does not have the address {at}"));
        }
        // An address on another LAN is somebody else's on this one.
        let there = |other: &Node| {
            let near = zone != Zone::ClusterLan || self.shares_lan(other, node);
            address(other, zone).filter(|_| near)
        };
        if let Some(consumer) = &opening.consumer {
            let found = self.node(consumer).and_then(there);
            return found.map(|ip| vec![ip]).ok_or_else(|| {
                let zone = zone.as_str();
                format!("node {consumer} has no address in its zone {zone}")
            });
        }
        let everyone = self.fleet.nodes.iter().filter(|other| {
            (other.agent || self.hub.as_ref() == Some(&other.name))
                && other.name != node.name
                && !self.fleet.removing.contains(&other.name)
        });
        Ok(everyone.filter_map(there).collect())
    }

    /// The address of the node of `opening` in its zone.
    pub(super) fn own_address(&self, opening: &Opening) -> Option<IpAddr> {
        address(self.node(&opening.node)?, opening.zone)
    }

    /// The connection of `dial` to `node`, as one that comes from anyone, on whatever network.
    pub(super) fn anyones(&self, node: &Node, dial: &UnknownDial) -> Opening {
        let https = node.settings.caddy_https_port;
        let port = dial.port.or(https).unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
        Opening {
            at: dial.at,
            ..everyone(&node.name, PROCESS, Zone::Wan, port, Protocol::Tcp)
        }
    }

    /// The ports that the agent of a legacy `node` opens to everyone for its roles, on every interface (the agent's `role_ports`): those of
    /// its Caddy, when it has a role whose sites that serves or `serves_soon`, and those of the broker. `mail-dev` brings none.
    fn legacy_role_ports(&self, node: &Node, serves_soon: bool) -> BTreeSet<(u16, Protocol)> {
        let mut ports = BTreeSet::new();
        if serves_soon || LEGACY_WEB_ROLES.iter().any(|role| self.holds(node, role)) {
            ports.extend(caddy_ports(node, false));
        }
        let (hub, nats) = (self.holds(node, HUB_ROLE), self.holds(node, "nats"));
        if hub || nats {
            let transport = self.ports.transport();
            let broker = nats || !self.ports.broker_external();
            let own = [Some(transport.agent_nats), transport.realtime];
            let own = own.into_iter().flatten().filter(|_| broker);
            let tcp = std::iter::once(transport.nats).chain(own);
            ports.extend(tcp.map(|port| (port.get(), Protocol::Tcp)));
        }
        ports
    }

    /// Whether the table of a legacy node opens `opening` to `source`, or to everyone, by itself, as its agent renders it
    /// (`orbit_firewall::policy`): WireGuard whole; the ports of its roles; the Router of its Cluster to its Caddy, whatever its roles; and
    /// from the /24 of its LAN address a managed database and private DNS. Everything else needs an operator's allow, also a container's
    /// port on the LAN.
    pub(super) fn legacy_opens(
        &self,
        opening: &Opening,
        source: Option<IpAddr>,
        serves_soon: bool,
    ) -> bool {
        if matches!(opening.zone, Zone::Wireguard | Zone::Incus) {
            return true;
        }
        let Some(node) = self.node(&opening.node) else {
            return false;
        };
        let port = (opening.port, opening.protocol);
        if self.legacy_role_ports(node, serves_soon).contains(&port) {
            return true;
        }
        let (Zone::ClusterLan, Some(IpAddr::V4(source))) = (opening.zone, source) else {
            return false;
        };
        let own = opening.at.or_else(|| self.own_address(opening));
        let is_near =
            matches!(own, Some(IpAddr::V4(own)) if source.octets()[..3] == own.octets()[..3]);
        if opening.path == Path::Docker {
            return is_near && opening.service == DATABASE;
        }
        is_near && opening.port == 53 && self.holds(node, "dns")
            || self.admits_member(node, source, port)
    }

    /// Whether `node` admits `source` to `port` as the Router of its Cluster (`snapshot::cluster_lan_allows`).
    fn admits_member(&self, node: &Node, source: Ipv4Addr, port: (u16, Protocol)) -> bool {
        let Fleet {
            nodes,
            clusters,
            departing,
            ..
        } = &self.fleet;
        let listen_port = super::DEFAULT_WIREGUARD_PORT;
        let allows = super::snapshot::cluster_lan_allows(nodes, clusters, departing, listen_port);
        allows.get(&node.name).into_iter().flatten().any(|allow| {
            let is_tcp = allow.protocol == ClusterLanProtocol::Tcp;
            is_tcp && allow.source == source && (allow.port.get(), Protocol::Tcp) == port
        })
    }

    /// The way of `sender` to the fleet's Mailpit at `mail`.
    pub(super) fn mail_opening(&self, sender: &str, mail: MailTarget) -> Option<Opening> {
        let at = Some(IpAddr::V4(mail.address));
        let mut nodes = self.fleet.nodes.iter();
        let holder = nodes.find(|node| address(node, Zone::Wireguard) == at)?;
        Some(self::mail(&holder.name, sender))
    }

    /// The transport ports of the broker, from everyone on WireGuard.
    pub(super) fn broker_openings(&self, node: &str) -> Vec<Opening> {
        let ports = self.ports.transport();
        let ports: BTreeSet<u16> = [Some(ports.nats), Some(ports.agent_nats), ports.realtime]
            .into_iter()
            .flatten()
            .map(NonZeroU16::get)
            .collect();
        ports
            .into_iter()
            .map(|port| everyone(node, BROKER, Zone::Wireguard, port, Protocol::Tcp))
            .collect()
    }

    /// The port of the message bus, from everyone on WireGuard.
    pub(super) fn bus_openings(node: &str) -> Vec<Opening> {
        let port = orbit_proto::firewall::BUS_PORT.get();
        vec![everyone(node, "bus", Zone::Wireguard, port, Protocol::Udp)]
    }
}

/// How a node at an address relates to the one that dials it, the nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Distance {
    /// The node itself, or an address that only one node has.
    Unique,
    SameCluster,
    /// One private /24, and at least one of them is in no Cluster.
    SameLan,
    /// At least one of them is in no Cluster, and no record shows a LAN they share.
    Unknown,
}

/// The node behind an endpoint of a container's access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointNode {
    pub node: String,
    pub address: String,
    pub port: u16,
}

const WEB: &str = "web";
const DATABASE: &str = "database";
const PROCESS: &str = "process";
const REVERB: &str = "reverb";
const BROKER: &str = "broker";

/// The address and port of `[host_ip:]host_port:container_port[/tcp]`. Without an address it is loopback's.
fn listens(spec: &str) -> Option<(Ipv4Addr, u16)> {
    let (listen, _) = spec.strip_suffix("/tcp").unwrap_or(spec).rsplit_once(':')?;
    let (ip, port) = listen.split_once(':').unwrap_or(("127.0.0.1", listen));
    let ip: Ipv4Addr = ip.parse().ok()?;
    (!ip.is_loopback()).then_some((ip, port.parse().ok()?))
}

/// The way of `router` to any other member while `cluster` changes `what`: no record tells it.
fn changing(cluster: &Cluster, router: &str, what: &str) -> Dial {
    let others = cluster.nodes.iter().filter(|node| *node != router);
    Dial::Unknown(UnknownDial {
        nodes: others.cloned().collect(),
        at: None,
        port: None,
        why: format!("the Cluster {} is changing {what}", cluster.name),
    })
}

/// The address that `host` is, an IPv6 one with or without brackets. An IPv4 address in IPv6 form is dialled as the one it is.
fn literal(host: &str) -> Option<IpAddr> {
    let address: IpAddr = host.trim_matches(['[', ']']).parse().ok()?;
    Some(address.to_canonical())
}

/// Whether `address` is one of some LAN, which another LAN can have as well.
fn is_private(address: IpAddr) -> bool {
    matches!(address, IpAddr::V4(address) if address.is_private())
}

/// The address of `node` in `zone`.
fn address(node: &Node, zone: Zone) -> Option<IpAddr> {
    match zone {
        Zone::Wireguard => node.wireguard_ip.as_deref()?.parse().ok(),
        Zone::ClusterLan => crate::lan::private_host(node.lan_ip.as_deref()?).map(IpAddr::V4),
        Zone::Incus | Zone::Wan => None,
    }
}

fn everyone(node: &str, service: &str, zone: Zone, port: u16, protocol: Protocol) -> Opening {
    Opening {
        node: node.to_owned(),
        consumer: None,
        service: service.into(),
        zone,
        port,
        protocol,
        path: Path::Host,
        at: None,
    }
}

fn record(name: impl Into<String>) -> Reason {
    Reason::Record(name.into())
}

/// The node's own Caddy: from WireGuard and the Instance bridge with a web role, on the LAN from the Router of its Cluster
/// and from ingress nodes, and from everywhere only on an ingress node or one that serves a public Route itself.
fn web(records: &Records, node: &Node) -> Vec<Entry> {
    let ports = web_ports(records, node);
    let from = |zone, consumer: Option<&String>, reason: &Reason| {
        let open = |(port, protocol): &(u16, Protocol)| Opening {
            consumer: consumer.cloned(),
            ..everyone(&node.name, WEB, zone, *port, *protocol)
        };
        ports
            .iter()
            .map(|port| (open(port), reason.clone()))
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    let role = WEB_ROLES
        .into_iter()
        .chain([HUB_ROLE])
        .find(|role| records.holds(node, role));
    if let Some(role) = role {
        let reason = record(format!("role {role}"));
        out.extend(from(Zone::Wireguard, None, &reason));
        out.extend(from(Zone::Incus, None, &reason));
        for (consumer, reason) in web_peers(records, node) {
            out.extend(from(Zone::ClusterLan, Some(&consumer), &reason));
        }
    }
    if records.holds(node, "ingress") {
        out.extend(from(Zone::Wan, None, &record("role ingress")));
    }
    for route in &records.routes {
        if route.public && route.node == node.name {
            let reason = record(format!("route {}", route.domain));
            out.extend(from(Zone::Wan, None, &reason));
        }
    }
    out
}

fn web_ports(records: &Records, node: &Node) -> BTreeSet<(u16, Protocol)> {
    caddy_ports(node, records.holds(node, "ingress"))
}

/// The ports of the node's own Caddy: HTTP, and HTTPS over TCP and, for HTTP/3, over UDP. An `ingress` node keeps the public
/// ones too.
fn caddy_ports(node: &Node, ingress: bool) -> BTreeSet<(u16, Protocol)> {
    let settings = &node.settings;
    let http = settings.caddy_http_port.unwrap_or(DEFAULT_CADDY_HTTP_PORT);
    let https = settings
        .caddy_https_port
        .unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
    let mut pairs = vec![(http, https)];
    if ingress {
        pairs.push((DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT));
    }
    let ports = pairs.into_iter().flat_map(|(http, https)| {
        [
            (http, Protocol::Tcp),
            (https, Protocol::Tcp),
            (https, Protocol::Udp),
        ]
    });
    ports.collect()
}

/// Who visits the node's Caddy over the LAN: the Routers of its Cluster, a retiring one and that of a Cluster it is leaving
/// included, and the ingress nodes that share its LAN. A strict node also keeps a Router that may still hold an earlier
/// configuration, for as long as a site of that Router works by its proxy to the node.
fn web_peers(records: &Records, node: &Node) -> Vec<(String, Reason)> {
    let mut out = Vec::new();
    for cluster in &records.fleet.clusters {
        let member = cluster.nodes.contains(&node.name);
        let departing = records
            .fleet
            .departing
            .iter()
            .any(|(name, id)| *name == node.name && *id == cluster.id);
        if member || departing {
            let routers = cluster.router.iter().chain(&cluster.retiring_router);
            let reason = record(format!("cluster {}", cluster.name));
            out.extend(routers.map(|router| (router.clone(), reason.clone())));
        }
    }
    if node.firewall.access == Access::Strict {
        let proxied = |router: &&String| {
            let mut sites = records.routes.iter().filter(|site| site.node == **router);
            sites.any(|site| {
                let upstream = site.upstream.as_deref().map(UpstreamUrl::parse);
                let Some(Ok(upstream)) = upstream else {
                    return false;
                };
                let mut named = records.routes.iter().filter(|route| !route.public);
                upstream.production_host().is_some_and(|name| {
                    named.any(|route| route.domain == name && route.node == node.name)
                })
            })
        };
        let kept = records
            .fleet
            .pending
            .iter()
            .filter(|router| **router != node.name);
        for router in kept.filter(proxied) {
            out.push((router.clone(), record(format!("proxies kept by {router}"))));
        }
    }
    for ingress in &records.fleet.nodes {
        let shares = || records.shares_lan(ingress, node) && !records.doubled(ingress, node);
        if ingress.name != node.name && records.holds(ingress, "ingress") && shares() {
            out.push((ingress.name.clone(), record("role ingress")));
        }
    }
    out
}

/// The fleet's private DNS. Its LAN listener is part of the role's own floor.
fn dns(records: &Records, node: &Node) -> Vec<Entry> {
    if !records.holds(node, "dns") {
        return Vec::new();
    }
    [Protocol::Tcp, Protocol::Udp]
        .map(|protocol| {
            let opening = everyone(&node.name, "dns", Zone::Wireguard, 53, protocol);
            (opening, record("role dns"))
        })
        .into()
}

/// The broker, on the node with its role or on the Hub's own host while it runs there, and the message bus. The cutover of a
/// `nats` relocation moves the role first: its source has the broker that the Hub dials until the handoff finished, also when
/// the relocation failed in between.
fn broker(records: &Records, node: &Node) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut open = |openings: Vec<Opening>, role: &str| {
        let reason = record(format!("role {role}"));
        out.extend(openings.into_iter().map(|o| (o, reason.clone())));
    };
    if records.holds(node, "nats") {
        open(records.broker_openings(&node.name), "nats");
    } else if records.holds(node, HUB_ROLE) && !records.ports.broker_external() {
        open(records.broker_openings(&node.name), HUB_ROLE);
    }
    if records.former_broker.as_ref() == Some(&node.name) {
        open(records.broker_openings(&node.name), "nats");
    }
    if records.holds(node, BUS_ROLE) {
        open(Records::bus_openings(&node.name), BUS_ROLE);
    }
    out
}

/// The database servers of the node, for the nodes whose Instances attach one, on the network they attach it over.
fn databases(records: &Records, node: &Node) -> Vec<Entry> {
    let servers = records.servers.iter().filter(|s| s.node == node.name);
    let entries = servers.flat_map(|server| {
        let reason = record(format!("database server {}", server.slug));
        let ways = records.attached(server, node).into_iter();
        ways.map(move |opening| (opening, reason.clone()))
    });
    entries.collect()
}

/// The published ports of the node's own Processes, for the nodes whose Instances attach one and for those whose Routes
/// proxy to one.
fn processes(records: &Records, node: &Node) -> Vec<Entry> {
    let mut out = Vec::new();
    for used in records.service_uses.iter().filter(|u| u.node == node.name) {
        let service = (PROCESS, used.address.as_str(), used.port);
        if let Some(opening) = records.way(&used.consumer, node, service, Path::Docker) {
            out.push((opening, record(format!("process {}", used.process))));
        }
    }
    for route in &records.routes {
        let proxied = route
            .upstream
            .as_deref()
            .and_then(|upstream| records.proxied(&route.node, upstream))
            .filter(|(opening, _)| opening.node == node.name);
        if let Some((opening, process)) = proxied {
            let name = format!("process {process} for route {}", route.domain);
            out.push((opening, record(name)));
        }
    }
    out
}

/// The fleet's Mailpit, for the development nodes whose containers send their mail there.
fn mailpit(records: &Records, node: &Node) -> Vec<Entry> {
    if !records.holds(node, crate::development_mail::ROLE) {
        return Vec::new();
    }
    let senders = records
        .fleet
        .nodes
        .iter()
        .filter(|sender| records.holds(sender, "app-dev"));
    senders
        .map(|sender| (mail(&node.name, &sender.name), record("role mail-dev")))
        .collect()
}

fn mail(holder: &str, sender: &str) -> Opening {
    Opening {
        consumer: Some(sender.to_owned()),
        ..everyone(
            holder,
            "mailpit",
            Zone::Wireguard,
            MAILPIT_SMTP_PORT,
            Protocol::Tcp,
        )
    }
}

/// Reverb's private listener, for the nodes whose Instances were given it, as long as it may run. A listener that an Instance would
/// get with its next change is not one it uses, and one that it may have got is no proof ([`Derived::unresolved`]).
fn reverb(records: &Records, node: &Node) -> Vec<Entry> {
    if !records.holds(node, "websocket") {
        return Vec::new();
    }
    let given = records
        .listener_uses
        .iter()
        .filter(|(_, listener)| *listener == node.name);
    let uses = given.filter_map(|(consumer, _)| {
        let opening = records.listener_way(consumer, node)?;
        Some((opening, record("websocket listener")))
    });
    uses.collect()
}

/// The node's Conn Server, for the nodes with a grant to it (`accessible_by`).
fn conn_server(records: &Records, node: &Node) -> Vec<Entry> {
    if !records.conn_servers.contains(&node.name) {
        return Vec::new();
    }
    let consumers = records.grants.iter().filter(|(_, on)| *on == node.name);
    consumers
        .flat_map(|(consumer, _)| {
            [Protocol::Tcp, Protocol::Udp].map(|protocol| {
                let opening = Opening {
                    consumer: Some(consumer.clone()),
                    ..everyone(&node.name, "conn", Zone::Wireguard, CONN_PORT, protocol)
                };
                (opening, record("conn server"))
            })
        })
        .collect()
}

/// What the extensions declare: the enabled ones for their services, and all of them for their cleanup.
fn extensions(records: &Records, node: &Node) -> Vec<Entry> {
    records
        .extensions
        .iter()
        .flat_map(|(reason, declared)| {
            records
                .extension_openings(declared)
                .into_iter()
                .filter(|opening| opening.node == node.name)
                .map(move |opening| (opening, reason.clone()))
        })
        .collect()
}

impl Records {
    /// One opening for each consumer that an extension names, the Hub's own node included when it asks for it.
    pub(super) fn extension_openings(
        &self,
        declared: &orbit_extension::NodeExposure,
    ) -> Vec<Opening> {
        let hub = self.hub.as_ref().filter(|_| declared.hub);
        let consumers = declared.consumers.iter().chain(hub);
        if let Some(host) = declared.host() {
            let endpoint = (declared.service, host, declared.port);
            return consumers
                .filter_map(|consumer| self.endpoint(consumer, endpoint))
                .collect();
        }
        let Some(node) = self.node(&declared.node) else {
            return Vec::new();
        };
        let at = node.wireguard_ip.as_deref();
        let path = at.map_or(Path::Host, |at| self.path(node, at, declared.port));
        consumers
            .map(|consumer| Opening {
                consumer: Some(consumer.clone()),
                path,
                ..everyone(
                    &node.name,
                    declared.service,
                    Zone::Wireguard,
                    declared.port,
                    Protocol::Tcp,
                )
            })
            .collect()
    }

    /// The way of `consumer` to the service it dials at `host`. None where a Route serves that name on `port`: that is the
    /// web access of its node.
    fn endpoint(
        &self,
        consumer: &str,
        (service, host, port): (&str, &str, u16),
    ) -> Option<Opening> {
        let (node, address) = self.reached(consumer, host)?;
        if self.serves_route(node, host, port) {
            return None;
        }
        let at = address.to_string();
        let path = self.path(node, &at, port);
        self.way(consumer, node, (service, &at, port), path)
    }

    /// Whether the Caddy of `node` serves a Route for `host` on `port`: one of its own, or one it passes on to the node of
    /// the Route.
    fn serves_route(&self, node: &Node, host: &str, port: u16) -> bool {
        let host = crate::vpn_zone::normalize(host);
        let passes_on = |to: &str| {
            self.node(to).is_some_and(|to| {
                web_peers(self, to)
                    .iter()
                    .any(|(from, _)| *from == node.name)
            })
        };
        web_ports(self, node).contains(&(port, Protocol::Tcp))
            && self
                .routes
                .iter()
                .filter(|route| route.is_named(&host))
                .any(|route| route.node == node.name || passes_on(&route.node))
    }
}

/// The paths that end with their Operation.
fn held(records: &Records, node: &Node) -> Vec<Entry> {
    opened(records, node, |held| {
        let running = held.unfinished.is_none();
        running.then_some(Reason::Operation(held.operation))
    })
}

/// The paths of the attachments that failed after they may have written an environment.
fn unfinished(records: &Records, node: &Node) -> Vec<Entry> {
    opened(records, node, |held| {
        let environment = held.unfinished.filter(|_| held.side.is_none());
        environment.map(Reason::Unfinished)
    })
}

/// The paths of the sides that may have another listener than the one on record.
fn in_doubt(records: &Records, node: &Node) -> Vec<Entry> {
    opened(records, node, |held| {
        let listener = held.unfinished.filter(|_| held.side.is_some());
        listener.map(Reason::Unfinished)
    })
}

/// The paths that Operations opened on the node, of those that `reason` names one for. On its LAN they open to a consumer only
/// what a record could.
fn opened(records: &Records, node: &Node, reason: fn(&Held) -> Option<Reason>) -> Vec<Entry> {
    let admits = |opening: &Opening| match &opening.consumer {
        Some(consumer) if opening.zone == Zone::ClusterLan => {
            records.is_known_on_lan(consumer, node)
        }
        _ => true,
    };
    records
        .held
        .iter()
        .filter(|held| held.opening.node == node.name && admits(&held.opening))
        .filter_map(|held| Some((held.opening.clone(), reason(held)?)))
        .collect()
}

/// Asks every enabled extension what its services use, and then every extension what its cleanup still has to reach: what a
/// change takes out of the first answer meanwhile is in the second.
async fn declared(
    state: &AppState,
    nodes: &[Node],
) -> Result<Vec<(Reason, orbit_extension::NodeExposure)>, JobError> {
    let registry = crate::extensions::registry();
    let silent = |slug: &str, e: orbit_extension::Refusal| {
        let message = format_args!("{slug} did not say what it uses: {}", e.message);
        JobError::coded(e.code, message)
    };
    let mut out = Vec::new();
    let enabled = db::extensions::enabled().await.map_err(db_err)?;
    if !enabled.is_empty() {
        let facts = crate::extension_host::node_facts(state, nodes.to_vec())
            .await
            .map_err(|e| JobError::coded(e.code, e.message))?;
        for extension in enabled.iter().filter_map(|slug| registry.find(slug)) {
            let slug = extension.slug();
            let declared = extension.node_exposures(&facts).await;
            let declared = declared.map_err(|e| silent(slug, e))?.into_iter();
            let reason = record(format!("extension {slug}"));
            out.extend(declared.map(|declared| (reason.clone(), declared)));
        }
    }
    for extension in registry.iter() {
        let slug = extension.slug();
        let cleanup = extension.cleanup_exposures().await;
        let cleanup = cleanup.map_err(|e| silent(slug, e))?.into_iter();
        let reason = record(format!("cleanup of extension {slug}"));
        out.extend(cleanup.map(|cleanup| (reason.clone(), cleanup.into())));
    }
    Ok(out)
}

/// Derives every node again, now and then, and brings each one whose content changed to a new revision. No node waits for
/// another: one that is slow, or busy with another order, is left to a later turn.
pub async fn supervise(state: AppState) {
    // What was last said, so that a lasting problem is not said again every few seconds.
    let (mut failed, mut unresolved) = (None, Vec::new());
    loop {
        tokio::time::sleep(INTERVAL).await;
        match changed(&state).await {
            Ok((records, nodes)) => {
                failed = None;
                // A running Operation may still settle the side it put in doubt.
                let lasting = |side: &&UnresolvedListener| !side.running;
                let now: Vec<_> = records.unresolved.iter().filter(lasting).cloned().collect();
                if now != unresolved {
                    unresolved = now;
                    for side in &unresolved {
                        tracing::warn!(instance = side.instance_id, side = side.side, node = %side.consumer, "no record tells which websocket listener the Instance was given: deploy it before a node gets strict access");
                    }
                }
                let records = Arc::new(records);
                for node in nodes {
                    let (state, records) = (state.clone(), Arc::clone(&records));
                    laravel::task::spawn(async move { bring(&state, &node, &records).await });
                }
            }
            Err(error) => {
                if failed.as_deref() != Some(error.code()) {
                    tracing::warn!(code = error.code(), %error, "could not derive the nodes' firewall exposures");
                    failed = Some(error.code().to_owned());
                }
            }
        }
    }
}

/// One turn of [`supervise`], which waits for every node.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn refresh(state: &AppState) {
    if let Ok((records, nodes)) = changed(state).await {
        let brought = nodes.iter().map(|node| bring(state, node, &records));
        futures::future::join_all(brought).await;
    }
}

/// The records, read once for the whole turn, and the connected nodes that need another delivery by them. A node that is away
/// gets it with its next report.
async fn changed(state: &AppState) -> Result<(Records, Vec<String>), JobError> {
    let records = Records::load(state, None).await?;
    let nodes = records.fleet.nodes.iter().filter(|node| {
        state.presence.is_online(&node.name)
            && !records.fleet.removing.contains(&node.name)
            && super::snapshot::due(state, node, &records)
    });
    let nodes = nodes.map(|node| node.name.clone()).collect();
    Ok((records, nodes))
}

async fn bring(state: &AppState, node: &str, records: &Records) {
    if let Err(error) = super::snapshot::deliver_when_free(state, node, records).await {
        tracing::warn!(%node, code = error.code(), %error, "the node's changed firewall waits for another try");
    }
}

#[cfg(test)]
#[path = "exposures_tests.rs"]
pub(super) mod tests;
