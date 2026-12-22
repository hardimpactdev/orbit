//! The host's I/O: the authenticated socket, one reader thread per client, the registry loop and
//! the host's own lifetime.
//!
//! - **Socket.** [`run`] binds under the caller's [`HostLock`], which the caller took before
//!   Chromium started and drops only after Chromium released its profile. On every way out,
//!   [`run`] stops accepting and removes the socket (only the one it bound) before it returns.
//! - **Handshakes.** An accept thread takes authenticated connections and reads each client's
//!   first frame on a thread of its own, so a slow or hostile client cannot stall the others. The
//!   host reads before it says anything ([`Connection::accept_preamble`]): a matching `HELLO`
//!   gets the host's `HELLO`, a mismatched one also the preamble's `SHUTDOWN`. A first-frame
//!   `SHUTDOWN` (`replaced`) from an authenticated client is acknowledged with `SHUTDOWN`
//!   (`host_exiting`, best effort) and shuts the host down, even when its sender already left.
//! - **Loop.** Each accepted client gets a reader thread that decodes [`ClientToHost`] messages.
//!   One loop owns the [`Registry`] and every client's send half: it applies messages in arrival
//!   order, drains backend events, paints frames, runs the timers and sends what the registry
//!   queued. A client whose connection fails is detached from its pages; the pages live on.
//! - **Bounded sends.** Replies, the registry's messages included, wait in one queue per client
//!   and go out after the pass applied its message, pumped the backend and painted, a message
//!   per client in turn. Every send has an absolute deadline ([`WRITE_TIMEOUT`]) and one pass
//!   sends for at most [`FLUSH_BUDGET`]; once less than a whole send is left, the rest waits for
//!   the next pass, which follows at once. A client whose send fails is dropped at its first
//!   failure, so a stalled client can hold up neither the others, nor the frames, nor a shutdown,
//!   nor the timers. On the way out the last messages and every `SHUTDOWN` share [`EXIT_BUDGET`],
//!   each send at most [`EXIT_WRITE_CAP`]; clients left when it runs out are closed without one.
//!   Chromium's close then fits well inside Commander's shutdown grace.
//! - **Ways out** ([`Exit`]), each with every page closed and the backend returned for its clean
//!   shutdown: `ShutdownHost`, a replacing client, `SIGTERM` ([`DaemonConfig::terminate_requested`]),
//!   the disconnect grace with no client, and the idle exit with clients but no page.
//! - **Timers.**
//!   - *Disconnect grace* ([`DaemonConfig::disconnect_grace`]): from the start until the first
//!     client and whenever the last client leaves; a client cancels it. While no client is
//!     connected the idle exit is off.
//!   - *Orphaned pages*: while clients are connected, a page with neither controller nor observer
//!     for the disconnect grace is closed ([`Registry::evict_orphans`]). The clock starts when the
//!     first client is back, so a returning client has the whole grace to attach.
//!   - *Idle exit* ([`DaemonConfig::idle_exit`]): clients connected and no page for that long
//!     ([`DEFAULT_IDLE_EXIT`], five minutes, unless the command line says otherwise).
//! - **Payload bounds.** Every message is bounded before it is encoded ([`crate::bounds`]): a
//!   page's oversized script result, CDP result or event, console line or dialog text never makes
//!   a send fail, so it never evicts the client.
//! - **Log.** Clients accepted, refused, gone and evicted, orphaned pages closed and the way out
//!   go to [`DaemonConfig::log`] ([`crate::lifelog`]), with categories, never payloads.

use crate::backend::PageBackend;
use crate::lifelog::{HostLog, ipc_error_summary};
use crate::registry::{ConnId, Outbound, Registry};
use conn_web::ipc::{Connection, FirstFrame, HostLock, IpcError, IpcServer, PeerRequirement};
use conn_web_proto::{ClientToHost, Hello, HostToClient, RejectReason, ShutdownReason};
use std::collections::{BTreeMap, VecDeque};
use std::os::fd::AsFd as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The disconnect grace when the command line names none.
pub const DEFAULT_DISCONNECT_GRACE: Duration = Duration::from_secs(20);
/// The idle exit when the command line names none: long enough that a web panel briefly out of
/// use does not cost a cold Chromium start.
pub const DEFAULT_IDLE_EXIT: Duration = Duration::from_secs(300);
/// The longest one message may take to send to one client, end to end.
pub const WRITE_TIMEOUT: Duration = Duration::from_millis(250);
/// The longest one pass of the loop spends sending.
pub const FLUSH_BUDGET: Duration = Duration::from_millis(500);
/// The longest the way out spends on its last messages and every client's `SHUTDOWN`, in all.
pub const EXIT_BUDGET: Duration = Duration::from_millis(400);
/// The longest one send may take on the way out, so one stalled client leaves the rest of
/// [`EXIT_BUDGET`] to the others.
const EXIT_WRITE_CAP: Duration = Duration::from_millis(50);

