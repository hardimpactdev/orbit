//! The client and listener of the bulk lane: picks a path to the other end, resumes over new connections, and serves
//! this end's artifacts. All of it runs on its own small runtime ([`runtime`]), so a transfer at full speed never
//! holds up the control plane's tasks.

use std::fs::File;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::identity::{Identity, Principal};
use crate::net::{self, BoxIo, Io, accept_secure, secure};
use crate::rendezvous::{MEET, Side, join};
use crate::session::{self, Depot, Sink};
use crate::staging::Stored;
use crate::ticket::{Mode, Verified};
use crate::{Error, code};

/// How many transfers one listening process runs at once. Each holds at most four blocks in memory.
const TRANSFERS: usize = 8;
/// How many connections a listener holds, the ones that have not proved who they are included.
const CONNECTIONS: usize = 64;
/// How long a transfer may go without one new checkpoint, across every path and retry, before it fails.
const NO_PROGRESS: Duration = Duration::from_secs(120);
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);
/// How often each process looks for expired artifacts.
const SWEEP: Duration = Duration::from_secs(60 * 60);

/// The bulk lane's own runtime: two threads for the network and TLS, and a bounded pool for files.
pub fn runtime() -> &'static Handle {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4 * TRANSFERS)
                .thread_name("orbit-bulk")
                .enable_all()
                .build()
                .expect("the bulk runtime starts")
        })
        .handle()
}

/// Runs `sweep` now and every hour, so an artifact leaves an idle process too.
pub async fn keep_swept(sweep: impl Fn() + Clone + Send + 'static) {
    let mut hour = tokio::time::interval(SWEEP);
    loop {
        hour.tick().await;
        if let Err(error) = tokio::task::spawn_blocking(sweep.clone()).await {
            tracing::warn!(%error, "a sweep of the bulk artifacts ended");
        }
    }
}

/// How a transfer went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The path of the connection that finished it.
    pub path: Path,
    /// The offset each connection continued from; more than one entry when it resumed.
    pub offsets: Vec<u64>,
}

/// How the two ends reached each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    Direct(SocketAddr),
    Relay(SocketAddr),
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Direct(at) => write!(f, "direct {at}"),
            Self::Relay(at) => write!(f, "relay {at}"),
        }
    }
}

/// A connection to `peer` for `ticket`: each peer endpoint in the ticket's order, then each relay.
async fn reach(
    ticket: &Verified,
    peer: &Principal,
    identity: &Identity,
) -> Result<(BoxIo, Path), Error> {
    let mut last = Error::Transport("the ticket names no endpoint".into());
    for &endpoint in &ticket.peer_endpoints {
        match net::dial(endpoint, peer, identity).await {
            Ok(io) => return Ok((io, Path::Direct(endpoint))),
            Err(error) => {
                tracing::debug!(%endpoint, %error, "bulk endpoint not reachable");
                last = error;
            }
        }
    }
    for &relay in &ticket.relay_endpoints {
        let joined = async {
            let io = join(relay, ticket, Side::Dest, identity, MEET).await?;
            // The relay only copies bytes: the source proves itself through it.
            Ok::<_, Error>(Box::new(secure(io, peer, identity).await?) as BoxIo)
        };
        match joined.await {
            Ok(io) => return Ok((io, Path::Relay(relay))),
            Err(error) => {
                tracing::debug!(%relay, %error, "bulk relay not reachable");
                last = error;
            }
        }
    }
    Err(last)
}

/// Whether a new connection may still finish the transfer.
fn worth_retrying(error: &Error) -> bool {
    match error {
        Error::Transport(_) => true,
        Error::Refused { code, .. } => code == code::BUSY,
        Error::Local(_) => false,
    }
}

/// The waits between connections, and the end of patience once nothing moves.
struct Patience {
    since: Instant,
    delay: Duration,
}

