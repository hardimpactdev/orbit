//! The Hub's side of the bulk lane (`crates/bulk`): it signs the tickets, certifies the nodes, and serves and takes the
//! artifacts of its own store ([`crate::objects::artifacts`]). Artifacts between two nodes never pass through it. It also gives each node
//! the Hub's public key to pin ([`db::hub_key`]), which each end checks a ticket with.
//!
//! [`carrier`] chooses between the lane and the NATS object buckets ([`crate::objects`]) for each transfer, from what every
//! node that takes part last reported:
//!
//! - each one has the lane and pinned this Hub's key: the bulk lane.
//! - none pinned another key, and one has no lane or pinned no key yet: NATS. A node that was just upgraded is there until
//!   its next converge.
//! - one pinned another key: neither. The node trusts another Hub, which NATS would hide.
//!
//! A Hub without an address for its lane serves no ready node from its own store: it says so ([`NO_ENDPOINT`]) and never
//! uses NATS in the lane's place.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_bulk::identity::{Identity, NodeKey, Principal};
pub use orbit_bulk::ticket::Kind;
use orbit_bulk::ticket::{Mode, Ticket};
use orbit_bulk::{Error, HUB_PORT, code, lane};
use orbit_proto::action;
pub use orbit_proto::bulk::Carrier;
use orbit_proto::bulk::{
    Direction, Fetch, HUB_KEY_PARAM, Offer, PEER_PATH, Release, Reply, Request, SignedTicket,
    UNAVAILABLE,
};
use orbit_proto::firewall::BULK_PEER_PORT;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::node_id::NodeId;
use crate::objects::Place;
use crate::operations::{self, JobError, db_err, load_step, record_step, send_step};
use crate::{AppState, db, lan, pki};

/// How long a ticket opens new connections: the longest order that uses one, its redelivery included. A connection that
/// is open when its ticket ends goes on.
const TICKET_LIFETIME: TimeDelta = TimeDelta::hours(3);
/// How long a node's certificate lasts. Its agent asks for a new one well before.
const NODE_CERTIFICATE: TimeDelta = TimeDelta::hours(24);
/// How long the Hub's certificate lasts, and how long the Hub uses it. A replaced Fleet Root CA ends it at once
/// ([`HubIdentity`]).
const SERVICE_CERTIFICATE: TimeDelta = TimeDelta::days(30);
const SERVICE_IDENTITY_AGE: TimeDelta = TimeDelta::days(1);
/// How long the Hub waits before it opens its listener again.
const REOPEN: Duration = Duration::from_secs(60);

/// Where the bulk lane listens and what tickets tell nodes to dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `ORBIT_BULK_LISTEN`: where the Hub serves its store; the serving address by default, or every one when
    /// `ORBIT_BULK_ENDPOINT` names another. Every connection proves itself with a certificate.
    pub listen: SocketAddr,
    /// `ORBIT_BULK_ENDPOINT`: where nodes reach it; the serving address and the listen port by default. Without either
    /// the Hub signs no ticket for its store and opens no listener.
    pub endpoint: Option<SocketAddr>,
}

impl Settings {
    /// # Errors
    /// Names the variable that holds no address.
    pub fn from_env(serving: Option<IpAddr>) -> anyhow::Result<Self> {
        Self::from_vars(|name| std::env::var(name).ok(), serving)
    }