/// How the daemon runs.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    /// What a client must prove.
    pub requirement: PeerRequirement,
    /// This host's `HELLO`.
    pub hello: Hello,
    /// The time between paint passes.
    pub frame_interval: Duration,
    /// How long a client may take to send its first frame.
    pub handshake_timeout: Duration,
    /// How long the host lives with no client, and how long a page may stay unattached while
    /// clients are connected. `None` disables both.
    pub disconnect_grace: Option<Duration>,
    /// How long the host lives with clients connected but no page. `None` disables it.
    pub idle_exit: Option<Duration>,
    /// Polled on every pass; `true` shuts the host down as [`Exit::Terminated`] (the host's
    /// `SIGTERM` flag).
    pub terminate_requested: fn() -> bool,
    /// Where lifecycle lines go ([`crate::lifelog`]); disabled by default.
    pub log: HostLog,
}

impl DaemonConfig {
    /// A configuration with the default timers, a 16 ms frame interval, a 10 s handshake
    /// timeout and no termination flag.
    #[must_use]
    pub fn new(requirement: PeerRequirement, hello: Hello) -> Self {
        Self {
            requirement,
            hello,
            frame_interval: Duration::from_millis(16),
            handshake_timeout: Duration::from_secs(10),
            disconnect_grace: Some(DEFAULT_DISCONNECT_GRACE),
            idle_exit: Some(DEFAULT_IDLE_EXIT),
            terminate_requested: || false,
            log: HostLog::disabled(),
        }
    }
}

/// Why the daemon stopped.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The socket could not be bound.
    #[error("bind: {0}")]
    Bind(#[source] IpcError),
    /// The accept thread could not start.
    #[error("spawn: {0}")]
    Spawn(#[source] std::io::Error),
}

/// Why the daemon shut the host down. Every way out closes every page first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// A client sent `ShutdownHost`.
    ShutdownHost,
    /// A client replaced this host (a first-frame `SHUTDOWN`, `replaced`).
    Replaced,
    /// `SIGTERM` ([`DaemonConfig::terminate_requested`]).
    Terminated,
    /// No client for the disconnect grace.
    Orphaned,
    /// Clients but no page for the idle exit.
    Idle,
}

impl Exit {
    /// The log's label for this exit.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ShutdownHost => "shutdown_host",
            Self::Replaced => "replaced",
            Self::Terminated => "terminated",
            Self::Orphaned => "orphaned",
            Self::Idle => "idle",
        }
    }

    /// The `SHUTDOWN` reason the remaining clients get.
    fn reason(self) -> ShutdownReason {
        match self {
            Self::Replaced => ShutdownReason::Replaced,
            Self::ShutdownHost | Self::Terminated | Self::Orphaned | Self::Idle => {
                ShutdownReason::HostExiting
            }
        }
    }
}

/// What [`run`] hands back: the backend, every page closed, for its own shutdown, and how the
/// daemon ended.
#[derive(Debug)]
pub struct Stopped<B> {
    /// The backend.
    pub backend: B,
    /// Why the daemon stopped, or why it never served.
    pub result: Result<Exit, DaemonError>,
}

enum Event {
    Connected(Connection),
    Message(ConnId, ClientToHost),
    Malformed(ConnId),
    /// A client's connection ended; why, as a transport error category.
    Gone(ConnId, String),
    Replaced,
}

