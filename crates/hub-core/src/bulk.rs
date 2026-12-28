//! The Hub's side of the bulk lane (`crates/bulk`): it signs the tickets, certifies the nodes, and serves and takes the
//! artifacts of its own store ([`crate::objects::artifacts`]). Artifacts between two nodes never pass through it. It also gives each node
//! the Hub's public key to pin ([`db::hub_key`]), which each end checks a ticket with.
//!
//! No caller moves an artifact over the lane yet: every live transfer uses the NATS object buckets ([`crate::objects`]).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_bulk::identity::{Identity, NodeKey, Principal};
use orbit_bulk::ticket::{Kind, Mode, Ticket};
use orbit_bulk::{Error, HUB_PORT, code, lane};
use orbit_proto::action;
use orbit_proto::bulk::{Direction, HUB_KEY_PARAM, Offer, Reply, Request, SignedTicket};
use orbit_proto::firewall::BULK_PEER_PORT;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::operations::{JobError, db_err};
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

/// The addresses at which `from` may reach `to`, best first: `to`'s private LAN address when both are on one LAN, then
/// its WireGuard address ([`lan::peer_host`]), or its private host address when it has none.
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
    let (from_lan, to_lan) = (from.lan_ip.as_deref(), to.lan_ip.as_deref());
    let mut found = Vec::new();
    for (to_lan, to_wireguard) in [(to_lan, None), (None, to.wireguard_ip.as_deref())] {
        if let Some(peer) = lan::peer_host(from_cluster, from_lan, to_cluster, to_lan, to_wireguard)
            && let IpAddr::V4(ip) = peer.ip
            && !found.contains(&ip)
        {
            found.push(ip);
        }
    }
    if to.wireguard_ip.is_none()
        && let Ok(host) = crate::api::private_address(&to)
        && !found.contains(&host)
    {
        found.push(host);
    }
    Ok(found)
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
    let peer_endpoints: Vec<SocketAddr> = addresses(artifact.dest, artifact.source)
        .await?
        .into_iter()
        .map(|ip| SocketAddr::new(ip.into(), port.get()))
        .collect();
    if peer_endpoints.is_empty() {
        return Err(JobError::coded(
            "bulk.no_path",
            format_args!(
                "node {} has no private address for node {}",
                artifact.source, artifact.dest
            ),
        ));
    }
    let from = addresses(artifact.source, artifact.dest).await?;
    let ticket = sign(Grant {
        artifact: artifact.name,
        kind: artifact.kind,
        mode: Mode::PeerPull,
        write_once: false,
        source: Principal::Node(artifact.source.to_owned()),
        dest: Principal::Node(artifact.dest.to_owned()),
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

fn unavailable() -> Reply {
    Reply::Refused {
        code: "bulk.unavailable".into(),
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

/// Answers node `node`, whose name NATS proved. A relay without the Hub's state answers that the lane is unavailable.
pub(crate) async fn answer(state: Option<&AppState>, node: &str, request: Request) -> Reply {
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
            } => hub_ticket(state, node, &artifact, direction)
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

/// The ticket for an artifact the store keeps for `node` or expects from it, and for nothing else.
async fn hub_ticket(
    state: &AppState,
    node: &str,
    artifact: &str,
    direction: Direction,
) -> Result<String, Error> {
    let endpoint = state.bulk.endpoint.ok_or_else(|| {
        Error::Local("no ORBIT_BULK_ENDPOINT or ORBIT_SERVING_ADDRESS names the Hub".into())
    })?;
    let node_end = Principal::Node(node.to_owned());
    let grant = match direction {
        Direction::Download => {
            let (kind, stored) = state.artifacts.kept(node, artifact)?;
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
            let (kind, limit, write_once) = state.artifacts.expected(node, artifact)?;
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

/// Adds the Hub's public key to the orders that configure a node, which pins it.
///
/// # Errors
/// The key cannot be read.
pub async fn configure_order(kind: &str, params: &mut Value) -> Result<(), JobError> {
    if matches!(kind, action::NODE_CONVERGE | action::ROLE_ADD) && params.is_object() {
        params[HUB_KEY_PARAM] = json!(db::hub_key::public_key().await.map_err(db_err)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