    fn from_vars(
        var: impl Fn(&str) -> Option<String>,
        serving: Option<IpAddr>,
    ) -> anyhow::Result<Self> {
        let var = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let address = |name: &str, text: &str| -> anyhow::Result<SocketAddr> {
            text.trim()
                .parse()
                .with_context(|| format!("{name} must hold <ip>:<port>"))
        };
        let elsewhere = var("ORBIT_BULK_ENDPOINT")
            .map(|text| address("ORBIT_BULK_ENDPOINT", &text))
            .transpose()?;
        let listen = match var("ORBIT_BULK_LISTEN") {
            Some(text) => address("ORBIT_BULK_LISTEN", &text)?,
            None => {
                let own = serving.filter(|_| elsewhere.is_none());
                SocketAddr::new(own.unwrap_or(Ipv4Addr::UNSPECIFIED.into()), HUB_PORT)
            }
        };
        let endpoint = elsewhere.or(serving.map(|ip| SocketAddr::new(ip, listen.port())));
        Ok(Self { listen, endpoint })
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl Default for Settings {
    fn default() -> Self {
        Self::from_vars(|_| None, Some(Ipv4Addr::LOCALHOST.into())).expect("the defaults are valid")
    }
}

/// The refusal of a node that pinned another Hub key than this Hub signs with.
pub const PIN_MISMATCH: &str = "bulk.hub_key_mismatch";

/// The refusal of a transfer with the Hub's own store while no address of the Hub is configured for the lane.
pub const NO_ENDPOINT: &str = "bulk.hub_endpoint_missing";

/// The refusal of a transfer whose source has no private address for the destination.
pub const NO_PATH: &str = "bulk.no_path";

/// The code that `text` starts with, `<code>` or `<code>: `, when it says that an end refused the Hub's ticket.
#[must_use]
pub fn ticket_refusal(text: &str) -> Option<&'static str> {
    let code = text.split_once(": ").map_or(text, |(code, _)| code);
    code::TICKET_REFUSALS
        .iter()
        .copied()
        .find(|refusal| *refusal == code)
}

/// What moves an artifact between `nodes`, or between the one of them and the Hub (see the module's rule).
///
/// # Errors
/// [`PIN_MISMATCH`] when any of `nodes` pinned another Hub key, whatever the others report. Nothing may move then.
pub async fn carrier(state: &AppState, nodes: &[&str]) -> Result<Carrier, JobError> {
    let key = db::hub_key::public_key().await.map_err(db_err)?;
    let mut ready = true;
    for node in nodes {
        let agent = state.presence.last_agent(node);
        match agent.and_then(|agent| agent.hub_public_key) {
            Some(pinned) if pinned != key => {
                return Err(JobError::coded(
                    PIN_MISMATCH,
                    format_args!(
                        "node {node} pinned another Hub's public key, so nothing moves to or from it; enroll it with this Hub again"
                    ),
                ));
            }
            Some(_) => {
                let known = state.node_states.known_roles(node);
                ready &= known.supports(orbit_proto::BULK_LANE_CAPABILITY);
            }
            None => ready = false,
        }
    }
    Ok(if ready { Carrier::Bulk } else { Carrier::Nats })
}

/// [`carrier`] for an artifact between node `node` and the Hub's own store.
///
/// # Errors
/// As [`carrier`], or [`NO_ENDPOINT`] when the node is ready and this Hub has no address for its lane.
pub async fn hub_carrier(state: &AppState, node: &str) -> Result<Carrier, JobError> {
    let chosen = carrier(state, &[node]).await?;
    if chosen == Carrier::Bulk && state.bulk.endpoint.is_none() {
        return Err(JobError::coded(
            NO_ENDPOINT,
            "the Hub has no address for its bulk lane; set ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS, or ORBIT_BULK_ENDPOINT",
        ));
    }
    Ok(chosen)
}

/// Recorded before the source is asked to stage an export for the lane, so a rollback drops it whatever it answered.
const STEP_EXPORT_ASKED: &str = "forward.bulk_export";
/// Recorded before the destination is asked to fetch the artifact, so a rollback drops what it received.
const STEP_FETCH_STARTED: &str = "forward.fetch_started";
/// The destination holds the artifact and the source dropped it.
const STEP_FETCHED: &str = "forward.fetched";
const STEP_RELEASED: &str = "rollback.release";
/// The name of the lane's own orders in their ids. One Operation, or step scope, moves one artifact.
const ORDER: &str = "bulk";

/// How the source of a transfer is asked for its export ([`peer_carrier`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ask {
    pub carrier: Carrier,
    /// The destination has an address to read from the source at. Only asked without one when the export may be under way.
    path: bool,
}

