//! Orbit's message bus: a server of its own that connects the Hub, the nodes and people's apps.
//!
//! It takes QUIC and WSS connections and carries the frames of [`orbit_bus_proto`] on both: messages, calls, live logs,
//! the last value of retained documents, and who is online. It cannot read a payload and does not depend on the crate
//! that defines them.
//!
//! The Hub gives it the directory of who may do what, and it writes that to disk and nothing else. Everything else is
//! in memory. When the Hub is away, every connection stays, and a node the directory names is let in. When the bus
//! itself restarts, its clients connect again and say again what they subscribe to, serve and retain.
//!
//! It also runs the bulk lane's relay ([`orbit_bulk_relay`]) when its configuration has one.

mod broker;
mod connection;
mod directory;
mod quota;
#[cfg(test)]
#[expect(
    unreachable_pub,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::unused_self,
    reason = "the test helpers of the bulk lane: a panic is the assertion"
)]
#[path = "../../bulk/tests/support/mod.rs"]
mod support;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use orbit_bulk_relay::{Relay, Rules};
use orbit_bus_client::link::{Link, Tuning, quic_server};
use orbit_bus_client::tls;
use orbit_bus_proto::{Principal, Refusal, code};
use rustls_pki_types::CertificateDer;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::broker::Broker;
use crate::directory::Store;
pub use crate::quota::Quota;

/// How long a client may take for the TLS and WebSocket handshakes.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// The handshakes at once, over both transports.
const HANDSHAKES: usize = 512;

/// The times and limits of a bus server.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// How long a node may be gone before it counts as offline.
    pub node_grace: Duration,
    /// How long after the Hub left the bus still lets new people's apps in.
    pub conn_offline_grace: Duration,
    /// The longest a call may take, whatever its caller asks for.
    pub longest_call: Duration,
    /// The connections at once, over both transports.
    pub connections: usize,
    /// The part of them that may belong to clients whom no certificate of the directory names, until they are let in.
    pub unproven: usize,
    /// What each node and each user may use.
    pub quota: Quota,
    /// What the Hub may use.
    pub hub_quota: Quota,
    /// Every connection's limits.
    pub tuning: Tuning,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            node_grace: Duration::from_secs(10),
            conn_offline_grace: Duration::from_secs(60),
            longest_call: Duration::from_secs(600),
            connections: 4096,
            unproven: 256,
            quota: Quota::CLIENT,
            hub_quota: Quota::HUB,
            tuning: Tuning::default(),
        }
    }
}

/// What a bus server needs to run. The file that holds it is private.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The server's certificate under the Fleet Root CA, PEM. It names the bus and each address clients dial.
    pub certificate: String,
    /// Its PKCS #8 key, PEM.
    pub key: String,
    /// The Fleet Root CA certificate, PEM.
    pub root: String,
    /// The UDP address for QUIC.
    pub quic: SocketAddr,
    /// The TCP address for WSS.
    pub wss: SocketAddr,
    /// The folder for the directory.
    pub state_dir: PathBuf,
    /// The bulk relay to run too.
    pub relay: Option<RelayConfig>,
}

/// A bulk relay inside the bus server.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct RelayConfig {
    /// The TCP address it listens on.
    pub listen: SocketAddr,
    /// What `orbit-hub bulk-relay-config` prints. The directory's keys of the Hub count here, not the one in it.
    pub identity: orbit_bulk_relay::Config,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("quic", &self.quic)
            .field("wss", &self.wss)
            .field("state_dir", &self.state_dir)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig")
            .field("listen", &self.listen)
            .finish_non_exhaustive()
    }
}

/// A running bus server. Dropped, it stops at once.
#[derive(Debug)]
pub struct Bus {
    /// Where it takes QUIC connections.
    pub quic: SocketAddr,
    /// Where it takes WSS connections.
    pub wss: SocketAddr,
    /// Where its bulk relay listens.
    pub relay: Option<SocketAddr>,
    broker: Arc<Broker>,
    endpoint: quinn::Endpoint,
    listeners: JoinSet<()>,
}