impl Patience {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            delay: FIRST_RETRY,
        }
    }

    /// Waits before the next connection, or gives `error` back when nothing moved for [`NO_PROGRESS`].
    async fn after(&mut self, error: Error, progressed: bool) -> Result<(), Error> {
        if !worth_retrying(&error) {
            return Err(error);
        }
        if progressed {
            *self = Self::new();
        }
        if self.since.elapsed() + self.delay > NO_PROGRESS {
            return Err(error);
        }
        tokio::time::sleep(self.delay).await;
        self.delay = (self.delay * 2).min(LAST_RETRY);
        Ok(())
    }
}

/// Reads the artifact of `ticket` into `sink`, resuming at its last checkpoint over as many connections as it takes. The
/// sink comes back whole. `me` is this node.
///
/// # Errors
/// The ticket is not for this transfer, the source refused it, or nothing moved for two minutes. The sink's files keep
/// their checkpoints.
pub async fn pull<S: Sink>(
    ticket: &Verified,
    me: &Principal,
    expected: &Stored,
    identity: &Identity,
    sink: S,
) -> Result<(S, Report), Error> {
    if ticket.dest != *me || !matches!(ticket.mode, Mode::PeerPull | Mode::HubDownload) {
        return Err(Error::refused(
            code::WRONG_PEER,
            "the ticket is for another destination",
        ));
    }
    ticket.admits(&expected.sha256, expected.bytes)?;
    let (mut sink, mut offsets, mut patience) = (sink, Vec::new(), Patience::new());
    let started = Instant::now();
    loop {
        let offset = sink.offset();
        let error = match reach(ticket, &ticket.source, identity).await {
            Err(error) => error,
            Ok((mut io, path)) => {
                tracing::info!(artifact = %ticket.artifact_id, %path, offset, bytes = expected.bytes, "bulk download");
                offsets.push(offset);
                let (back, result) = session::pull(&mut *io, ticket, expected, sink).await;
                sink = match (back, result) {
                    (Some(sink), Ok(())) => {
                        let seconds = started.elapsed().as_secs_f64();
                        tracing::info!(
                            artifact = %ticket.artifact_id, %path, seconds,
                            connections = offsets.len(), "bulk download done"
                        );
                        return Ok((sink, Report { path, offsets }));
                    }
                    (Some(sink), Err(error)) => {
                        tracing::warn!(
                            artifact = %ticket.artifact_id, %path, %error,
                            offset = sink.offset(), "bulk download interrupted"
                        );
                        let progressed = sink.offset() > offset;
                        patience.after(error, progressed).await?;
                        sink
                    }
                    (None, result) => {
                        return Err(result
                            .err()
                            .unwrap_or_else(|| Error::Local("the bulk file task ended".into())));
                    }
                };
                continue;
            }
        };
        patience.after(error, false).await?;
    }
}

/// Writes the artifact that `open` opens to the ticket's destination, resuming at its last checkpoint.
///
/// # Errors
/// As [`pull`].
pub async fn push(
    ticket: &Verified,
    me: &Principal,
    artifact: &Stored,
    identity: &Identity,
    open: impl Fn() -> std::io::Result<File>,
) -> Result<Report, Error> {
    if ticket.source != *me || ticket.mode != Mode::HubUpload {
        return Err(Error::refused(
            code::WRONG_PEER,
            "the ticket is for another source",
        ));
    }
    ticket.admits(&artifact.sha256, artifact.bytes)?;
    let mut patience = Patience::new();
    loop {
        let attempt = async {
            let (mut io, path) = reach(ticket, &ticket.dest, identity).await?;
            let file = open().map_err(|e| Error::Local(format!("open the artifact: {e}")))?;
            let offset = session::push(&mut *io, ticket, artifact, file).await?;
            Ok::<_, Error>(Report {
                path,
                offsets: vec![offset],
            })
        };
        match attempt.await {
            Ok(report) => return Ok(report),
            Err(error) => {
                tracing::warn!(artifact = %ticket.artifact_id, %error, "bulk upload interrupted");
                patience.after(error, false).await?;
            }
        }
    }
}

/// This end's artifacts, served to whoever proves a ticket for them.
pub struct Server {
    me: Principal,
    hub_key: Box<dyn Fn() -> Option<[u8; 32]> + Send + Sync>,
    depot: Arc<dyn Depot>,
    transfers: Semaphore,
}