impl Ask {
    /// Names the bulk lane in the export's `params`. An export over NATS names its bucket instead.
    pub fn name_lane(self, params: &mut Value) {
        params[Carrier::PARAM] = json!(self.carrier);
        if !self.path {
            params[PEER_PATH] = json!(false);
        }
    }
}

/// How the source `source` is asked for its export to `dest`, in the current Operation. `receipt` is the source's
/// recorded answer, when it gave one. `under_way` says that a Hub that stopped may have sent the order already: only the
/// caller's own steps can rule that out.
///
/// This is what the Hub asks for. What carries the transfer is what the source answers ([`exported_over`]): an order keeps
/// its id over a Hub restart, so the answer may be to one that an earlier Hub release sent, for NATS.
///
/// # Errors
/// [`PIN_MISMATCH`], also when the export is there, or [`NO_PATH`] when the source has no private address for the
/// destination: both before anything stops for the transfer. An export that may be under way over NATS needs no such
/// address, so the source itself refuses that one if it never began ([`PEER_PATH`]).
pub async fn peer_carrier(
    state: &AppState,
    source: &str,
    dest: &str,
    receipt: Option<&Value>,
    under_way: bool,
) -> Result<Ask, JobError> {
    let carrier = carrier(state, &[source, dest]).await?;
    let ask = |carrier| Ask {
        carrier,
        path: true,
    };
    if let Some(receipt) = receipt {
        return Ok(ask(exported_over(receipt)));
    }
    if carrier == Carrier::Nats {
        return Ok(ask(carrier));
    }
    let path = match reachable(source, dest).await {
        Ok(_) => true,
        Err(error) if under_way && error.code() == NO_PATH => false,
        Err(error) => return Err(error),
    };
    record_step(STEP_EXPORT_ASKED, &json!({})).await?;
    Ok(Ask { carrier, path })
}

/// What carries the export that `receipt` answers: the lane only when the source says that it staged it there.
#[must_use]
pub fn exported_over(receipt: &Value) -> Carrier {
    serde_json::from_value(receipt[Carrier::PARAM].clone()).unwrap_or_default()
}

/// What a ticket allows, apart from its id and lifetime.
struct Grant<'a> {
    artifact: &'a str,
    kind: Kind,
    mode: Mode,
    write_once: bool,
    source: Principal,
    dest: Principal,
    sha256: Option<String>,
    max_bytes: u64,
    peer_endpoints: Vec<SocketAddr>,
}

async fn sign(grant: Grant<'_>) -> Result<String, Error> {
    let most = grant.kind.max_bytes();
    if grant.max_bytes > most {
        return Err(Error::refused(
            code::TOO_LARGE,
            format_args!(
                "the artifact holds {} bytes, not 1 to {most}",
                grant.max_bytes
            ),
        ));
    }
    let key = db::hub_key::signing_key()
        .await
        .map_err(|e| Error::Local(db_err(e)))?;
    let now = Utc::now().timestamp();
    let ticket = Ticket {
        v: Ticket::version(),
        ticket_id: uuid::Uuid::new_v4().simple().to_string(),
        artifact_id: grant.artifact.to_owned(),
        kind: grant.kind,
        mode: grant.mode,
        write_once: grant.write_once,
        source: grant.source,
        dest: grant.dest,
        sha256: grant.sha256,
        max_bytes: grant.max_bytes,
        issued_at: now,
        expires_at: now + TICKET_LIFETIME.num_seconds(),
        peer_endpoints: grant.peer_endpoints,
    };
    Ok(ticket.sign(&key))
}

/// An artifact one node staged for another.
#[derive(Debug, Clone, Copy)]
pub struct PeerArtifact<'a> {
    pub kind: Kind,
    pub name: &'a str,
    pub sha256: &'a str,
    pub bytes: u64,
    pub source: &'a str,
    pub dest: &'a str,
}

/// A node with its Cluster.
#[derive(Clone, Copy)]
struct End<'a> {
    node: &'a db::Node,
    cluster: Option<i64>,
}