/// Binds the socket under `lock` and serves clients until one of the ways out ([`Exit`]).
/// `ready` runs once the socket accepts connections. Before it returns, the socket is closed and
/// removed; the lock stays the caller's, to drop after the backend shut down. The backend comes
/// back on every path, also when binding failed.
pub fn run<B: PageBackend>(
    config: &DaemonConfig,
    lock: &HostLock,
    backend: B,
    ready: impl FnOnce(),
) -> Stopped<B> {
    let server = match IpcServer::bind_with_lock(lock, config.requirement.clone()) {
        Ok(server) => server,
        Err(err) => {
            return Stopped {
                backend,
                result: Err(DaemonError::Bind(err)),
            };
        }
    };
    let (tx, rx) = mpsc::channel::<Event>();
    let stop = Arc::new(AtomicBool::new(false));
    let acceptor = match spawn_acceptor(server, config, tx.clone(), Arc::clone(&stop)) {
        Ok(acceptor) => acceptor,
        // The server went down with the thread that never started: its socket is gone.
        Err(err) => {
            return Stopped {
                backend,
                result: Err(err),
            };
        }
    };
    ready();

    let log = &config.log;
    let mut registry = Registry::new(backend);
    registry.set_log(log.clone());
    let mut clients: BTreeMap<ConnId, Connection> = BTreeMap::new();
    let mut outbox = Outbox::default();
    let mut timers = Timers::new(config, Instant::now());
    let mut next_conn: ConnId = 1;
    let mut next_paint = Instant::now();
    let exit = loop {
        let wait_until = timers
            .next_deadline(&registry, clients.len())
            .map_or(next_paint, |deadline| deadline.min(next_paint));
        // Messages a pass deferred go out on the very next one.
        let wait = if outbox.is_empty() {
            wait_until.saturating_duration_since(Instant::now())
        } else {
            Duration::ZERO
        };
        let mut exit = None;
        match rx.recv_timeout(wait) {
            Ok(Event::Connected(conn)) => {
                let id = next_conn;
                next_conn += 1;
                let pid = conn.peer().pid;
                match conn.try_clone() {
                    Ok(reader) => {
                        spawn_reader(id, reader, tx.clone());
                        clients.insert(id, conn);
                        log.line(format_args!("client_accepted conn_id={id} pid={pid}"));
                    }
                    Err(err) => {
                        log.line(format_args!(
                            "client_refused pid={pid} reason={}",
                            ipc_error_summary(&err)
                        ));
                        eprintln!("conn-cef-host: client {id}: {err}");
                    }
                }
            }
            Ok(Event::Message(id, message)) => {
                if clients.contains_key(&id) {
                    registry.handle(id, message);
                }
            }
            Ok(Event::Malformed(id)) => {
                if clients.contains_key(&id) {
                    // Behind what the registry already queued for this client: its order holds.
                    outbox.collect(&mut registry);
                    outbox.push(Outbound {
                        to: id,
                        message: HostToClient::Rejected {
                            request: None,
                            page: None,
                            reason: RejectReason::InvalidArgument,
                        },
                        fd: None,
                    });
                }
            }
            Ok(Event::Gone(id, reason)) => {
                if let Some(conn) = clients.remove(&id) {
                    log.line(format_args!(
                        "client_gone conn_id={id} pid={} reason={reason}",
                        conn.peer().pid
                    ));
                    outbox.forget(id);
                    registry.disconnected(id);
                }
            }
            Ok(Event::Replaced) => exit = Some(Exit::Replaced),
            Err(RecvTimeoutError::Timeout) => {}
            // The loop itself holds a sender: this cannot happen, but it would mean no client
            // can ever reach the host again.
            Err(RecvTimeoutError::Disconnected) => exit = Some(Exit::Terminated),
        }
        if (config.terminate_requested)() {
            exit = exit.or(Some(Exit::Terminated));
        }
        registry.pump_backend();
        if Instant::now() >= next_paint {
            registry.paint();
            next_paint = Instant::now() + config.frame_interval;
        }
        if let Some(fired) = timers.tick(&mut registry, clients.len(), Instant::now()) {
            exit = exit.or(Some(fired));
        }
        if registry.is_shutting_down() {
            exit = exit.or(Some(Exit::ShutdownHost));
        }
        if let Some(exit) = exit {
            break exit;
        }
        flush(
            &mut registry,
            &mut clients,
            &mut outbox,
            Instant::now() + FLUSH_BUDGET,
            log,
        );
    };
    log.line(format_args!(
        "exiting reason={} pages={} clients={}",
        exit.label(),
        registry.page_count(),
        clients.len()
    ));

    // No new client from here on; the acceptor notices within its poll interval.
    stop.store(true, Ordering::Release);
    if !registry.is_shutting_down() {
        registry.shut_down();
    }
    let deadline = Instant::now() + EXIT_BUDGET;
    drain_for_exit(&mut registry, &mut clients, &mut outbox, deadline, log);
    say_goodbye(std::mem::take(&mut clients), exit.reason(), deadline);
    // Dropping the server stops accepting and removes the socket, under the caller's lock.
    let _ = acceptor.join();
    Stopped {
        backend: registry.into_backend(),
        result: Ok(exit),
    }
}

/// Sends every client `SHUTDOWN` with `reason` and closes it, one after the other, all by
/// `deadline`: each gets at most [`EXIT_WRITE_CAP`], and once the deadline passed the rest close
/// without a word.
fn say_goodbye(clients: BTreeMap<ConnId, Connection>, reason: ShutdownReason, deadline: Instant) {
    for (_, conn) in clients {
        conn.close_until(reason, deadline.min(Instant::now() + EXIT_WRITE_CAP));
    }
}

/// The host's timers (see the module docs).
#[derive(Debug)]
struct Timers {
    grace: Option<Duration>,
    idle: Option<Duration>,
    /// Since when no client is connected; `None` while one is.
    alone_since: Option<Instant>,
    /// Since when clients are connected but no page exists.
    idle_since: Option<Instant>,
    log: HostLog,
}

impl Timers {
    fn new(config: &DaemonConfig, started: Instant) -> Self {
        Self {
            grace: config.disconnect_grace.filter(|d| !d.is_zero()),
            idle: config.idle_exit.filter(|d| !d.is_zero()),
            alone_since: Some(started),
            idle_since: None,
            log: config.log.clone(),
        }
    }

    /// Advances the timers to `now`: closes orphaned pages and returns the exit that is due.
    fn tick<B: PageBackend>(
        &mut self,
        registry: &mut Registry<B>,
        clients: usize,
        now: Instant,
    ) -> Option<Exit> {
        if clients == 0 {
            let since = *self.alone_since.get_or_insert(now);
            // Nobody can attach a page now: its clock waits for the next client, and with it
            // the idle exit.
            self.idle_since = None;
            registry.reset_orphan_clocks();
            return self
                .grace
                .is_some_and(|grace| now.duration_since(since) >= grace)
                .then_some(Exit::Orphaned);
        }
        self.alone_since = None;
        if let Some(grace) = self.grace {
            for page in registry.evict_orphans(now, grace) {
                self.log
                    .line(format_args!("orphan_evicted page_id={}", page.0));
                eprintln!(
                    "conn-cef-host: page {} was unattached for {grace:?}; closed",
                    page.0
                );
            }
        }
        if registry.page_count() > 0 {
            self.idle_since = None;
            return None;
        }
        let since = *self.idle_since.get_or_insert(now);
        self.idle
            .is_some_and(|idle| now.duration_since(since) >= idle)
            .then_some(Exit::Idle)
    }

