//! The client and listener of the bulk lane: picks an address of the other end, resumes over new connections, and serves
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
use crate::net::{self, BoxIo, Io, accept_secure};
use crate::session::{self, Depot, Sink};
use crate::staging::Stored;
use crate::ticket::{Mode, Verified};
use crate::{Error, code};

/// How many transfers one listening process runs at once. Each holds at most four blocks in memory.
const TRANSFERS: usize = 8;
/// How many connections a listener holds, the ones that have not proved who they are included.
const CONNECTIONS: usize = 64;
/// How long a transfer may go without one new checkpoint, across every address and retry, before it fails.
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
    /// The source's or the Hub's address of the connection that finished it.
    pub endpoint: SocketAddr,
    /// The offset each connection continued from; more than one entry when it resumed.
    pub offsets: Vec<u64>,
}

/// A connection to `peer` for `ticket`, at the first of the ticket's endpoints where it is, and that endpoint.
async fn reach(
    ticket: &Verified,
    peer: &Principal,
    identity: &Identity,
) -> Result<(BoxIo, SocketAddr), Error> {
    let mut last = Error::Transport("the ticket names no endpoint".into());
    for &endpoint in &ticket.peer_endpoints {
        match net::dial(endpoint, peer, identity).await {
            Ok(io) => return Ok((io, endpoint)),
            Err(error) => {
                tracing::debug!(%endpoint, %error, "bulk endpoint not reachable");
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

/// What a log calls the artifact of `ticket`, when it may name it ([`crate::ticket::Kind::is_named_in_logs`]). The Hub knows every
/// transfer by its ticket.
fn named(ticket: &Verified) -> Option<&str> {
    let named = ticket.kind.is_named_in_logs();
    named.then_some(&*ticket.artifact_id)
}

/// What a log says of `error`. The path of a local file holds the artifact's name, and a refusal is in the other end's words, so of
/// an artifact without a name in logs there is only the code. The caller gets the whole error.
fn told(ticket: &Verified, error: &Error) -> String {
    match error {
        Error::Transport(_) => error.to_string(),
        _ if ticket.kind.is_named_in_logs() => error.to_string(),
        Error::Refused { code, .. } => code.clone(),
        Error::Local(_) => "bulk.local_file".into(),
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
    let (artifact, transfer) = (named(ticket), &*ticket.ticket_id);
    // How far it got tells the size too, once all of it came.
    let size = |bytes: u64| artifact.map(|_| bytes);
    let (mut sink, mut offsets, mut patience) = (sink, Vec::new(), Patience::new());
    let started = Instant::now();
    loop {
        let offset = sink.offset();
        let error = match reach(ticket, &ticket.source, identity).await {
            Err(error) => error,
            Ok((mut io, endpoint)) => {
                tracing::info!(ticket = transfer, artifact, %endpoint, offset = size(offset), bytes = size(expected.bytes), "bulk download");
                offsets.push(offset);
                let (back, result) = session::pull(&mut *io, ticket, expected, sink).await;
                sink = match (back, result) {
                    (Some(sink), Ok(())) => {
                        let seconds = started.elapsed().as_secs_f64();
                        tracing::info!(
                            ticket = transfer, artifact, %endpoint, seconds,
                            connections = offsets.len(), "bulk download done"
                        );
                        return Ok((sink, Report { endpoint, offsets }));
                    }
                    (Some(sink), Err(error)) => {
                        tracing::warn!(
                            ticket = transfer, artifact, %endpoint, error = told(ticket, &error),
                            offset = size(sink.offset()), "bulk download interrupted"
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
            let (mut io, endpoint) = reach(ticket, &ticket.dest, identity).await?;
            let file = open().map_err(|e| Error::Local(format!("open the artifact: {e}")))?;
            let offset = session::push(&mut *io, ticket, artifact, file).await?;
            Ok::<_, Error>(Report {
                endpoint,
                offsets: vec![offset],
            })
        };
        match attempt.await {
            Ok(report) => return Ok(report),
            Err(error) => {
                tracing::warn!(
                    ticket = %ticket.ticket_id, artifact = named(ticket), error = told(ticket, &error),
                    "bulk upload interrupted"
                );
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

    /// A server whose Hub key may come later. Without one it refuses every ticket.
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

    /// Answers one connection: mutual TLS as the server, then one transfer.
    async fn answer(&self, stream: impl Io, identity: &Identity) -> Result<(), Error> {
        let (mut io, peer) = accept_secure(stream, identity).await?;
        // A waiting peer holds only its connection. It gives up and comes back on its own time.
        let _slot = tokio::time::timeout(net::HANDSHAKE / 2, self.transfers.acquire())
            .await
            .map_err(|_| Error::refused(code::BUSY, "every transfer slot is in use"))?
            .map_err(|_| Error::refused(code::BUSY, "this end is stopping"))?;
        let hub_key = (self.hub_key)();
        session::answer(&mut io, &self.me, &peer, hub_key.as_ref(), &self.depot).await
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
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Both what this end's files and what the other end say may hold a signing order's words. Why a connection failed does not.
    #[test]
    fn a_log_tells_of_an_unnamed_artifact_only_what_kind_of_failure_it_was() {
        use crate::ticket::{Kind, Ticket};

        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let ticket = |kind| {
            let ticket = Ticket {
                v: Ticket::version(),
                ticket_id: "t-1".into(),
                artifact_id: "sign-in-1".into(),
                kind,
                mode: Mode::HubDownload,
                write_once: false,
                source: Principal::Hub,
                dest: Principal::Node("mini".into()),
                sha256: None,
                max_bytes: 9,
                issued_at: 0,
                expires_at: 600,
                peer_endpoints: vec!["127.0.0.1:1".parse().unwrap()],
            };
            let hub = key.verifying_key().to_bytes();
            Verified::check(&ticket.sign(&key), Some(&hub), 1).unwrap()
        };
        let local = Error::Local("write /in/sign-in-1/data: no space".into());
        let refused = Error::refused(code::BUSY, "no room for sign-in-1");
        let lost = Error::Transport("read: timed out".into());
        for kind in [Kind::MacosSigning, Kind::IosDelivery] {
            let ticket = ticket(kind);
            assert_eq!(named(&ticket), None);
            assert_eq!(told(&ticket, &local), "bulk.local_file");
            assert_eq!(told(&ticket, &refused), code::BUSY);
            assert_eq!(told(&ticket, &lost), lost.to_string());
        }
        let export = ticket(Kind::InstanceExport);
        assert_eq!(named(&export), Some("sign-in-1"));
        for error in [local, refused, lost] {
            assert_eq!(told(&export, &error), error.to_string());
        }
    }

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