/// The addresses at which `from` may reach `to`, best first: `to`'s private LAN address when both are on one LAN, then
/// its WireGuard address ([`lan::peer_host`]), or its private host address when it has none.
fn between(from: End<'_>, to: End<'_>) -> Vec<Ipv4Addr> {
    let (from_lan, to_lan) = (from.node.lan_ip.as_deref(), to.node.lan_ip.as_deref());
    let to_wireguard = to.node.wireguard_ip.as_deref();
    let mut found = Vec::new();
    for (to_lan, to_wireguard) in [(to_lan, None), (None, to_wireguard)] {
        if let Some(peer) = lan::peer_host(from.cluster, from_lan, to.cluster, to_lan, to_wireguard)
            && let IpAddr::V4(ip) = peer.ip
            && !found.contains(&ip)
        {
            found.push(ip);
        }
    }
    if to_wireguard.is_none()
        && let Ok(host) = crate::api::private_address(to.node)
        && !found.contains(&host)
    {
        found.push(host);
    }
    found
}

/// [`between`] two nodes by name.
async fn addresses(from: &str, to: &str) -> Result<Vec<Ipv4Addr>, String> {
    let end = async |name: &str| {
        let node = db::get_node(name)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("node {name} was removed"))?;
        let cluster = db::clusters::membership(name)
            .await
            .map_err(db_err)?
            .and_then(|m| m.cluster_id);
        Ok::<_, String>((node, cluster))
    };
    let ((from, from_cluster), (to, to_cluster)) = (end(from).await?, end(to).await?);
    let end = |node, cluster| End { node, cluster };
    Ok(between(end(&from, from_cluster), end(&to, to_cluster)))
}

/// Every address of `node` that a ticket can name to one of the other `nodes`: where it listens for them, and what its
/// grants open.
pub(crate) fn peer_addresses(
    node: &str,
    nodes: &[db::Node],
    clusters: &[db::clusters::Cluster],
) -> BTreeSet<Ipv4Addr> {
    let end = |node| End {
        node,
        cluster: clusters
            .iter()
            .find(|cluster| cluster.nodes.contains(&node.name))
            .map(|cluster| cluster.id),
    };
    let Some(to) = nodes.iter().find(|other| other.name == node) else {
        return BTreeSet::new();
    };
    nodes
        .iter()
        .filter(|from| from.name != node)
        .flat_map(|from| between(end(from), end(to)))
        .collect()
}

/// The addresses at which `dest` reads from `source`.
async fn reachable(source: &str, dest: &str) -> Result<Vec<Ipv4Addr>, JobError> {
    let found = addresses(dest, source).await?;
    if found.is_empty() {
        return Err(JobError::coded(
            NO_PATH,
            format_args!("node {source} has no private address for node {dest}"),
        ));
    }
    Ok(found)
}

/// Who the certificate of `node` for the lane names. The node gets it over the transport that reaches it: on the message bus as
/// its identity, and on NATS as its token there.
async fn principal(state: &AppState, node: &str) -> Result<Principal, JobError> {
    Ok(Principal::Node(
        if state.presence.transport(node) == Some(crate::presence::Transport::Bus) {
            db::node_ids::require(node)
                .await
                .map_err(db_err)?
                .to_string()
        } else {
            crate::node_wire::token(node).await?
        },
    ))
}