    /// When the next timer is due, if one runs.
    fn next_deadline<B: PageBackend>(
        &self,
        registry: &Registry<B>,
        clients: usize,
    ) -> Option<Instant> {
        if clients == 0 {
            return self
                .alone_since
                .zip(self.grace)
                .map(|(since, grace)| since + grace);
        }
        let orphan = self
            .grace
            .and_then(|grace| registry.next_orphan_deadline(grace));
        let idle = self
            .idle_since
            .zip(self.idle)
            .map(|(since, idle)| since + idle);
        match (orphan, idle) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// What waits to be sent: one first-in, first-out queue per client, drained in turns.
#[derive(Default)]
struct Outbox {
    queues: BTreeMap<ConnId, VecDeque<Outbound>>,
}

impl Outbox {
    fn push(&mut self, message: Outbound) {
        self.queues
            .entry(message.to)
            .or_default()
            .push_back(message);
    }

    /// Moves what the registry queued behind what already waits.
    fn collect<B: PageBackend>(&mut self, registry: &mut Registry<B>) {
        for message in registry.take_outbound() {
            self.push(message);
        }
    }

    /// Discards everything queued for `id`.
    fn forget(&mut self, id: ConnId) {
        self.queues.remove(&id);
    }

    fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    /// One message from each client with something queued, in client order.
    fn take_round(&mut self) -> Vec<Outbound> {
        let mut round = Vec::with_capacity(self.queues.len());
        self.queues.retain(|_, queue| {
            if let Some(message) = queue.pop_front() {
                round.push(message);
            }
            !queue.is_empty()
        });
        round
    }

    /// Puts `message` back at the front of its client's queue.
    fn put_back(&mut self, message: Outbound) {
        self.queues
            .entry(message.to)
            .or_default()
            .push_front(message);
    }
}

/// Drops client `id` at once: closes its connection (its reader then ends), discards what waits
/// for it and detaches it from its pages. What the detach queues for the others is sent later.
fn evict<B: PageBackend>(
    registry: &mut Registry<B>,
    clients: &mut BTreeMap<ConnId, Connection>,
    outbox: &mut Outbox,
    id: ConnId,
    (log, reason): (&HostLog, &str),
) {
    outbox.forget(id);
    if let Some(conn) = clients.remove(&id) {
        log.line(format_args!(
            "client_evicted conn_id={id} pid={} reason={reason}",
            conn.peer().pid
        ));
        conn.shutdown();
        registry.disconnected(id);
    }
}

/// Sends what waits, a message per client in turn, by `deadline` in all. Every send gets the
/// whole [`WRITE_TIMEOUT`]: once less than that is left, the pass stops and the rest waits for
/// the next one, so a short remainder never drops a healthy client. A client whose send fails is
/// dropped at its first failure, and nothing more is sent to it.
fn flush<B: PageBackend>(
    registry: &mut Registry<B>,
    clients: &mut BTreeMap<ConnId, Connection>,
    outbox: &mut Outbox,
    deadline: Instant,
    log: &HostLog,
) {
    loop {
        outbox.collect(registry);
        if outbox.is_empty() {
            return;
        }
        let mut round = outbox.take_round().into_iter();
        while let Some(message) = round.next() {
            if deadline.saturating_duration_since(Instant::now()) < WRITE_TIMEOUT {
                // Untouched: back to the front of their queues, in their order.
                for message in std::iter::once(message).chain(round).rev() {
                    outbox.put_back(message);
                }
                return;
            }
            send_or_evict(
                registry,
                clients,
                outbox,
                message,
                Instant::now() + WRITE_TIMEOUT,
                log,
            );
        }
    }
}

/// Sends what waits on the way out, by `deadline`: there is no next pass to defer to, so each
/// send gets what is left, at most [`EXIT_WRITE_CAP`], and at the deadline the rest is dropped.
fn drain_for_exit<B: PageBackend>(
    registry: &mut Registry<B>,
    clients: &mut BTreeMap<ConnId, Connection>,
    outbox: &mut Outbox,
    deadline: Instant,
    log: &HostLog,
) {
    loop {
        outbox.collect(registry);
        if outbox.is_empty() {
            return;
        }
        for message in outbox.take_round() {
            let now = Instant::now();
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                return;
            }
            send_or_evict(
                registry,
                clients,
                outbox,
                message,
                now + left.min(EXIT_WRITE_CAP),
                log,
            );
        }
    }
}

/// Sends `message` by `until`, bounded first ([`crate::bounds::bound`]); a client gone already
/// gets nothing, one whose send fails is evicted.
fn send_or_evict<B: PageBackend>(
    registry: &mut Registry<B>,
    clients: &mut BTreeMap<ConnId, Connection>,
    outbox: &mut Outbox,
    message: Outbound,
    until: Instant,
    log: &HostLog,
) {
    let Outbound { to, message, fd } = message;
    let Some(conn) = clients.get_mut(&to) else {
        outbox.forget(to);
        return;
    };
    let message = crate::bounds::bound(message);
    let fd = fd.as_ref().map(|fd| fd.as_fd());
    if let Err(err) = conn.send_message_until(&message, fd, until) {
        let reason = ipc_error_summary(&err);
        evict(registry, clients, outbox, to, (log, &reason));
    }
}

fn spawn_acceptor(
    server: IpcServer,
    config: &DaemonConfig,
    tx: Sender<Event>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, DaemonError> {
    let hello = config.hello.clone();
    let timeout = config.handshake_timeout;
    let log = config.log.clone();
    std::thread::Builder::new()
        .name("conn-cef-host-accept".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match server.accept_timeout(Duration::from_millis(50)) {
                    Ok(conn) => {
                        let (tx, hello, log) = (tx.clone(), hello.clone(), log.clone());
                        std::thread::spawn(move || handshake(conn, &hello, timeout, &tx, &log));
                    }
                    Err(IpcError::Io(err)) if err.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(err) => {
                        log.line(format_args!(
                            "client_refused reason={}",
                            ipc_error_summary(&err)
                        ));
                        eprintln!("conn-cef-host: refused a client: {err}");
                    }
                }
            }
            // Dropping the server stops accepting and removes the socket file.
        })
        .map_err(DaemonError::Spawn)
}

