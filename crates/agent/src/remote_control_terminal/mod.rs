//! The Remote Control Terminal relay, shared by Linux and macOS.
//!
//! Rex listens on a private Unix socket and knows nothing of the network. This relay is the only way to it from another
//! node: it listens on the node's WireGuard address and copies bytes, unread, between Rex's socket and the peers that the
//! Hub's order allows. The platform supplies [`RexService`], hands over each order and drop, and says when the bus comes
//! and goes. What both platforms need for that, from reading an order to the check of Rex's socket, is in [`host`].
//!
//! One lock ([`admission`]) covers admission, stream registration, orders, drops and bus changes, so a stream is either
//! refused or known to whatever ends it. It is never held while Rex starts or stops: a drop or a disconnect takes effect
//! at once, and the order under way finds it when it ends. Orders themselves take turns.

mod admission;
mod host;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(test)]
pub(crate) mod tests;

use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use orbit_http1_server::AcceptFailure;
use orbit_proto::{
    remote_control::{DropPeerScope, REMOTE_CONTROL_TERMINAL_PORT, RemoteControlTerminalOrder},
    state::NodeRemoteControlTerminalStatus as Status,
};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream, UnixStream},
    sync::Notify,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use admission::Admission;
pub use admission::Report;
pub use host::{
    connect, converge, dial, on_bus_event, on_connection, read, read_order, reason, wait_for_socket,
};

/// How long the relay waits when the node is short of what a new connection needs, such as file descriptors.
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);
const BACKLOG: u32 = 128;

/// Why Rex did not start.
#[derive(Debug)]
pub enum StartError {
    /// Rex is not on this node.
    NotInstalled,
    Failed(io::Error),
}

/// How this platform runs Rex. Every call ends within a bound of its own: the next order waits for it.
pub trait RexService: Send + Sync + 'static {
    /// Makes Rex run as `login_user`. A Rex that already does keeps running, and one that an earlier agent left under
    /// another account is replaced.
    fn start(&self, login_user: &str) -> impl Future<Output = Result<(), StartError>> + Send;

    /// Proves that Rex answers on its socket and that only its account may open it (`0600`). Returns the socket.
    fn probe(&self) -> impl Future<Output = io::Result<PathBuf>> + Send;

    /// Whether Rex is still installed, runs and answers as it was last started. When its service manager cannot say, the
    /// socket decides: a command that failed once must end no session.
    fn is_healthy(&self) -> impl Future<Output = bool> + Send;

    /// Stops Rex. Succeeds when it does not run or is not installed.
    fn stop(&self) -> impl Future<Output = io::Result<()>> + Send;

    /// Why the relay may not serve on `ip`, asked before each order for it. A platform that does not know the node's
    /// WireGuard address leaves the answer to the bind.
    fn check_listen_ip(&self, _ip: Ipv4Addr) -> Result<(), &'static str> {
        Ok(())
    }
}

type Bind = Box<dyn Fn(Ipv4Addr) -> io::Result<TcpListener> + Send + Sync>;
/// Whose connection it is, by the address it comes from.
type PeerOf = Arc<dyn Fn(SocketAddrV4) -> Ipv4Addr + Send + Sync>;

/// The relay. Dropping it closes the listener and every stream, and leaves Rex as it is.
pub struct Relay<S> {
    service: S,
    bind: Bind,
    peer_of: PeerOf,
    /// Tells the agent to publish a fresh state report.
    report_wanted: Arc<Notify>,
    admission: Arc<Mutex<Admission>>,
    /// Held by the order under way.
    turn: tokio::sync::Mutex<Turn>,
    /// Held by the order that [`converge`] applies, across its parts.
    converging: tokio::sync::Mutex<()>,
}

/// What earlier orders left running.
#[derive(Default)]
struct Turn {
    /// The account Rex may still run as.
    rex: Option<String>,
    serving: Option<Serving>,
}

struct Serving {
    login_user: String,
    listen_ip: Ipv4Addr,
    socket: Arc<Path>,
    /// The accept loop. It owns the listener and the streams.
    accepting: JoinSet<()>,
}

impl<S: RexService> Relay<S> {
    /// A relay that refuses everyone until its first order. `report_wanted` is notified when the Hub must learn the
    /// Terminal's state although no order ended.
    pub fn new(service: S, report_wanted: Arc<Notify>) -> Self {
        Self::with_bind(
            service,
            report_wanted,
            Box::new(|ip| listen(SocketAddrV4::new(ip, REMOTE_CONTROL_TERMINAL_PORT))),
        )
    }