/// Signs the ticket for a staged artifact between two nodes. The offer goes to the source; its `ticket` also goes into the
/// destination's order. `family` names the errors, such as `instance.transfer`.
///
/// # Errors
/// `<family>_too_large` when the source reports more than an artifact of its kind holds, or `bulk.no_path` when the
/// source has no private address for the destination.
pub async fn peer_offer(
    state: &AppState,
    artifact: PeerArtifact<'_>,
    family: &str,
) -> Result<Offer, JobError> {
    let port = state
        .firewall_ports
        .transport()
        .bulk
        .unwrap_or(BULK_PEER_PORT);
    let peer_endpoints: Vec<SocketAddr> = reachable(artifact.source, artifact.dest)
        .await?
        .into_iter()
        .map(|ip| SocketAddr::new(ip.into(), port.get()))
        .collect();
    let from = addresses(artifact.source, artifact.dest).await?;
    let source = principal(state, artifact.source).await?;
    let dest = principal(state, artifact.dest).await?;
    let ticket = sign(Grant {
        artifact: artifact.name,
        kind: artifact.kind,
        mode: Mode::PeerPull,
        write_once: false,
        source,
        dest,
        sha256: Some(artifact.sha256.to_owned()),
        max_bytes: artifact.bytes,
        peer_endpoints,
    })
    .await
    .map_err(|error| match error.code() {
        Some(code::TOO_LARGE) => JobError::coded(format!("{family}_too_large"), error),
        _ => error.to_string().into(),
    })?;
    Ok(Offer {
        ticket: SignedTicket(ticket),
        from,
    })
}

/// Moves a staged artifact to its destination, as steps of the current Operation: the source offers it (`bulk.offer`),
/// the destination fetches it (`bulk.fetch`), and then the source drops its copy, so the two nodes hold it twice only
/// while it moves. Answers the ticket for the order that uses the artifact. It is a new one each time and is recorded
/// nowhere: any valid ticket opens what the source offers. `family` names the errors, such as `instance.transfer`.
///
/// # Errors
/// As [`peer_offer`], `<family>_archive_mismatch` when the source holds or sent something else, `<family>_send_failed`
/// when the source refused the offer, `<family>_receive_failed` when the lane did not carry the artifact, or an order's
/// own failure.
pub async fn deliver(
    state: &AppState,
    artifact: PeerArtifact<'_>,
    family: &str,
) -> Result<SignedTicket, JobError> {
    let offer = peer_offer(state, artifact, family).await?;
    let ticket = offer.ticket.clone();
    if load_step(STEP_FETCHED).await?.is_some() {
        return Ok(ticket);
    }
    let failed = |end: &'static str| {
        move |error: JobError| {
            let what = match error.code() {
                code::DIGEST_MISMATCH | code::WRONG_ARTIFACT => "archive_mismatch",
                code if code.starts_with("bulk.") => end,
                _ => return error,
            };
            JobError::coded(format!("{family}_{what}"), error)
        }
    };
    send_step(
        state,
        artifact.source,
        action::BULK_OFFER,
        ORDER,
        json!(offer),
    )
    .await
    .map_err(failed("send_failed"))?;
    record_step(STEP_FETCH_STARTED, &json!({})).await?;
    let fetch = Fetch {
        ticket: ticket.clone(),
        sha256: artifact.sha256.to_owned(),
        bytes: artifact.bytes,
    };
    send_step(
        state,
        artifact.dest,
        action::BULK_FETCH,
        ORDER,
        json!(fetch),
    )
    .await
    .map_err(failed("receive_failed"))?;
    release(state, artifact.source, artifact.name, ORDER).await;
    record_step(STEP_FETCHED, &json!({})).await?;
    Ok(ticket)
}

/// Drops artifact `name` of the current Operation's transfer, which is rolled back, wherever it is: from both nodes, whole
/// or not, or from their buckets. `receipt` is the source's recorded answer to the export. Without one the export may
/// have gone either way, or nowhere, so each place is looked at and none is made.
///
/// # Errors
/// The step cannot be read or recorded. A node that does not answer is only logged.
pub async fn withdraw(
    state: &AppState,
    source: &str,
    dest: &str,
    name: &str,
    receipt: Option<&Value>,
) -> Result<(), JobError> {
    let copies = [Place::In(dest), Place::Out(source)];
    match receipt.map(exported_over) {
        Some(Carrier::Nats) => {
            for place in copies {
                crate::objects::delete(state, place, name).await;
            }
            return Ok(());
        }
        None => {
            for place in copies {
                crate::objects::delete_present(state, place, name).await;
            }
            if load_step(STEP_EXPORT_ASKED).await?.is_none() {
                return Ok(());
            }
        }
        Some(Carrier::Bulk) => {}
    }
    if load_step(STEP_RELEASED).await?.is_some() {
        return Ok(());
    }
    // An order id names no node, so each node's release is a step of its own.
    if load_step(STEP_FETCH_STARTED).await?.is_some() {
        release(state, dest, name, "rollback-destination").await;
    }
    release(state, source, name, "rollback-source").await;
    Ok(record_step(STEP_RELEASED, &json!({})).await?)
}