fn handshake(
    mut conn: Connection,
    hello: &Hello,
    timeout: Duration,
    tx: &Sender<Event>,
    log: &HostLog,
) {
    let pid = conn.peer().pid;
    match conn.accept_preamble(hello, timeout) {
        Ok(FirstFrame::Hello) => {
            let _ = tx.send(Event::Connected(conn));
        }
        Ok(FirstFrame::Shutdown(ShutdownReason::Replaced)) => {
            log.line(format_args!("client_replaces_host pid={pid}"));
            eprintln!("conn-cef-host: pid {pid} replaces this host");
            // Best effort: the sender may be gone already.
            conn.close_until(ShutdownReason::HostExiting, Instant::now() + WRITE_TIMEOUT);
            let _ = tx.send(Event::Replaced);
        }
        Ok(FirstFrame::Shutdown(reason)) => {
            log.line(format_args!(
                "client_refused pid={pid} reason=first_frame_shutdown"
            ));
            eprintln!("conn-cef-host: pid {pid} sent SHUTDOWN ({reason:?}) instead of HELLO");
            conn.shutdown();
        }
        Err(err) => {
            log.line(format_args!(
                "client_refused pid={pid} reason={}",
                ipc_error_summary(&err)
            ));
            eprintln!("conn-cef-host: handshake with pid {pid} failed: {err}");
            conn.shutdown();
        }
    }
}

