//! Orbit's message bus: a server of its own that connects the Hub, the nodes and people's apps over QUIC, inside the
//! fleet's `WireGuard` network.
//!
//! It carries the frames of [`orbit_bus_proto`]: notices, calls, live logs, and who is online. It cannot read a payload
//! and does not depend on the crate that defines them. It never logs one either: some hold passwords.
//!
//! Everything it knows is in memory, and it writes nothing to disk. The Hub gives it the directory of who may do what.
//! When the Hub is away, every connection stays, and a node the directory names is let in. A bus that restarts lets only
//! the Hub in until it has a directory again. Its clients keep trying, and then say again what they subscribe to and
//! serve.

mod broker;
mod connection;
mod directory;
mod quota;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use orbit_bus_client::link::{Link, Tuning, ended, server};
use orbit_bus_client::tls;
use orbit_bus_proto::stream::LONGEST_CALL;
use orbit_bus_proto::{Principal, Refusal, code};
use rustls_pki_types::CertificateDer;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::broker::Broker;
pub use crate::quota::Quota;

/// How long a client may take for the TLS handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// The handshakes at once.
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
    /// How long the reader of a live log may take no more of it before the log ends. One that reads may go on for ever.
    pub log_stall: Duration,
    /// The connections at once.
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
            longest_call: LONGEST_CALL,
            log_stall: Duration::from_secs(30),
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
    /// The UDP address to listen on: the server's own in the `WireGuard` network.
    pub listen: SocketAddr,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .finish_non_exhaustive()
    }
}

/// A running bus server. Dropped, it stops at once.
#[derive(Debug)]
pub struct Bus {
    /// Where it listens.
    pub address: SocketAddr,
    broker: Arc<Broker>,
    endpoint: quinn::Endpoint,
    listener: JoinHandle<()>,
}

impl Bus {
    /// Listens and serves. Call it within a Tokio runtime.
    ///
    /// # Errors
    /// The identity is malformed, or the address is taken.
    pub fn start(config: &Config, limits: Limits) -> anyhow::Result<Self> {
        let identity = tls::Identity::from_pem(&config.certificate, &config.key)
            .map_err(anyhow::Error::msg)?;
        let Some(Principal::Bus(bus_id)) = identity.principal() else {
            anyhow::bail!("the certificate names no bus server");
        };
        let tls = tls::server(&config.root, &identity).map_err(anyhow::Error::msg)?;
        let quic = server(&tls, limits.tuning).map_err(anyhow::Error::msg)?;
        let endpoint = quinn::Endpoint::server(quic, config.listen)
            .map_err(|e| anyhow::anyhow!("listen on UDP {}: {e}", config.listen))?;
        let broker = Broker::new(bus_id, limits);
        Ok(Self {
            address: endpoint.local_addr()?,
            listener: tokio::spawn(serve(Arc::clone(&broker), endpoint.clone())),
            broker,
            endpoint,
        })
    }

    /// Runs until the listener ends, which it only does on an error.
    pub async fn ended(&mut self) {
        let _ = (&mut self.listener).await;
    }

    /// Tells every client that the server stops, and stops.
    pub async fn stop(self) {
        self.broker.shut_down();
        // One that does not answer is not waited for.
        let _ = timeout(Duration::from_secs(1), self.endpoint.wait_idle()).await;
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        self.broker.shut_down();
        self.listener.abort();
        self.endpoint
            .close(quinn::VarInt::from_u32(0), code::SHUTDOWN.as_bytes());
    }
}

/// The leaf of what a client presented. The handshake refused everything longer.
fn leaf(chain: Option<&[CertificateDer<'_>]>) -> Option<CertificateDer<'static>> {
    chain?.first().map(|leaf| leaf.clone().into_owned())
}

async fn serve(broker: Arc<Broker>, endpoint: quinn::Endpoint) {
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
                Ok(Err(error)) => return refused(&broker, remote, &ended(error)),
                Err(error) => return refused(&broker, remote, &error),
            };
            let certificate = connection
                .peer_identity()
                .and_then(|chain| chain.downcast::<Vec<CertificateDer<'static>>>().ok())
                .and_then(|chain| leaf(Some(&chain)));
            drop(handshake);
            connection::serve(broker, Link::accepted(connection), certificate, remote).await;
        });
    }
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