/// Has `node` drop what it staged or received as `name`, as the current Operation's step `step`. A node that does not
/// answer keeps it until its ticket or age ends it: the transfer needs it no more either way.
async fn release(state: &AppState, node: &str, name: &str, step: &str) {
    let release = Release {
        artifact: name.to_owned(),
    };
    let sent = send_step(state, node, action::BULK_RELEASE, step, json!(release));
    if let Err(error) = operations::cancel::settling(sent).await {
        tracing::warn!(node, artifact = name, %error, "a bulk artifact stays until it expires");
    }
}

fn unavailable() -> Reply {
    Reply::Refused {
        code: UNAVAILABLE.into(),
        message: "the Hub could not answer".into(),
    }
}

/// The answer to a bulk request that cannot be read.
pub(crate) fn malformed() -> Reply {
    Reply::Refused {
        code: "bulk.request_invalid".into(),
        message: "not a bulk request".into(),
    }
}

/// Tells the artifact store that the node `id` has `name` on NATS. Answers whether its tickets may name it so: not any more while it
/// gives the name up. The node does not move meanwhile, and its move ends this first ([`crate::node_wire`]).
async fn know_name(state: &AppState, name: &str, id: NodeId) -> db::Result<bool> {
    let _held = state.wires.admission(id).await;
    let Some(wire) = db::node_wire::of_id(id).await? else {
        return Ok(false);
    };
    if wire.legacy.as_deref() != Some(name) {
        return Ok(false);
    }
    let open = wire.token().is_some();
    state.artifacts.know_name(name, &id.to_string(), open);
    Ok(open)
}

/// Tells the artifact store of every node that has a name on NATS, before anything looks for an artifact: a Hub from before the
/// identities kept them under those names, and its tickets name the nodes so.
///
/// # Errors
/// The records cannot be read.
pub async fn know_names(state: &AppState) -> db::Result<()> {
    for wire in db::node_wire::all().await?.into_values() {
        if let Some(name) = &wire.legacy {
            know_name(state, name, wire.id).await?;
        }
    }
    Ok(())
}

/// Answers the node `id`, which proved to be `node`: its identity, or the name it still has on NATS. Its certificate and tickets say
/// that. A relay without the Hub's state answers that the lane is unavailable.
pub(crate) async fn answer(
    state: Option<&AppState>,
    node: &str,
    id: &str,
    request: Request,
) -> Reply {
    let Some(state) = state else {
        return unavailable();
    };
    let answered = async {
        match request {
            Request::Certify { public_key } => {
                let me = Principal::Node(node.to_owned());
                let failed = |e: pki::Error| Error::Local(e.to_string());
                // A node needs the root now, so a Hub without one makes it here.
                let root = pki::root().await.map_err(failed)?;
                let now = Utc::now();
                let certificate = pki::issue_bulk(&root, &me, &public_key, NODE_CERTIFICATE, now)
                    .map_err(failed)?;
                Ok(Reply::Certificate {
                    certificate,
                    root: root.certificate,
                })
            }
            Request::Ticket {
                artifact,
                direction,
            } => hub_ticket(state, node, id, &artifact, direction)
                .await
                .map(|ticket| Reply::Ticket {
                    ticket: SignedTicket(ticket),
                }),
        }
    };
    answered.await.unwrap_or_else(|error: Error| {
        tracing::warn!(node, %error, "refused a bulk request");
        match error {
            Error::Refused { code, message } => Reply::Refused { code, message },
            _ => unavailable(),
        }
    })
}