fn spawn_reader(id: ConnId, mut conn: Connection, tx: Sender<Event>) {
    std::thread::spawn(move || {
        loop {
            match conn.recv() {
                Ok(received) => {
                    // Clients never send descriptors; one that does is dropped with the message.
                    let event = match (
                        received.fd,
                        conn_web_proto::decode::<ClientToHost>(&received.payload),
                    ) {
                        (None, Ok(message)) => Event::Message(id, message),
                        _ => Event::Malformed(id),
                    };
                    if tx.send(event).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Event::Gone(id, ipc_error_summary(&err)));
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stub::StubBackend;
    use conn_web_proto::{PageId, PagePolicy, Preamble, ProfileSelector, RequestId, Role};

    const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";

    fn config(grace_ms: u64, idle_ms: u64) -> DaemonConfig {
        let mut config = DaemonConfig::new(PeerRequirement::SameUser, Hello::new(ARCHIVE, "dev"));
        config.disconnect_grace = Some(Duration::from_millis(grace_ms));
        config.idle_exit = Some(Duration::from_millis(idle_ms));
        config
    }

    fn create(registry: &mut Registry<StubBackend>, conn: ConnId) {
        registry.handle(
            conn,
            ClientToHost::CreatePage {
                request: RequestId(1),
                url: "https://a.test/".into(),
                profile: ProfileSelector::Shared,
                policy: PagePolicy::default(),
                width: 32,
                height: 16,
                scale_milli: 2000,
            },
        );
        registry.pump_backend();
        drop(registry.take_outbound());
    }

    #[test]
    fn a_connected_host_waits_five_minutes_without_pages_by_default() {
        assert_eq!(DEFAULT_IDLE_EXIT, Duration::from_secs(300));
        assert_eq!(DEFAULT_DISCONNECT_GRACE, Duration::from_secs(20));
        let config = DaemonConfig::new(PeerRequirement::SameUser, Hello::new(ARCHIVE, "dev"));
        assert_eq!(config.idle_exit, Some(DEFAULT_IDLE_EXIT));
        assert!(!config.log.is_enabled(), "no log unless asked");
        let t0 = Instant::now();
        let mut registry = Registry::new(StubBackend::new());
        let mut timers = Timers::new(&config, t0);
        assert_eq!(timers.tick(&mut registry, 1, t0), None);
        assert_eq!(
            timers.tick(&mut registry, 1, t0 + Duration::from_secs(60)),
            None
        );
        assert_eq!(
            timers.tick(&mut registry, 1, t0 + Duration::from_secs(299)),
            None
        );
        assert_eq!(
            timers.tick(&mut registry, 1, t0 + Duration::from_secs(300)),
            Some(Exit::Idle)
        );
    }

    #[test]
    fn disabling_idle_exit_keeps_an_empty_host_until_the_last_client_disconnects() {
        let mut config = DaemonConfig::new(PeerRequirement::SameUser, Hello::new(ARCHIVE, "dev"));
        config.idle_exit = None;
        let mut registry = Registry::new(StubBackend::new());
        let start = Instant::now();
        let mut timers = Timers::new(&config, start);
        assert_eq!(timers.tick(&mut registry, 1, start), None);
        let later = start + Duration::from_secs(3600);
        assert_eq!(timers.tick(&mut registry, 1, later), None);
        assert_eq!(timers.next_deadline(&registry, 1), None);
        assert_eq!(timers.tick(&mut registry, 0, later), None);
        let deadline = later + DEFAULT_DISCONNECT_GRACE;
        assert_eq!(timers.next_deadline(&registry, 0), Some(deadline));
        assert_eq!(
            timers.tick(&mut registry, 0, deadline),
            Some(Exit::Orphaned)
        );
    }

    #[test]
    fn the_disconnect_grace_runs_from_the_start_and_a_client_cancels_it() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut registry = Registry::new(StubBackend::new());
        let mut timers = Timers::new(&config(400, 100), t0);
        assert_eq!(timers.next_deadline(&registry, 0), Some(t0 + ms(400)));
        assert_eq!(timers.tick(&mut registry, 0, t0 + ms(399)), None);
        // A client cancels it.
        assert_eq!(timers.tick(&mut registry, 1, t0 + ms(399)), None);
        create(&mut registry, 1);
        assert_eq!(
            timers.tick(&mut registry, 1, t0 + ms(5_000)),
            None,
            "served"
        );
        // The last client leaves: a fresh grace.
        let left = t0 + ms(6_000);
        assert_eq!(timers.tick(&mut registry, 0, left), None);
        assert_eq!(timers.next_deadline(&registry, 0), Some(left + ms(400)));
        assert_eq!(timers.tick(&mut registry, 0, left + ms(399)), None);
        assert_eq!(
            timers.tick(&mut registry, 0, left + ms(400)),
            Some(Exit::Orphaned)
        );
        // Turned off, it never fires.
        let mut off = Timers::new(&config(0, 0), t0);
        assert_eq!(off.next_deadline(&registry, 0), None);
        assert_eq!(off.tick(&mut registry, 0, t0 + ms(3_600_000)), None);
    }

    #[test]
    fn the_idle_exit_waits_for_a_client_and_fires_with_no_page() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut registry = Registry::new(StubBackend::new());
        let mut timers = Timers::new(&config(10_000, 100), t0);
        // No client and no page: only the grace runs.
        assert_eq!(timers.tick(&mut registry, 0, t0 + ms(5_000)), None);
        assert_eq!(timers.next_deadline(&registry, 0), Some(t0 + ms(10_000)));
        // A client and no page: the idle clock starts.
        let connected = t0 + ms(5_000);
        assert_eq!(timers.tick(&mut registry, 1, connected), None);
        assert_eq!(
            timers.next_deadline(&registry, 1),
            Some(connected + ms(100))
        );
        // A page stops it.
        create(&mut registry, 1);
        assert_eq!(timers.tick(&mut registry, 1, connected + ms(99)), None);
        assert_eq!(timers.tick(&mut registry, 1, connected + ms(1_000)), None);
        // The pages go away; it starts again and fires.
        registry.shut_down();
        drop(registry.take_outbound());
        let empty = connected + ms(2_000);
        assert_eq!(timers.tick(&mut registry, 1, empty), None);
        assert_eq!(
            timers.tick(&mut registry, 1, empty + ms(100)),
            Some(Exit::Idle)
        );
        // Everyone leaves before it fires: the idle exit is off while alone.
        let mut timers = Timers::new(&config(10_000, 100), t0);
        let mut registry = Registry::new(StubBackend::new());
        assert_eq!(timers.tick(&mut registry, 1, t0), None);
        assert_eq!(timers.tick(&mut registry, 0, t0 + ms(50)), None);
        assert_eq!(
            timers.tick(&mut registry, 0, t0 + ms(5_000)),
            None,
            "suppressed while disconnected"
        );
    }

    #[test]
    fn orphan_eviction_runs_only_while_clients_are_connected() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut registry = Registry::new(StubBackend::new());
        let mut timers = Timers::new(&config(400, 0), t0);
        create(&mut registry, 1);
        registry.disconnected(1);
        drop(registry.take_outbound());
        // Two clients are connected; the page's clock starts.
        assert_eq!(timers.tick(&mut registry, 2, t0), None);
        assert_eq!(timers.next_deadline(&registry, 2), Some(t0 + ms(400)));
        // Everyone leaves: the page clock stops, only the host's grace runs.
        assert_eq!(timers.tick(&mut registry, 0, t0 + ms(300)), None);
        assert_eq!(timers.next_deadline(&registry, 0), Some(t0 + ms(700)));
        // A client returns: a whole grace to attach.
        let back = t0 + ms(600);
        assert_eq!(timers.tick(&mut registry, 1, back), None);
        assert_eq!(timers.tick(&mut registry, 1, back + ms(399)), None);
        assert_eq!(registry.page_count(), 1);
        assert_eq!(timers.tick(&mut registry, 1, back + ms(400)), None);
        assert_eq!(registry.page_count(), 0, "evicted");
    }

    /// Connected pairs through a real socket, the host ends returned.
    fn host_ends(
        dir: &std::path::Path,
        count: usize,
    ) -> (IpcServer, Vec<Connection>, Vec<Connection>) {
        let server = IpcServer::bind(dir, PeerRequirement::SameUser).expect("bind");
        let mut hosts = Vec::new();
        let mut clients = Vec::new();
        for _ in 0..count {
            std::thread::scope(|scope| {
                let accept = scope.spawn(|| server.accept_timeout(Duration::from_secs(10)));
                let client =
                    conn_web::ipc::connect(dir, &PeerRequirement::SameUser).expect("connect");
                hosts.push(accept.join().expect("accept thread").expect("accept"));
                clients.push(client);
            });
        }
        (server, hosts, clients)
    }

    #[test]
    fn the_goodbye_shares_one_budget_across_stalled_clients() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_server, hosts, _clients) = host_ends(&root.path().join("ns"), 5);
        // Fill each client's socket: nobody reads, so a `SHUTDOWN` cannot fit.
        let mut stalled = BTreeMap::new();
        for (id, mut host) in (1..).zip(hosts) {
            stall(&mut host);
            stalled.insert(id, host);
        }
        let started = Instant::now();
        say_goodbye(stalled, ShutdownReason::HostExiting, started + EXIT_BUDGET);
        let took = started.elapsed();
        assert!(
            took < EXIT_BUDGET + Duration::from_millis(100),
            "five stalled clients took {took:?}, not 5 x {WRITE_TIMEOUT:?}"
        );
    }

    /// Fills `host`'s way to its client, whose end never reads, until not one byte more fits.
    /// Raw non-blocking writes on a duplicate of its socket: a framed send cut by a deadline
    /// would poison `host` (`IpcError::Poisoned`), and the stall must leave it a live connection
    /// that is merely full.
    fn stall(host: &mut Connection) {
        use std::io::Write as _;
        let mut raw = std::os::unix::net::UnixStream::from(
            host.as_fd().try_clone_to_owned().expect("dup the socket"),
        );
        // The flag is the socket's, shared with `host`: set back before returning.
        raw.set_nonblocking(true).expect("non-blocking");
        for size in [64 * 1024, 4096, 256, 1] {
            let chunk = vec![0u8; size];
            while raw.write(&chunk).is_ok_and(|written| written > 0) {}
        }
        raw.set_nonblocking(false).expect("blocking again");
        assert!(!host.is_poisoned(), "a full connection, not a cut one");
    }

    /// Client `conn` creates a page and is its controller; returns the page.
    fn create_page(registry: &mut Registry<StubBackend>, conn: ConnId) -> PageId {
        registry.handle(
            conn,
            ClientToHost::CreatePage {
                request: RequestId(1),
                url: "https://a.test/".into(),
                profile: ProfileSelector::Shared,
                policy: PagePolicy::default(),
                width: 32,
                height: 16,
                scale_milli: 2000,
            },
        );
        registry.pump_backend();
        registry
            .take_outbound()
            .into_iter()
            .find_map(|out| match out.message {
                HostToClient::Attached { snapshot, .. } => Some(snapshot.page),
                _ => None,
            })
            .expect("attached")
    }

    fn observe(registry: &mut Registry<StubBackend>, conn: ConnId, page: PageId) {
        registry.handle(
            conn,
            ClientToHost::Attach {
                request: RequestId(2),
                page,
                role: Role::Observer,
            },
        );
        registry.pump_backend();
        drop(registry.take_outbound());
    }

    fn rejected(to: ConnId, request: u64) -> Outbound {
        Outbound {
            to,
            message: HostToClient::Rejected {
                request: Some(RequestId(request)),
                page: None,
                reason: RejectReason::InvalidArgument,
            },
            fd: None,
        }
    }

    /// What a client end received: host messages, or the preamble's `SHUTDOWN` reason.
    #[derive(Debug, PartialEq)]
    enum Got {
        Message(HostToClient),
        Shutdown(ShutdownReason),
    }

    /// Everything `client` can read within `wait`, until the host closes it.
    fn read_all(client: &mut Connection, wait: Duration) -> Vec<Got> {
        let deadline = Instant::now() + wait;
        let mut got = Vec::new();
        while let Ok(received) = client.recv_limited(conn_web::ipc::ReadLimit::new(deadline, None))
        {
            match conn_web_proto::decode::<HostToClient>(&received.payload) {
                Ok(message) => got.push(Got::Message(message)),
                Err(_) => match conn_web_proto::decode::<Preamble>(&received.payload) {
                    Ok(Preamble::Shutdown { reason }) => got.push(Got::Shutdown(reason)),
                    other => panic!("unexpected frame: {other:?}"),
                },
            }
        }
        got
    }

    #[test]
    fn a_short_remainder_defers_healthy_replies_and_eviction_notices_to_the_next_pass() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_server, hosts, mut ends) = host_ends(&root.path().join("ns"), 3);
        let mut clients: BTreeMap<ConnId, Connection> = (1..).zip(hosts).collect();
        // Client 1 controls a page client 2 watches; client 1 never reads.
        let mut registry = Registry::new(StubBackend::new());
        let page = create_page(&mut registry, 1);
        observe(&mut registry, 2, page);
        stall(clients.get_mut(&1).expect("client 1"));
        let mut outbox = Outbox::default();
        for message in [
            rejected(1, 10),
            rejected(2, 20),
            rejected(2, 21),
            rejected(3, 30),
        ] {
            outbox.push(message);
        }

        // Client 1's turn comes first and takes a whole send; less than one is left after it.
        let started = Instant::now();
        flush(
            &mut registry,
            &mut clients,
            &mut outbox,
            started + FLUSH_BUDGET,
            &HostLog::disabled(),
        );
        let took = started.elapsed();
        assert!(took >= WRITE_TIMEOUT, "the stalled send ran out: {took:?}");
        assert!(took < FLUSH_BUDGET, "within the pass's budget: {took:?}");
        assert!(!clients.contains_key(&1), "the stalled client is gone");
        assert!(
            clients.contains_key(&2) && clients.contains_key(&3),
            "a short remainder evicts no healthy client"
        );
        assert!(
            !outbox.is_empty(),
            "the healthy replies wait for the next pass"
        );
        assert!(
            read_all(&mut ends[1], Duration::from_millis(50)).is_empty(),
            "nothing reached client 2 yet"
        );

        // The next pass sends everything, each client's messages in order, the eviction's
        // snapshot behind client 2's replies.
        flush(
            &mut registry,
            &mut clients,
            &mut outbox,
            Instant::now() + FLUSH_BUDGET,
            &HostLog::disabled(),
        );
        assert!(outbox.is_empty());
        assert!(registry.take_outbound().is_empty());
        let two = read_all(&mut ends[1], Duration::from_millis(200));
        assert_eq!(two.len(), 3, "{two:?}");
        assert_eq!(two[0], Got::Message(rejected(2, 20).message));
        assert_eq!(two[1], Got::Message(rejected(2, 21).message));
        assert!(
            matches!(&two[2], Got::Message(HostToClient::Snapshot(s)) if s.page == page),
            "the eviction's notice: {two:?}"
        );
        let three = read_all(&mut ends[2], Duration::from_millis(200));
        assert_eq!(three, vec![Got::Message(rejected(3, 30).message)]);
    }

    #[test]
    fn the_exit_drain_sends_page_closed_before_shutdown_despite_stalled_clients() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_server, hosts, mut ends) = host_ends(&root.path().join("ns"), 4);
        let mut clients: BTreeMap<ConnId, Connection> = (1..).zip(hosts).collect();
        // Clients 1 and 3 never read; 2 and 4 do. All four watch or control the page.
        let mut registry = Registry::new(StubBackend::new());
        let page = create_page(&mut registry, 2);
        for conn in [1, 3, 4] {
            observe(&mut registry, conn, page);
        }
        stall(clients.get_mut(&1).expect("client 1"));
        stall(clients.get_mut(&3).expect("client 3"));
        let mut outbox = Outbox::default();

        let started = Instant::now();
        registry.shut_down();
        let deadline = started + EXIT_BUDGET;
        drain_for_exit(
            &mut registry,
            &mut clients,
            &mut outbox,
            deadline,
            &HostLog::disabled(),
        );
        say_goodbye(
            std::mem::take(&mut clients),
            ShutdownReason::HostExiting,
            deadline,
        );
        let took = started.elapsed();
        assert!(
            took < EXIT_BUDGET + Duration::from_millis(50),
            "the way out is bounded: {took:?}"
        );
        for end in [1, 3] {
            let got = read_all(&mut ends[end], Duration::from_millis(500));
            let closed = got
                .iter()
                .position(|g| matches!(g, Got::Message(HostToClient::PageClosed { page: p, .. }) if *p == page));
            let shutdown = got
                .iter()
                .position(|g| *g == Got::Shutdown(ShutdownReason::HostExiting));
            assert!(
                matches!((closed, shutdown), (Some(c), Some(s)) if c < s),
                "client {}: PageClosed, then SHUTDOWN: {got:?}",
                end + 1
            );
            assert_eq!(shutdown, Some(got.len() - 1), "SHUTDOWN is last");
        }
    }
}