impl Bus {
    /// Opens every listener and serves.
    ///
    /// # Errors
    /// An identity is malformed, an address is taken, or the directory on disk cannot be read.
    pub async fn start(config: Config, limits: Limits) -> anyhow::Result<Self> {
        let identity = tls::Identity::from_pem(&config.certificate, &config.key)
            .map_err(anyhow::Error::msg)?;
        let Some(Principal::Bus(bus_id)) = identity.principal() else {
            anyhow::bail!("the certificate names no bus server");
        };
        let tls = tls::server(&config.root, &identity).map_err(anyhow::Error::msg)?;
        let relay = config.relay.as_ref().map(|_| Relay::new(Rules::default()));
        let store = Store::new(&config.state_dir);
        let broker =
            Broker::new(bus_id, limits, store, relay.clone()).map_err(anyhow::Error::msg)?;

        let quic = quic_server(&tls, limits.tuning).map_err(anyhow::Error::msg)?;
        let endpoint = quinn::Endpoint::server(quic, config.quic)
            .map_err(|e| anyhow::anyhow!("listen on UDP {}: {e}", config.quic))?;
        let wss = listen(config.wss).await?;
        let mut listeners = JoinSet::new();
        let mut relay_address = None;
        if let Some((own, relay)) = config.relay.zip(relay) {
            let (identity, _) = orbit_bulk_relay::load(&own.identity)?;
            let listener = listen(own.listen).await?;
            relay_address = Some(listener.local_addr()?);
            listeners.spawn(relay.listen(listener, identity));
        }
        let bus = Self {
            quic: endpoint.local_addr()?,
            wss: wss.local_addr()?,
            relay: relay_address,
            broker: Arc::clone(&broker),
            endpoint: endpoint.clone(),
            listeners: {
                listeners.spawn(serve_quic(Arc::clone(&broker), endpoint));
                listeners.spawn(serve_wss(broker, wss, tls.wss));
                listeners
            },
        };
        Ok(bus)
    }

    /// Runs until a listener ends, which it only does on an error.
    pub async fn ended(&mut self) {
        let _ = self.listeners.join_next().await;
    }

    /// Tells every client that the server stops, and stops.
    pub async fn stop(mut self) {
        let links = self.broker.shut_down();
        self.listeners.abort_all();
        // One that does not answer is not waited for.
        let told = async {
            self.broker.relay_ended().await;
            self.endpoint.wait_idle().await;
            for link in links {
                link.flush().await;
            }
        };
        let _ = timeout(Duration::from_secs(1), told).await;
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        self.broker.shut_down();
        self.endpoint
            .close(quinn::VarInt::from_u32(0), code::SHUTDOWN.as_bytes());
    }
}

async fn listen(address: SocketAddr) -> anyhow::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .map_err(|e| anyhow::anyhow!("listen on TCP {address}: {e}"))
}

/// The leaf of what a client presented. The handshake refused everything longer.
fn leaf(chain: Option<&[CertificateDer<'_>]>) -> Option<CertificateDer<'static>> {
    chain?.first().map(|leaf| leaf.clone().into_owned())
}

async fn serve_quic(broker: Arc<Broker>, endpoint: quinn::Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
        let Ok(handshake) = Arc::clone(&broker.handshakes).try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let broker = Arc::clone(&broker);
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            let connection = match timeout(HANDSHAKE, incoming).await {
                Ok(Ok(connection)) => connection,
                Ok(Err(error)) => return refused(&broker, remote, &error),
                Err(error) => return refused(&broker, remote, &error),
            };
            let certificate = connection
                .peer_identity()
                .and_then(|chain| chain.downcast::<Vec<CertificateDer<'static>>>().ok())
                .and_then(|chain| leaf(Some(&chain)));
            drop(handshake);
            connection::serve(broker, Link::accepted_quic(connection), certificate, remote).await;
        });
    }
}

async fn serve_wss(
    broker: Arc<Broker>,
    listener: TcpListener,
    tls: Arc<tokio_rustls::rustls::ServerConfig>,
) {
    let acceptor = TlsAcceptor::from(tls);
    let most = broker.limits.connections + HANDSHAKES;
    orbit_bulk::net::serve(listener, most, move |tcp| {
        let (broker, acceptor) = (Arc::clone(&broker), acceptor.clone());
        async move {
            let Ok(remote) = tcp.peer_addr() else {
                return;
            };
            let Ok(shaking) = Arc::clone(&broker.handshakes).try_acquire_owned() else {
                return refused(&broker, remote, &"too many handshakes at once");
            };
            let tuning = broker.limits.tuning;
            let handshake = async {
                let io = acceptor.accept(tcp).await.map_err(|e| e.to_string())?;
                let certificate = leaf(io.get_ref().1.peer_certificates());
                // What the kernel did not send yet when the connection is closed does not go out either.
                let _ = io.get_ref().0.set_zero_linger();
                let link = Link::accept_wss(io, tuning).await;
                Ok::<_, String>((link.map_err(|e| e.to_string())?, certificate))
            };
            match timeout(HANDSHAKE, handshake).await {
                Ok(Ok((link, certificate))) => {
                    drop(shaking);
                    connection::serve(broker, link, certificate, remote).await;
                }
                Ok(Err(error)) => refused(&broker, remote, &error),
                Err(error) => refused(&broker, remote, &error),
            }
        }
    })
    .await;
}

fn refused(broker: &Broker, remote: SocketAddr, error: &dyn std::fmt::Display) {
    let refusal = Refusal::new(code::UNAUTHENTICATED, error);
    tracing::info!(%remote, %refusal, "a handshake failed");
    broker.count_refused_connection();
}

/// Reads the private file with the server's [`Config`].
///
/// # Errors
/// It cannot be read, or holds something else.
pub fn read_config(path: &Path) -> anyhow::Result<Config> {
    use anyhow::Context as _;
    let body = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&body).with_context(|| format!("decode {}", path.display()))
}