/// The ticket with which the node `id`, as `node`, moves an artifact that the store keeps for it or expects from it, and nothing
/// else.
async fn hub_ticket(
    state: &AppState,
    node: &str,
    id: &str,
    artifact: &str,
    direction: Direction,
) -> Result<String, Error> {
    if node != id {
        let failed = |why: &dyn std::fmt::Display| Error::Local(why.to_string());
        let id = id.parse().map_err(|error| failed(&error))?;
        if !know_name(state, node, id)
            .await
            .map_err(|error| failed(&error))?
        {
            return Err(failed(&"the node has another name on NATS, or none"));
        }
    }
    let endpoint = state.bulk.endpoint.ok_or_else(|| {
        Error::Local("no ORBIT_BULK_ENDPOINT or ORBIT_SERVING_ADDRESS names the Hub".into())
    })?;
    let node_end = Principal::Node(node.to_owned());
    let grant = match direction {
        Direction::Download => {
            let (kind, stored) = state.artifacts.kept(id, artifact)?;
            Grant {
                artifact,
                kind,
                mode: Mode::HubDownload,
                write_once: false,
                source: Principal::Hub,
                dest: node_end,
                sha256: Some(stored.sha256),
                max_bytes: stored.bytes,
                peer_endpoints: vec![endpoint],
            }
        }
        Direction::Upload => {
            let (kind, limit, write_once) = state.artifacts.expected(id, artifact)?;
            Grant {
                artifact,
                kind,
                mode: Mode::HubUpload,
                write_once,
                source: node_end,
                dest: Principal::Hub,
                sha256: None,
                max_bytes: limit,
                peer_endpoints: vec![endpoint],
            }
        }
    };
    sign(grant).await
}

/// Serves the Hub's artifact store over the bulk lane and frees what expired there, for as long as the Hub runs. A
/// listener that cannot open, or ends, is logged and opened again: it never ends the Hub, whose other work needs no lane.
pub async fn serve(state: AppState) {
    let artifacts = state.artifacts.clone();
    let swept = lane::keep_swept(move || artifacts.sweep());
    let served = async {
        if state.bulk.endpoint.is_none() {
            tracing::info!("no address of the Hub is configured, so the bulk lane stays closed");
            return;
        }
        loop {
            let ended = match open(&state).await {
                Ok(served) => served.await,
                Err(error) => format!("{error:#}"),
            };
            tracing::error!(error = %ended, "the bulk lane is down; opening it again in a minute");
            tokio::time::sleep(REOPEN).await;
        }
    };
    tokio::join!(swept, served);
}

/// The Hub's own identity under the Fleet Root CA that is stored now. The operator may choose the root after the Hub
/// started, or replace it with another process (`orbit-hub fleet-ca`), so every connection asks again.
#[derive(Default)]
struct HubIdentity(Option<Issued>);

struct Issued {
    identity: Identity,
    /// The root certificate it was issued under, PEM.
    root: String,
    until: DateTime<Utc>,
}

impl HubIdentity {
    /// The identity under the stored root, issued anew when that is another one. It never makes a root: a listener nobody
    /// uses must not choose one for the operator.
    ///
    /// # Errors
    /// There is no root yet, in which case no node holds a certificate either, or it could not be read or used.
    async fn current(&mut self) -> Result<Identity, String> {
        let stored = db::pki::root_certificate().await.map_err(db_err)?;
        let now = Utc::now();
        if let Some(issued) = &self.0
            && stored.as_ref() == Some(&issued.root)
            && now < issued.until
        {
            return Ok(issued.identity.clone());
        }
        self.0 = None;
        let failed = |e: pki::Error| e.to_string();
        let root = pki::stored()
            .await
            .map_err(failed)?
            .ok_or("the Hub has no Fleet Root CA yet")?;
        let key = NodeKey::generate()?;
        let (me, public_key) = (Principal::Hub, key.public_pem());
        let certificate =
            pki::issue_bulk(&root, &me, &public_key, SERVICE_CERTIFICATE, now).map_err(failed)?;
        let identity = key.certified(&certificate, &root.certificate)?;
        self.0 = Some(Issued {
            identity: identity.clone(),
            root: root.certificate,
            until: now + SERVICE_IDENTITY_AGE,
        });
        Ok(identity)
    }
}

