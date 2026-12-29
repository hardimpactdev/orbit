//! What each Linux node offers to whom, derived from the Hub's own records: the source sets and exposures of its firewall
//! snapshot ([`orbit_proto::firewall::exposure`]). A `legacy` node ignores them. A `strict` one opens nothing else but SSH,
//! for the `admin` set, and what an operator's rule allows.
//!
//! - [`Records`] is one read of everything the derivation uses. Each kind of record has one function, which names the
//!   [`Opening`]s of one node: [`web`], [`dns`], [`broker`], [`databases`], [`processes`], [`mailpit`], [`reverb`],
//!   [`conn_server`], [`extensions`], and [`held`] for the paths a running Operation opened ([`super::paths`]).
//! - Consumers are nodes. An Instance leaves its node with the node's own address, on WireGuard and on the LAN. One on the
//!   same node comes over the Instance bridge, which the node's own policy guards.
//! - Nothing marks the nodes a changed record touches. [`supervise`] derives every node again and compares it with what the
//!   Hub numbered last, so no writer can forget one, and only a node whose content changed gets a new revision. An
//!   Operation does not wait for it: it opens its path itself.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU16;
use std::time::Duration;

use orbit_proto::firewall::exposure::{
    ADMIN_SET, Destination, Exposure, Path, Protocol, Source, Zone,
};
use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
use orbit_proto::{BUS_ROLE, FIREWALL_STRICT_CAPABILITY, HUB_ROLE, MAILPIT_SMTP_PORT, is_hub_role};
use serde::Serialize;
use uuid::Uuid;

use super::HubPorts;
use crate::AppState;
use crate::db::clusters::Cluster;
use crate::db::databases::Network;
use crate::db::held_paths::{self, Held};
use crate::db::websockets::NodeRecord;
use crate::db::{self, Node, sql};
use crate::operations::attach::{REVERB_PORT, listener_for};
use crate::operations::{JobError, db_err};

/// How often every node is derived again.
const INTERVAL: Duration = Duration::from_secs(5);

/// The roles whose node serves web pages with its own Caddy (the agent's `serves_web`).
const WEB_ROLES: [&str; 5] = ["ingress", "app-dev", "app-prod", "websocket", "mail-dev"];

/// The port of a Conn Server on its host.
const CONN_PORT: u16 = 3773;

/// One port of `node` and one node that may use it. Openings of the same port are one exposure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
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
    /// The address the consumer dials when a record names it. None is the node's own in the zone.
    pub at: Option<IpAddr>,
}

impl Opening {
    /// Whether it leads to another node. What a node has of itself it reaches without its own firewall.
    pub(super) fn leaves(&self) -> bool {
        self.consumer.as_ref() != Some(&self.node)
    }