    fn with_bind(service: S, report_wanted: Arc<Notify>, bind: Bind) -> Self {
        Self {
            service,
            bind,
            peer_of: Arc::new(|from| *from.ip()),
            report_wanted,
            admission: Arc::new(Mutex::new(Admission::unsynced())),
            turn: tokio::sync::Mutex::default(),
            converging: tokio::sync::Mutex::default(),
        }
    }

    /// The relay on a listener of the caller's, for the tests of the agent's binary, which is another crate: no address
    /// that an order may name is sure to be on the host they run on.
    #[doc(hidden)]
    pub fn listening_on(
        service: S,
        report_wanted: Arc<Notify>,
        bind: impl Fn(Ipv4Addr) -> io::Result<TcpListener> + Send + Sync + 'static,
    ) -> Self {
        Self::with_bind(service, report_wanted, Box::new(bind))
    }

    /// Tells peers apart by more than their address, for the tests on a Mac: its loopback has only one.
    #[doc(hidden)]
    #[must_use]
    pub fn naming_peers(
        mut self,
        peer_of: impl Fn(SocketAddrV4) -> Ipv4Addr + Send + Sync + 'static,
    ) -> Self {
        self.peer_of = Arc::new(peer_of);
        self
    }

    /// What the agent reports now.
    pub fn report(&self) -> Report {
        lock(&self.admission).report()
    }

    /// Applies `order` after the ones before it, and returns what the agent then reports. The order arrives with this
    /// call, not with the first poll. Once the bus connection of that moment is gone it opens nothing and sets no digest,
    /// and it never admits a peer that was dropped since.
    pub fn apply(
        &self,
        order: RemoteControlTerminalOrder,
    ) -> impl Future<Output = Report> + Send + '_ {
        let arrival = lock(&self.admission).arrival();
        async move {
            let mut turn = self.turn.lock().await;
            let digest = order.digest();
            let wanted = self.wanted(&order);
            {
                let mut admission = lock(&self.admission);
                if !admission.is_current(arrival) {
                    return admission.report();
                }
                if let (Ok(Some((user, ip))), Some(serving)) = (wanted, &turn.serving)
                    && serving.login_user == user
                    && serving.listen_ip == ip
                {
                    admission.allow(arrival, &order.allowed_peers);
                    admission.ready(arrival, &serving.socket, &order.allowed_peers, digest);
                    return admission.report();
                }
                match wanted {
                    Ok(Some(_)) => {
                        admission.close(Status::Starting);
                        // In force already, so that a drop while Rex starts takes its peer out.
                        admission.allow(arrival, &order.allowed_peers);
                    }
                    Ok(None) => admission.close(Status::Off),
                    Err(_) => admission.close(Status::Failed),
                }
            }
            if let Some(mut serving) = turn.serving.take() {
                serving.accepting.shutdown().await;
            }
            let status = match wanted {
                Ok(Some((user, ip))) => match self.start(&mut turn, user, ip).await {
                    Ok((listener, socket)) => {
                        let mut admission = lock(&self.admission);
                        admission.ready(arrival, &socket, &order.allowed_peers, digest);
                        let mut accepting = JoinSet::new();
                        accepting.spawn(accept(
                            listener,
                            Arc::clone(&self.admission),
                            Arc::clone(&self.peer_of),
                        ));
                        turn.serving = Some(Serving {
                            login_user: user.to_owned(),
                            listen_ip: ip,
                            socket,
                            accepting,
                        });
                        return admission.report();
                    }
                    Err(status) => {
                        // The status already says that the Terminal does not serve.
                        let _ = self.stop(&mut turn).await;
                        status
                    }
                },
                Ok(None) => match self.stop(&mut turn).await {
                    Ok(()) => Status::Off,
                    Err(status) => status,
                },
                Err(why) => {
                    tracing::warn!(why, "refused a Remote Control Terminal order");
                    let _ = self.stop(&mut turn).await;
                    Status::Failed
                }
            };
            let mut admission = lock(&self.admission);
            admission.closed(arrival, status, digest);
            admission.report()
        }
    }

    /// [`wanted`], and refused too when the platform refuses its address.
    fn wanted<'a>(
        &self,
        order: &'a RemoteControlTerminalOrder,
    ) -> Result<Option<(&'a str, Ipv4Addr)>, &'static str> {
        let wanted = wanted(order)?;
        if let Some((_, ip)) = wanted {
            self.service.check_listen_ip(ip)?;
        }
        Ok(wanted)
    }

    /// Asks the agent to publish a fresh state report.
    pub fn want_report(&self) {
        self.report_wanted.notify_one();
    }

    /// Ends `peer`'s streams at once and refuses it for [`orbit_proto::remote_control::DROP_REFUSAL_SECS`], unless
    /// `scope` leaves the Terminal out.
    pub fn drop_peer(&self, peer: Ipv4Addr, scope: DropPeerScope) {
        match scope {
            DropPeerScope::All | DropPeerScope::Terminal => {
                if lock(&self.admission).drop_peer(peer) {
                    self.want_report();
                }
            }
            DropPeerScope::Host => {}
        }
    }

    /// The bus went away: open streams stay, and nobody new is admitted until an order arrives after it is back.
    pub fn bus_disconnected(&self) {
        lock(&self.admission).disconnected();
    }

    /// The bus is back: asks for a fresh report, which the Hub answers with the order in force.
    pub fn bus_connected(&self) {
        lock(&self.admission).connected();
        self.want_report();
    }

    /// Runs Rex as `user`, proves its socket and only then listens on `ip`.
    async fn start(
        &self,
        turn: &mut Turn,
        user: &str,
        ip: Ipv4Addr,
    ) -> Result<(TcpListener, Arc<Path>), Status> {
        if turn.rex.as_deref().is_some_and(|rex| rex != user) {
            self.stop(turn).await?;
        }
        turn.rex = Some(user.to_owned());
        match self.service.start(user).await {
            Ok(()) => {}
            Err(StartError::NotInstalled) => return Err(Status::NotInstalled),
            Err(StartError::Failed(err)) => return Err(failed("start Rex", &err)),
        }
        let socket = self
            .service
            .probe()
            .await
            .map_err(|err| failed("reach Rex's socket", &err))?;
        let listener = (self.bind)(ip).map_err(|err| failed("listen", &err))?;
        Ok((listener, socket.into()))
    }

    async fn stop(&self, turn: &mut Turn) -> Result<(), Status> {
        self.service
            .stop()
            .await
            .map_err(|err| failed("stop Rex", &err))?;
        turn.rex = None;
        Ok(())
    }
}