impl Server {
    #[must_use]
    pub fn new(me: Principal, hub_key: [u8; 32], depot: Arc<dyn Depot>) -> Arc<Self> {
        Self::with_key(me, move || Some(hub_key), depot)
    }

    /// A server whose Hub key may come later. Without one it refuses every connection.
    #[must_use]
    pub fn with_key(
        me: Principal,
        hub_key: impl Fn() -> Option<[u8; 32]> + Send + Sync + 'static,
        depot: Arc<dyn Depot>,
    ) -> Arc<Self> {
        Arc::new(Self {
            me,
            hub_key: Box::new(hub_key),
            depot,
            transfers: Semaphore::new(TRANSFERS),
        })
    }

    /// Answers one connection, direct or through a relay: mutual TLS as the server, then one transfer.
    async fn answer(&self, stream: impl Io, identity: &Identity) -> Result<(), Error> {
        let hub_key = (self.hub_key)()
            .ok_or_else(|| Error::refused(code::TICKET_INVALID, "no Hub key is pinned"))?;
        let (mut io, peer) = accept_secure(stream, identity).await?;
        // A waiting peer holds only its connection. It gives up and comes back on its own time.
        let _slot = tokio::time::timeout(net::HANDSHAKE / 2, self.transfers.acquire())
            .await
            .map_err(|_| Error::refused(code::BUSY, "every transfer slot is in use"))?
            .map_err(|_| Error::refused(code::BUSY, "this end is stopping"))?;
        session::answer(&mut io, &self.me, &peer, &hub_key, &self.depot).await
    }

    fn note(&self, result: Result<(), Error>) {
        if let Err(error) = result {
            tracing::warn!(%error, "bulk connection ended");
        }
    }

    /// Serves connections on `listener` with the identity `identity` answers at that time.
    pub async fn listen<F>(
        self: Arc<Self>,
        listener: TcpListener,
        identity: impl Fn() -> F + Clone + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<Identity, String>> + Send,
    {
        net::serve(listener, CONNECTIONS, move |stream: TcpStream| {
            let (server, identity) = (Arc::clone(&self), identity.clone());
            async move {
                match identity().await {
                    Ok(identity) => server.note(server.answer(stream, &identity).await),
                    Err(error) => tracing::warn!(%error, "no bulk identity to answer with"),
                }
            }
        })
        .await;
    }

    /// Waits at `relay` for the destination of `ticket` and serves it there, again and again until the ticket expires: a
    /// destination that lost its connection finds the source waiting.
    pub async fn wait_at_relay<F>(
        self: Arc<Self>,
        relay: SocketAddr,
        ticket: Verified,
        identity: impl Fn() -> F + Send,
    ) where
        F: Future<Output = Result<Identity, String>> + Send,
    {
        let mut delay = FIRST_RETRY;
        loop {
            let left = u64::try_from(ticket.expires_at - crate::now()).unwrap_or(0);
            if left == 0 {
                return;
            }
            let joined = async {
                let identity = identity().await.map_err(Error::Transport)?;
                let wait = Duration::from_secs(left);
                let io = join(relay, &ticket, Side::Source, &identity, wait).await?;
                Ok::<_, Error>((io, identity))
            };
            match joined.await {
                Ok((io, identity)) => {
                    delay = FIRST_RETRY;
                    let server = Arc::clone(&self);
                    tokio::spawn(async move { server.note(server.answer(io, &identity).await) });
                }
                Err(error) => {
                    tracing::debug!(%relay, %error, "bulk relay not reachable");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(LAST_RETRY);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_idle_process_sweeps_every_hour() {
        let runs = Arc::new(AtomicUsize::new(0));
        let sweep = {
            let runs = Arc::clone(&runs);
            move || {
                runs.fetch_add(1, Ordering::SeqCst);
            }
        };
        let hours = SWEEP * 3 + Duration::from_secs(60);
        let _ = tokio::time::timeout(hours, keep_swept(sweep)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 4);
    }
}