    /// Whether `other` is the same port, whoever uses it.
    fn is_port_of(&self, other: &Self) -> bool {
        let key = |o: &Self| {
            (
                o.node.clone(),
                o.service.clone(),
                o.zone,
                o.port,
                o.protocol,
                o.path,
            )
        };
        key(self) == key(other)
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

/// Why a port is open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Reason {
    /// A record of the Hub needs it: a role, a Route, an attachment.
    Record { name: String },
    /// A running Operation uses it, or is about to.
    Operation { operation_id: Uuid },
    /// An attachment failed after it may have written the Instance's environment, which its app may use.
    UnfinishedAttachment {
        operation_id: Uuid,
        instance_id: i64,
    },
}

/// What one record opens.
type Entry = (Opening, Reason);

/// What one kind of record opens on a node.
type Kind = fn(&Records, &Node) -> Vec<Entry>;

/// Every kind but the paths that Operations hold.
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

impl Declared {
    /// Whether an attachment that failed keeps it open.
    #[must_use]
    pub fn unfinished(&self) -> bool {
        let mut reasons = self.reasons.iter();
        reasons.any(|reason| matches!(reason, Reason::UnfinishedAttachment { .. }))
    }
}

/// What the Hub derives for one node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Derived {
    /// Who reaches SSH on a strict node.
    pub admin: BTreeMap<String, IpAddr>,
    /// By name.
    pub exposures: Vec<Declared>,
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

/// Everything the derivation reads.
#[derive(Debug, Clone)]
pub struct Records {
    /// Every node, those on their way out too.
    pub(super) nodes: Vec<Node>,
    /// The nodes a removal claimed. Nobody admits them any more.
    pub(super) removing: BTreeSet<String>,
    pub(super) clusters: Vec<Cluster>,
    pub(super) departing: Vec<(String, i64)>,
    hub: Option<String>,
    /// Each consumer and the node it may reach.
    grants: Vec<(String, String)>,
    routes: Vec<Served>,
    servers: Vec<DatabaseServer>,
    database_uses: Vec<DatabaseUse>,
    service_uses: Vec<ServiceUse>,
    published: Vec<Published>,
    listeners: Vec<NodeRecord>,
    /// Those whose role is not active yet, too.
    every_listener: Vec<NodeRecord>,
    /// The roles that were active on a node once ([`Self::holds`]).
    served: BTreeSet<(String, String)>,
    /// The nodes that run an Instance, or its workers, with a websocket app, and the listener each was given last.
    reverb_uses: BTreeSet<(String, Option<String>)>,
    conn_servers: BTreeSet<String>,
    ports: HubPorts,
    extensions: Vec<(&'static str, orbit_extension::NodeExposure)>,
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
    /// When a record does not read, or an enabled extension cannot say what it uses: an incomplete answer would close what
    /// it leaves out.
    pub async fn load(state: &AppState, planned: Option<Cluster>) -> Result<Self, JobError> {
        let nodes = db::list_nodes(None, usize::MAX >> 1)
            .await
            .map_err(db_err)?;
        let extensions = declared(state, &nodes).await?;
        let mut records = Self::read(state, nodes, extensions).await.map_err(db_err)?;
        if let Some(planned) = planned {
            records.clusters.retain(|cluster| cluster.id != planned.id);
            records.clusters.push(planned);
        }
        Ok(records)
    }

    async fn read(
        state: &AppState,
        nodes: Vec<Node>,
        extensions: Vec<(&'static str, orbit_extension::NodeExposure)>,
    ) -> db::Result<Self> {
        let grants = sql("SELECT c.name, s.name FROM node_access a JOIN nodes c ON c.id = a.consumer JOIN nodes s ON s.id = a.serving
             ORDER BY 1, 2")?
            .select()
            .await?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect::<db::Result<_>>()?;
        // A Route that is being removed still answers. One that failed is not served.
        let routes = sql(
            "SELECT domain, (SELECT name FROM nodes WHERE id = node), publication = 'public', upstream FROM routes WHERE status <> 'failed' ORDER BY id",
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
            })
        })
        .collect::<db::Result<_>>()?;
        let servers = sql(
            "SELECT id, slug, (SELECT name FROM nodes WHERE id = node), port, address, lan_address FROM database_servers ORDER BY id",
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
            })
        })
        .collect::<db::Result<_>>()?;
        let database_uses = sql(concat!(
            "SELECT DISTINCT c.server_id, t.network = 'lan', i.consumer FROM database_connection_targets t
             JOIN database_connections c ON c.id = t.database_connection_id JOIN ",
            runs_on!(),
            " i ON i.id = t.instance_id ORDER BY 1, 2, 3"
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
        let reverb_uses = sql(
            "SELECT n.name, l.name FROM websocket_app_targets t JOIN instances i ON i.id = t.instance_id
                 JOIN nodes n ON n.id = i.node LEFT JOIN nodes l ON l.id = t.listener_node
             UNION
             SELECT n.name, l.name FROM websocket_app_targets t JOIN instances i ON i.id = t.instance_id
                 JOIN nodes n ON n.id = i.worker_node LEFT JOIN nodes l ON l.id = t.worker_listener_node",
        )?
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect::<db::Result<_>>()?;
        Ok(Self {
            nodes,
            removing: db::vpn::removing_nodes().await?,
            clusters: db::clusters::list().await?,
            departing: db::clusters::departing_nodes().await?,
            hub: crate::access::hub_node(state).await?,
            grants,
            routes,
            servers,
            database_uses,
            service_uses,
            published,
            listeners: db::websockets::node_records().await?,
            every_listener: db::websockets::every_node_record().await?,
            served,
            reverb_uses,
            conn_servers: db::conn::list_node_env_summaries()
                .await?
                .into_iter()
                .map(|server| server.node)
                .collect(),
            ports: state.firewall_ports,
            extensions,
            held: held_paths::list().await?,
        })
    }

    pub(super) fn transport(&self) -> orbit_proto::firewall::TransportPorts {
        self.ports.transport()
    }

    #[must_use]
    pub fn node(&self, name: &str) -> Option<&Node> {
        self.nodes.iter().find(|node| node.name == name)
    }

    /// The node at each WireGuard address.
    #[must_use]
    pub fn names(&self) -> BTreeMap<IpAddr, String> {
        self.nodes
            .iter()
            .filter_map(|node| Some((address(node, Zone::Wireguard)?, node.name.clone())))
            .collect()
    }

    /// What `node` offers now.
    #[must_use]
    pub fn derive(&self, node: &Node) -> Derived {
        let mut ports: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
        let kinds = RECORDED.into_iter().chain([held as Kind]);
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
            .filter(|name| *name != own && !self.removing.contains(*name))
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
    /// that. One that is `removing` or `failed` counts when it was active before: what ran may still run. One whose first
    /// install failed never served, also while it is removed. The Hub's own host holds the Hub's role whether or not it is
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

    /// The zone in which `node` answers at `address`.
    fn zone(node: &Node, address: &str) -> Zone {
        if node.lan_ip.as_deref() == Some(address) && node.wireguard_ip.as_deref() != Some(address)
        {
            Zone::ClusterLan
        } else {
            Zone::Wireguard
        }
    }

    /// The nodes with the address `at` on WireGuard or on their LAN.
    fn at(&self, at: &str) -> impl Iterator<Item = &Node> {
        let has = move |ip: &Option<String>| ip.as_deref() == Some(at);
        self.nodes
            .iter()
            .filter(move |node| has(&node.wireguard_ip) || has(&node.lan_ip))
    }

    /// The Cluster of the node `name`.
    fn cluster_of(&self, name: &str) -> Option<i64> {
        let of = |cluster: &&Cluster| cluster.nodes.iter().any(|member| member == name);
        self.clusters.iter().find(of).map(|cluster| cluster.id)
    }

    /// How near `node` is to `consumer` at its address `at`. A LAN address is only one within a Cluster, so the nearest node
    /// that has it is the one `consumer` reaches. None in another Cluster: that LAN is not the one of `consumer`.
    fn distance(&self, consumer: &str, node: &Node, at: &str) -> Option<Distance> {
        let is = |address: Option<&str>| address == Some(at);
        let lan = is(node.lan_ip.as_deref());
        if node.name == consumer
            || is(node.wireguard_ip.as_deref())
            || (!lan && is(Some(&node.host)))
        {
            return Some(Distance::Unique);
        }
        match (self.cluster_of(consumer), self.cluster_of(&node.name)) {
            (Some(a), Some(b)) if a == b => Some(Distance::SameCluster),
            (Some(_), Some(_)) => None,
            _ => {
                let own = self.node(consumer).and_then(|node| node.lan_ip.as_deref());
                let shared = crate::lan::peer(own, Some(at)).is_some();
                Some(if shared {
                    Distance::SameLan
                } else {
                    Distance::Unknown
                })
            }
        }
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

    /// How a connection to `port` of `node` over WireGuard ends: at a container that publishes it there, or at the node. A
    /// container that publishes it on another address leaves this one to a listener of the node.
    fn path(&self, node: &str, port: u16) -> Path {
        let published = self.node(node).and_then(|node| {
            let at = node.wireguard_ip.as_deref()?;
            self.publishes(node, at, port)
        });
        match published {
            Some(_) => Path::Docker,
            None => Path::Host,
        }
    }

    /// The openings that `consumer` needs for a container's whole `access` (`operations::attach::access`). An endpoint is an
    /// address and a port, which two Clusters can both use, so `known` names the nodes of those that a record or the change
    /// itself leads to. Any other one is the nearest node there. What answers on the consumer's own node is reached over its
    /// Instance bridge and needs none.
    #[must_use]
    pub fn endpoints(
        &self,
        consumer: &str,
        access: &serde_json::Value,
        known: &[EndpointNode],
    ) -> Vec<Opening> {
        let endpoints = access["endpoints"].as_array();
        endpoints
            .into_iter()
            .flatten()
            .filter_map(|endpoint| {
                let at = endpoint["address"].as_str()?;
                let port = u16::try_from(endpoint["port"].as_u64()?).ok()?;
                let (node, service, path) = self.endpoint(consumer, at, port, known)?;
                (node.name != consumer).then(|| Opening {
                    node: node.name.clone(),
                    consumer: Some(consumer.to_owned()),
                    service: service.into(),
                    zone: Self::zone(node, at),
                    port,
                    protocol: Protocol::Tcp,
                    path,
                    at: at.parse().ok(),
                })
            })
            .collect()
    }

    /// The node behind `port` of `at` for `consumer`, and what answers there.
    fn endpoint(
        &self,
        consumer: &str,
        at: &str,
        port: u16,
        known: &[EndpointNode],
    ) -> Option<(&Node, &'static str, Path)> {
        let servers = self.servers.iter().filter(|server| {
            let addresses = [&server.address, &server.lan_address];
            server.port == port && addresses.into_iter().flatten().any(|address| address == at)
        });
        let servers = servers.map(|server| (&server.node, DATABASE, Path::Docker));
        let listeners = self.every_listener.iter();
        let listeners = listeners
            .filter(|listener| port == REVERB_PORT && listener.address == at)
            .map(|listener| (&listener.node, REVERB, Path::Host));
        // What a record says answers there comes before a node that only has the address.
        let recorded = servers
            .chain(listeners)
            .filter_map(|(node, service, path)| Some((self.node(node)?, service, path, true)));
        let others = self.at(at).map(|node| {
            let publishes = self.publishes(node, at, port).is_some();
            (node, PROCESS, Path::Docker, publishes)
        });
        let candidates: Vec<_> = recorded.chain(others).collect();
        let is_known = |known: &&EndpointNode| known.address == at && known.port == port;
        let chosen = || {
            let listener = listener_for(consumer, &self.listeners)?;
            (port == REVERB_PORT && listener.address == at).then_some(&listener.node)
        };
        let known = known.iter().find(is_known).map(|known| &known.node);
        if let Some(name) = known.or_else(chosen) {
            let node = self.node(name)?;
            let there = candidates.iter().find(|(at, ..)| at.name == node.name);
            let (service, path) = there.map_or((PROCESS, Path::Docker), |c| (c.1, c.2));
            return Some((node, service, path));
        }
        let near = candidates
            .into_iter()
            .filter_map(|(node, service, path, answers)| {
                let distance = self.distance(consumer, node, at)?;
                Some(((distance, !answers), (node, service, path)))
            });
        near.min_by_key(|(rank, _)| *rank).map(|(_, found)| found)
    }

    /// The addresses that have to get through `opening`: its consumer's, or, when it is for everyone on WireGuard, those of
    /// the Hub and of every node with an agent. Empty for everyone in another zone.
    ///
    /// # Errors
    ///
    /// The consumer has no address in the zone, so no table can admit it.
    pub(super) fn sources(&self, opening: &Opening) -> Result<Vec<IpAddr>, String> {
        let zone = opening.zone;
        if let Some(consumer) = &opening.consumer {
            let found = self.node(consumer).and_then(|node| address(node, zone));
            return found
                .map(|ip| vec![ip])
                .ok_or_else(|| format!("node {consumer} has no address on {}", zone.as_str()));
        }
        if !super::admission::named(zone) {
            return Ok(Vec::new());
        }
        let everyone = self.nodes.iter().filter(|node| {
            (node.agent || self.hub.as_ref() == Some(&node.name))
                && node.name != opening.node
                && !self.removing.contains(&node.name)
        });
        Ok(everyone.filter_map(|node| address(node, zone)).collect())
    }

    /// The address of the node of `opening` in its zone.
    pub(super) fn own_address(&self, opening: &Opening) -> Option<IpAddr> {
        address(self.node(&opening.node)?, opening.zone)
    }

    /// What the consumers of database server `server` need once it answers on `destination`, at `address` for those that
    /// attach it over WireGuard.
    #[must_use]
    pub fn moved_server(&self, server: i64, destination: &str, address: &str) -> Vec<Opening> {
        let port = self.servers.iter().find(|s| s.id == server).map(|s| s.port);
        let (Some(node), Some(port)) = (self.node(destination), port) else {
            return Vec::new();
        };
        let uses = self
            .database_uses
            .iter()
            .filter(|used| used.server == server && used.consumer != destination);
        uses.map(|used| Opening {
            node: destination.to_owned(),
            consumer: Some(used.consumer.clone()),
            service: DATABASE.into(),
            zone: match used.network {
                Network::Lan => Zone::ClusterLan,
                Network::Wireguard => Self::zone(node, address),
            },
            port,
            protocol: Protocol::Tcp,
            path: Path::Docker,
            at: match used.network {
                Network::Lan => None,
                Network::Wireguard => address.parse().ok(),
            },
        })
        .collect()
    }

    /// Whether a record already gives `opening`, whatever a running Operation holds: it stays after that one ended.
    #[must_use]
    pub fn opens(&self, opening: &Opening) -> bool {
        let Some(node) = self.node(&opening.node) else {
            return false;
        };
        RECORDED
            .into_iter()
            .flat_map(|kind| kind(self, node))
            .any(|(open, _)| {
                open.is_port_of(opening)
                    && (open.consumer.is_none() || open.consumer == opening.consumer)
            })
    }

    /// The openings with which the node of a Route reaches `upstream`: the port of a Process on another node.
    #[must_use]
    pub fn upstream(&self, route_node: &str, upstream: &str) -> Vec<Opening> {
        self.proxied(route_node, upstream)
            .map(|(opening, _)| opening)
            .into_iter()
            .collect()
    }

    /// The way to an `upstream` on another node whose port no Process publishes. No record gives it, so nothing opens it for
    /// the Route: another exposure or an operator's rule has to be there.
    pub(super) fn unrecorded_upstream(&self, route_node: &str, upstream: &str) -> Option<Opening> {
        let (opening, process) = self.reached(route_node, upstream)?;
        process.is_none().then_some(opening)
    }

    fn proxied<'a>(&'a self, route_node: &str, upstream: &str) -> Option<(Opening, &'a str)> {
        let (opening, process) = self.reached(route_node, upstream)?;
        Some((opening, process?))
    }

    /// The connection from the node of a Route to an `upstream` at the address of a node, and the Process that publishes
    /// its port.
    fn reached<'a>(
        &'a self,
        route_node: &str,
        upstream: &str,
    ) -> Option<(Opening, Option<&'a str>)> {
        let url: url::Url = upstream.parse().ok()?;
        let host: Ipv4Addr = url.host_str()?.parse().ok()?;
        // The proxy's own host, whatever a record calls its address.
        if host.is_loopback() {
            return None;
        }
        let port = url.port_or_known_default()?;
        let at = host.to_string();
        let mut near: Vec<(Distance, &Node)> = self
            .at(&at)
            .filter_map(|node| Some((self.distance(route_node, node, &at)?, node)))
            .collect();
        let nearest = near.iter().map(|(distance, _)| *distance).min()?;
        near.retain(|(distance, _)| *distance == nearest);
        let publisher = || {
            near.iter()
                .find_map(|(_, node)| Some((*node, Some(self.publishes(node, &at, port)?))))
        };
        // Without a LAN in common, or with several nodes at the address, only a Process says that it is one of them.
        let (node, published) = match near[..] {
            [(distance, node)] if distance != Distance::Unknown => {
                (node, self.publishes(node, &at, port))
            }
            _ => publisher()?,
        };
        let opening = Opening {
            node: node.name.clone(),
            consumer: Some(route_node.to_owned()),
            service: PROCESS.into(),
            zone: Self::zone(node, &at),
            port,
            protocol: Protocol::Tcp,
            path: match published {
                Some(_) => Path::Docker,
                None => Path::Host,
            },
            at: Some(host.into()),
        };
        Some((
            opening,
            published.map(|published| published.process.as_str()),
        ))
    }

    /// The fleet's Mailpit for `sender`, whose containers are about to send their mail there. None while no node runs it.
    #[must_use]
    pub fn mail_opening(&self, sender: &str) -> Option<Opening> {
        let role = crate::development_mail::ROLE;
        let holder = self.nodes.iter().find(|node| self.holds(node, role))?;
        (holder.name != sender).then(|| mail(&holder.name, sender))
    }

    /// The transport ports of the broker, from everyone on WireGuard.
    pub fn broker_openings(&self, node: &str) -> Vec<Opening> {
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
    pub fn bus_openings(node: &str) -> Vec<Opening> {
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
    /// The same private /24, and at least one of them is in no Cluster.
    SameLan,
    /// At least one of them is in no Cluster, and no record shows a LAN they share.
    Unknown,
}

/// The node behind an endpoint of an Instance's access.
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
    Reason::Record { name: name.into() }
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

/// The ports of the node's own Caddy: HTTP, and HTTPS over TCP and, for HTTP/3, over UDP. An ingress node keeps the public
/// ones too.
fn web_ports(records: &Records, node: &Node) -> BTreeSet<(u16, Protocol)> {
    let settings = &node.settings;
    let http = settings.caddy_http_port.unwrap_or(DEFAULT_CADDY_HTTP_PORT);
    let https = settings
        .caddy_https_port
        .unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
    let mut pairs = vec![(http, https)];
    if records.holds(node, "ingress") {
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

/// The node's own Caddy from everywhere, for a public Route that it is about to serve.
pub(super) fn public_web(records: &Records, node: &Node) -> Vec<Opening> {
    web_ports(records, node)
        .into_iter()
        .map(|(port, protocol)| everyone(&node.name, WEB, Zone::Wan, port, protocol))
        .collect()
}

/// Who visits the node's Caddy over the LAN: the Routers of its Cluster, a retiring one and that of a Cluster it is leaving
/// included, and the ingress nodes that share its LAN.
fn web_peers(records: &Records, node: &Node) -> Vec<(String, Reason)> {
    let mut out = Vec::new();
    for cluster in &records.clusters {
        let member = cluster.nodes.contains(&node.name);
        let departing = records
            .departing
            .iter()
            .any(|(name, id)| *name == node.name && *id == cluster.id);
        if member || departing {
            let routers = cluster.router.iter().chain(&cluster.retiring_router);
            let reason = record(format!("cluster {}", cluster.name));
            out.extend(routers.map(|router| (router.clone(), reason.clone())));
        }
    }
    for ingress in &records.nodes {
        let shares = || {
            let [a, b] =
                [ingress, node].map(|n| (records.cluster_of(&n.name), n.lan_ip.as_deref()));
            crate::lan::peer_host(a.0, a.1, b.0, b.1, None).is_some()
        };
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

/// The broker, on the node with its role or on the Hub's own host while it runs there, and the message bus.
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
    if records.holds(node, BUS_ROLE) {
        open(Records::bus_openings(&node.name), BUS_ROLE);
    }
    out
}

/// The database servers of the node, for the nodes whose Instances attach one, on the network they attach it over.
fn databases(records: &Records, node: &Node) -> Vec<Entry> {
    let mut out = Vec::new();
    for server in records.servers.iter().filter(|s| s.node == node.name) {
        for used in records
            .database_uses
            .iter()
            .filter(|u| u.server == server.id)
        {
            let address = match used.network {
                Network::Wireguard => &server.address,
                Network::Lan => &server.lan_address,
            };
            let Some(address) = address else { continue };
            let opening = Opening {
                node: node.name.clone(),
                consumer: Some(used.consumer.clone()),
                service: DATABASE.into(),
                zone: Records::zone(node, address),
                port: server.port,
                protocol: Protocol::Tcp,
                path: Path::Docker,
                at: None,
            };
            out.push((opening, record(format!("database server {}", server.slug))));
        }
    }
    out
}

/// The published ports of the node's own Processes, for the nodes whose Instances attach one and for those whose Routes
/// proxy to one.
fn processes(records: &Records, node: &Node) -> Vec<Entry> {
    let mut out = Vec::new();
    for used in records.service_uses.iter().filter(|u| u.node == node.name) {
        let opening = Opening {
            node: node.name.clone(),
            consumer: Some(used.consumer.clone()),
            service: PROCESS.into(),
            zone: Records::zone(node, &used.address),
            port: used.port,
            protocol: Protocol::Tcp,
            path: Path::Docker,
            at: None,
        };
        out.push((opening, record(format!("process {}", used.process))));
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

/// Reverb's private listener: for the nodes whose Instances attach a websocket app and pick this one, and for those whose
/// Instances were given it, as long as it may run. No Instance picks a listener whose role is being removed or failed to go.
fn reverb(records: &Records, node: &Node) -> Vec<Entry> {
    let uses = records.reverb_uses.iter().filter_map(|(consumer, bound)| {
        let picked = listener_for(consumer, &records.listeners)
            .filter(|listener| listener.node == node.name)
            .map(|listener| listener.address.as_str());
        let address = picked.or_else(|| {
            let bound = bound.as_ref() == Some(&node.name) && records.holds(node, "websocket");
            let of = |listener: &&NodeRecord| listener.node == node.name;
            let recorded = records.every_listener.iter().find(of);
            // A failed removal drops that record. The listener is at the node's host address (`configure_listener`).
            bound.then(|| recorded.map_or(node.host.as_str(), |listener| listener.address.as_str()))
        })?;
        let opening = Opening {
            consumer: Some(consumer.clone()),
            ..everyone(
                &node.name,
                REVERB,
                Records::zone(node, address),
                REVERB_PORT,
                Protocol::Tcp,
            )
        };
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

/// What the enabled extensions declare.
fn extensions(records: &Records, node: &Node) -> Vec<Entry> {
    records
        .extensions
        .iter()
        .filter(|(_, declared)| declared.node == node.name)
        .flat_map(|(slug, declared)| {
            let reason = record(format!("extension {slug}"));
            records
                .extension_openings(declared)
                .into_iter()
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
        declared
            .consumers
            .iter()
            .chain(hub)
            .map(|consumer| Opening {
                consumer: Some(consumer.clone()),
                path: self.path(&declared.node, declared.port),
                ..everyone(
                    &declared.node,
                    declared.service,
                    Zone::Wireguard,
                    declared.port,
                    Protocol::Tcp,
                )
            })
            .collect()
    }
}

/// The paths that running Operations and unfinished environments hold on the node.
fn held(records: &Records, node: &Node) -> Vec<Entry> {
    let held = records.held.iter().filter(|h| h.opening.node == node.name);
    held.map(|h| {
        let reason = match h.unfinished {
            Some(instance_id) => Reason::UnfinishedAttachment {
                operation_id: h.operation,
                instance_id,
            },
            None => Reason::Operation {
                operation_id: h.operation,
            },
        };
        (h.opening.clone(), reason)
    })
    .collect()
}

/// Asks every enabled extension what its services use.
async fn declared(
    state: &AppState,
    nodes: &[Node],
) -> Result<Vec<(&'static str, orbit_extension::NodeExposure)>, JobError> {
    let enabled = db::extensions::enabled().await.map_err(db_err)?;
    if enabled.is_empty() {
        return Ok(Vec::new());
    }
    let facts = crate::extension_host::node_facts(state, nodes.to_vec())
        .await
        .map_err(|e| JobError::coded(e.code, e.message))?;
    let registry = crate::extensions::registry();
    let mut out = Vec::new();
    for extension in enabled.iter().filter_map(|slug| registry.find(slug)) {
        let declared = extension.node_exposures(&facts).await.map_err(|e| {
            JobError::coded(
                e.code,
                format_args!(
                    "{} did not say what it uses: {}",
                    extension.slug(),
                    e.message
                ),
            )
        })?;
        out.extend(declared.into_iter().map(|d| (extension.slug(), d)));
    }
    Ok(out)
}

/// Derives every node again, now and then, and brings each one whose content changed to a new revision.
pub async fn supervise(state: AppState) {
    loop {
        tokio::time::sleep(INTERVAL).await;
        refresh(&state, None).await;
    }
}

/// Derives the nodes, all or those in `only`, and delivers to each one whose content differs from what the Hub numbered
/// last, and again to each one that did not take that. A node that is away gets it with its next report.
pub async fn refresh(state: &AppState, only: Option<&[String]>) {
    let records = match Records::load(state, None).await {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(code = error.code(), %error, "could not derive the nodes' firewall exposures");
            return;
        }
    };
    let changed = records.nodes.iter().filter(|node| {
        only.is_none_or(|only| only.contains(&node.name))
            && state.presence.is_online(&node.name)
            && super::snapshot::takes(state, node)
            && state
                .node_states
                .known_roles(&node.name)
                .supports(FIREWALL_STRICT_CAPABILITY)
            && !records.removing.contains(&node.name)
            && (super::snapshot::outdated(node, &records)
                || super::snapshot::outstanding(state, node))
    });
    let sent = changed.map(|node| async {
        if let Err(error) = super::snapshot::deliver(state, &node.name).await {
            tracing::warn!(node = %node.name, code = error.code(), %error, "the node's changed firewall waits for its next report");
        }
    });
    futures::future::join_all(sent).await;
}

/// [`refresh`] of `nodes` once the running transaction committed.
pub(crate) async fn refresh_after_commit(nodes: Vec<String>) -> db::Result<()> {
    if nodes.is_empty() {
        return Ok(());
    }
    laravel::db::after_commit(move || async move {
        // Without a running Hub (a restore or a migration) the first derivation after its start does it.
        if let Ok(state) = laravel::container::resolve::<AppState>().await {
            laravel::task::spawn(async move { refresh(&state, Some(&nodes)).await });
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
#[path = "exposures_tests.rs"]
mod tests;