fn failed(step: &str, err: &io::Error) -> Status {
    tracing::warn!(step, %err, "the Remote Control Terminal failed");
    Status::Failed
}

fn lock(admission: &Mutex<Admission>) -> MutexGuard<'_, Admission> {
    admission.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The account and address `order` serves with, none when it is off, or why this node refuses it.
fn wanted(order: &RemoteControlTerminalOrder) -> Result<Option<(&str, Ipv4Addr)>, &'static str> {
    // Covers the account name and the unspecified address.
    order.validate()?;
    let (true, Some(user), Some(ip)) = (order.enabled, &order.login_user, order.listen_ip) else {
        return Ok(None);
    };
    if !ip.is_private() {
        return Err("a Terminal listens on a private address only");
    }
    Ok(Some((user, ip)))
}

fn listen(address: SocketAddrV4) -> io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    // The connections of the listener before may linger.
    socket.set_reuseaddr(true)?;
    socket.bind(address.into())?;
    socket.listen(BACKLOG)
}

/// Accepts until aborted, which also ends the streams.
async fn accept(listener: TcpListener, admission: Arc<Mutex<Admission>>, peer_of: PeerOf) {
    let mut streams = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            Some(_) = streams.join_next() => continue,
        };
        match accepted {
            // A connection that is not admitted closes here.
            Ok((stream, SocketAddr::V4(from))) => {
                if let Some((socket, ended)) = lock(&admission).admit(peer_of(from)) {
                    streams.spawn(relay(stream, socket, ended));
                }
            }
            Ok((_, SocketAddr::V6(_))) => {}
            Err(err) if AcceptFailure::of(&err) == AcceptFailure::Retry => {
                tokio::task::yield_now().await;
            }
            Err(err) => {
                tracing::warn!(%err, "the Remote Control Terminal cannot accept a connection");
                tokio::time::sleep(ACCEPT_BACKOFF).await;
            }
        }
    }
}

/// Copies both ways until either side ends or `ended` is cancelled.
async fn relay(mut peer: TcpStream, socket: Arc<Path>, ended: CancellationToken) {
    let copy = async {
        // Keystrokes must not wait for more.
        peer.set_nodelay(true)?;
        let mut rex = UnixStream::connect(&socket).await?;
        tokio::io::copy_bidirectional(&mut peer, &mut rex).await
    };
    tokio::select! {
        biased;
        () = ended.cancelled() => {}
        copied = copy => if let Err(err) = copied {
            tracing::debug!(%err, "a Remote Control Terminal stream ended");
        },
    }
}