/// Opens the Hub's bulk listener and answers what serves it until it ends. The connections run on the bulk lane's own
/// runtime; only what the caller polls here reads the database, for the Hub's identity.
///
/// # Errors
/// The address is taken, or the Hub's signing key cannot be read.
async fn open(state: &AppState) -> anyhow::Result<impl Future<Output = String> + Send + 'static> {
    let hub_key = db::hub_key::signing_key()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .verifying_key()
        .to_bytes();
    let address = state.bulk.listen;
    let listener = std::net::TcpListener::bind(address)
        .with_context(|| format!("listen on ORBIT_BULK_LISTEN {address}"))?;
    listener.set_nonblocking(true)?;
    let server = lane::Server::new(Principal::Hub, hub_key, Arc::new(state.artifacts.clone()));
    let (asks, mut asked) = mpsc::channel::<oneshot::Sender<Result<Identity, String>>>(1);
    let serve = orbit_bulk::runtime().spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => return format!("open the bulk listener: {error}"),
        };
        let identity = move || {
            let asks = asks.clone();
            async move {
                let stopped = "the Hub is stopping";
                let (answer, answered) = oneshot::channel();
                asks.send(answer).await.map_err(|_| stopped)?;
                answered.await.map_err(|_| stopped)?
            }
        };
        server.listen(listener, identity).await;
        "the bulk listener ended".to_owned()
    });
    Ok(async move {
        // Ends with the listener, which holds the other end.
        let mut held = HubIdentity::default();
        while let Some(answer) = asked.recv().await {
            // A connection that is gone needs no answer.
            let _ = answer.send(held.current().await);
        }
        serve
            .await
            .unwrap_or_else(|error| format!("the bulk listener ended: {error}"))
    })
}

/// Adds what a node keeps of its Hub to the orders that configure `node`: the Hub's public key, which it pins, and the
/// Hub's HTTP origin, when one is configured and the node's agent takes it ([`orbit_proto::HUB_URL_CAPABILITY`]).
///
/// # Errors
/// The key cannot be read.
pub async fn configure_order(
    state: &AppState,
    node: &str,
    kind: &str,
    params: &mut Value,
) -> Result<(), JobError> {
    if matches!(kind, action::NODE_CONVERGE | action::ROLE_ADD) && params.is_object() {
        params[HUB_KEY_PARAM] = json!(db::hub_key::public_key().await.map_err(db_err)?);
        if let Some(url) = state.hub_url.as_deref()
            && state
                .node_states
                .known_roles(node)
                .supports(orbit_proto::HUB_URL_CAPABILITY)
        {
            params[orbit_proto::hub_url::PARAM] = json!(url);
        }
    }
    Ok(())
}

/// Has node `node` report the bulk lane, when `lane` says so, and `pinned` as the Hub key it pinned, in tests.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_report(state: &AppState, node: &str, lane: bool, pinned: Option<&str>) {
    let mut agent = state
        .presence
        .last_agent(node)
        .unwrap_or_else(|| crate::presence::test_agent_state(String::new()));
    agent.hub_public_key = pinned.map(str::to_owned);
    state.presence.test_put_agent(node, agent, Utc::now());
    let mut known = state.node_states.known_roles(node);
    known
        .capabilities
        .retain(|c| c != orbit_proto::BULK_LANE_CAPABILITY);
    if lane {
        known
            .capabilities
            .push(orbit_proto::BULK_LANE_CAPABILITY.into());
    }
    state.node_states.record_known_roles(node, known);
}

/// Makes `nodes` ready for the bulk lane in tests.
///
/// # Panics
/// The Hub's key cannot be read.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_ready(state: &AppState, nodes: &[&str]) {
    let key = db::hub_key::public_key().await.expect("the Hub's key");
    for node in nodes {
        test_report(state, node, true, Some(&key));
    }
}

#[cfg(test)]
pub(crate) mod tests;
