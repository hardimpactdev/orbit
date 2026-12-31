//! The service process: one authenticated Unix socket for its shell (Conn) and one HTTP
//! bridge per session.
//!
//! - **Threads.** A blocking acceptor thread takes connections ([`IpcServer::accept_raw`]),
//!   authenticates them and reads the frozen preamble. Each admitted shell gets a reader thread
//!   and a writer thread. Everything they see goes to one Tokio task, the core, which owns the
//!   session table ([`ServiceState`]) and the HTTP bridges.
//! - **Fencing.** Each admitted shell supersedes the one before it, which is disconnected; every
//!   event carries its shell's [`ShellGeneration`] and the core drops what is not the active
//!   generation's.
//! - **Back-pressure.** The core never waits for a shell: replies go to a bounded queue
//!   ([`OUTBOUND_QUEUE`]) that the writer thread drains, each message written by an absolute
//!   [`WRITE_TIMEOUT`]. A full queue or a write past its deadline evicts that shell; its
//!   sessions start their disconnect grace and the service keeps serving. Only an
//!   `ApiResponseObserved` notice that finds the queue full is dropped instead: it is advisory,
//!   and a burst of page traffic must never evict a shell that reads.
//! - **Forwarding.** A page's `/conn/*` request goes to the shell attached to its session. While
//!   none is, it waits in the session's FIFO grace queue ([`RelayLimits`]) with the upstream and
//!   context keys it was made under; `AttachSession` re-checks the page's grant and both keys
//!   (`403`, `409 context_changed`) before it dispatches the queue. A dispatched request moves
//!   into the active shell's in-flight table before it is written, and is never sent twice: when
//!   that shell goes away (disconnect, supersession, a stalled writer) the page gets
//!   `503 shell_detached_in_flight`, and when a connected shell does not answer in time,
//!   `504 shell_reply_timeout` (a late answer is dropped).
//! - **MCP and Nodes.** A session holding the bridge switch gets an MCP host; one whose trusted
//!   registration binds an Orbit route at a mounted origin also gets the Nodes relay. Both
//!   follow the configuration: losing the switch, the store, the route or the origin tears them
//!   down, and a new context or upstream key, or new navigation metadata (page, document,
//!   navigation sequence or host incarnation) revokes the Nodes selection in the same handler
//!   that records it. When no shell holds a
//!   session its MCP editor is hidden and a previewed legacy assignment is forgotten; the
//!   attaching shell's configuration is authoritative again. MCP servers and a paired broker
//!   connection otherwise outlive the shell. Closing a session (`CloseSession`, its grace
//!   running out, or the exit) fences its MCP host and stops its servers in parallel, bounded by
//!   [`MCP_TEARDOWN`].
//! - **Exit.** On `ShutdownService`, a first-frame `SHUTDOWN` (`replaced`), `SIGTERM`, or no
//!   session for the idle timeout, the core closes every bridge, tells the shell
//!   `ServiceExiting`, stops every MCP server (bounded), and returns; [`run`] then stops the
//!   acceptor and removes the socket. The runtime is shut down with a bound, so a store operation
//!   blocked on another process's file lock never holds the exit. The caller drops the lock
//!   last.

use crate::channel::channel_name;
use crate::http::{BridgeServer, HttpLimits, validate_config};
use crate::lifelog::{ErrorCategory, LostReason, ServiceLog};
use crate::mcp::McpHost;
use crate::nodes::Relay;
use crate::overrides::NodesOverrides;
use crate::relay::{Capture, ForwardFailure, ForwardResult, RelayEvent, RelayLimits, RelayShared};
use crate::sse;
use crate::state::{ServiceState, SessionEntry, ShellGeneration};
use conn_orbit::panels::bridge_guard::HubIdentity;
use conn_panel_service_proto::{
    ApiResponse, BridgeSessionId, Chunker, CloseReason, ErrorCode, ForwardKind, ForwardOutcome,
    ForwardedRequestId, Hello, HelloReply, Preamble, Reassembler, RequestId, ServiceToShell,
    SessionConfig, SessionSnapshot, ShellToService, ShutdownReason, SseEvent, decode_preamble,
    encode_preamble, negotiate,
};
use conn_web::AppChannel;
use conn_web::ipc::ShutdownHandle;
use conn_web::ipc::{Connection, HostLock, IpcError, IpcServer, PeerRequirement, ReadLimit};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self as std_mpsc, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

/// How long a session waits for a shell to attach it after its shell left (`--disconnect-grace-ms`).
pub const DEFAULT_DISCONNECT_GRACE: Duration = Duration::from_secs(20);
/// How long the service runs with no session (`--idle-exit-ms`).
pub const DEFAULT_IDLE_EXIT: Duration = Duration::from_secs(60);
/// How long one message to a shell may take to write, end to end.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Messages waiting for a shell's writer; one more evicts the shell.
pub const OUTBOUND_QUEUE: usize = 256;
/// How long a new connection may take to send its first frame and read the answer.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the acceptor looks at the stop flag while no client arrives.
const ACCEPT_POLL: Duration = Duration::from_millis(100);
/// How long the exit waits for the acceptor: a poll, plus one admission's handshake.
const ACCEPTOR_JOIN_BUDGET: Duration = Duration::from_secs(3);
/// Events waiting for the core.
const EVENT_QUEUE: usize = 1024;
/// How often the core looks at its timers.
const TICK: Duration = Duration::from_millis(50);
/// How long closing sessions may take to stop their MCP servers at the exit: each server gets a
/// bounded `SIGTERM` → `SIGKILL` → wait, all in parallel.
pub const MCP_TEARDOWN: Duration = Duration::from_secs(9);
/// How long the runtime's shutdown waits for blocking work (a store operation stuck on another
/// process's lock) before the exit goes on without it.
const RUNTIME_SHUTDOWN: Duration = Duration::from_secs(1);

/// What the service is and how it behaves.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    /// This build's channel, as the shell's `HELLO` must name it.
    pub channel: AppChannel,
    /// The protocol version this service speaks (only tests change it).
    pub protocol_version: u32,
    /// What a shell must prove before a byte is read from it.
    pub requirement: PeerRequirement,
    /// `--disconnect-grace-ms`; `None` keeps detached sessions forever.
    pub disconnect_grace: Option<Duration>,
    /// `--idle-exit-ms`; `None` never exits for idleness.
    pub idle_exit: Option<Duration>,
    /// The HTTP bridges' limits.
    pub http_limits: HttpLimits,
    /// The forwarding limits.
    pub relay_limits: RelayLimits,
    /// The Orbit Hub as `/api/send` screens it.
    pub hub: Arc<HubIdentity>,
    /// Where the Nodes relay reads the Nodes list (only tests change it).
    pub nodes: NodesOverrides,
    /// Polled by the core: `true` stops the service (the `SIGTERM` flag).
    pub terminate_requested: fn() -> bool,
    /// The lifecycle log (`--log-file`); disabled by default.
    pub log: ServiceLog,
}

impl DaemonConfig {
    /// The defaults for a service of `channel` admitting shells that satisfy `requirement`.
    #[must_use]
    pub fn new(channel: AppChannel, requirement: PeerRequirement) -> Self {
        Self {
            channel,
            protocol_version: conn_panel_service_proto::PANEL_SERVICE_PROTOCOL_VERSION,
            requirement,
            disconnect_grace: Some(DEFAULT_DISCONNECT_GRACE),
            idle_exit: Some(DEFAULT_IDLE_EXIT),
            http_limits: HttpLimits::default(),
            relay_limits: RelayLimits::default(),
            hub: Arc::new(HubIdentity::default()),
            nodes: NodesOverrides::default(),
            terminate_requested: || false,
            log: ServiceLog::disabled(),
        }
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol_version: self.protocol_version,
            channel: channel_name(self.channel).to_owned(),
        }
    }
}

/// Why the service stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// A shell sent `ShutdownService`.
    ShutdownRequested,
    /// A client replaced it (a first-frame `SHUTDOWN`, `replaced`).
    Replaced,
    /// No session for the idle timeout.
    Idle,
    /// `SIGTERM`.
    Terminated,
}

impl ExitReason {
    /// The fixed label the lifecycle log carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ShutdownRequested => "shutdown_requested",
            Self::Replaced => "replaced",
            Self::Idle => "idle",
            Self::Terminated => "terminated",
        }
    }
}

/// Why the service could not run.
#[derive(Debug, Error)]
pub enum DaemonError {
    /// The socket could not be bound.
    #[error(transparent)]
    Ipc(#[from] IpcError),
    /// The runtime or a thread could not start.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// What the threads tell the core.
enum Event {
    /// A shell passed authentication and the `HELLO`.
    ShellArrived(Connection),
    /// A command of the shell of that generation.
    Command(ShellGeneration, ShellToService),
    /// That shell's reader ended: it disconnected or sent something malformed.
    ReaderEnded(ShellGeneration, ErrorCategory),
    /// That shell's writer failed or ran out of time.
    WriterFailed(ShellGeneration, ErrorCategory),
    /// A client asked this service to make way.
    Replaced,
}

/// Serves until a stop condition (see the module docs). Binds the socket in the directory `lock`
/// holds and calls `ready` once shells can connect. The socket is gone when this returns; the
/// lock stays the caller's.
///
/// # Errors
///
/// [`DaemonError`] when the socket, the runtime or a thread could not start.
pub fn run(
    config: &DaemonConfig,
    lock: &HostLock,
    ready: impl FnOnce(),
) -> Result<ExitReason, DaemonError> {
    let server = Arc::new(IpcServer::bind_with_lock(lock, config.requirement.clone())?);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("cps-runtime")
        .enable_all()
        .build()?;
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let stopping = Arc::new(AtomicBool::new(false));
    let acceptor = {
        let server = Arc::clone(&server);
        let events = events_tx.clone();
        let stopping = Arc::clone(&stopping);
        let hello = config.hello();
        std::thread::Builder::new()
            .name("cps-accept".into())
            .spawn(move || accept_loop(&server, &hello, &events, &stopping))?
    };
    ready();
    let reason = runtime.block_on(async {
        let (relay, relay_rx) = RelayShared::new(Arc::clone(&config.hub));
        Core::new(config, events_tx, relay)
            .run(events_rx, relay_rx)
            .await
    });
    stopping.store(true, Ordering::Release);
    // The acceptor polls the flag every `ACCEPT_POLL`, whether or not the socket path still
    // exists, so it ends on its own; the join is bounded all the same, and an acceptor still
    // admitting a client past it is left behind rather than holding the lock.
    join_bounded(acceptor, ACCEPTOR_JOIN_BUDGET);
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN);
    // The last reference: the socket file goes now, before the caller lets the lock go.
    drop(server);
    Ok(reason)
}

/// Joins `thread` if it ends within `budget`; otherwise leaves it running detached.
fn join_bounded(thread: JoinHandle<()>, budget: Duration) {
    let deadline = Instant::now() + budget;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = thread.join();
}

/// What a new connection's first frame turned out to be.
enum Admission {
    Shell(Connection),
    Replaced,
    Refused,
}

fn accept_loop(
    server: &IpcServer,
    hello: &Hello,
    events: &mpsc::Sender<Event>,
    stopping: &AtomicBool,
) {
    while !stopping.load(Ordering::Acquire) {
        // Never a blocking `accept`: waking one needs a connect to the socket path, which may be
        // gone (its directory removed), and the exit would then wait forever under the lock.
        let connection = match server.accept_raw_timeout(ACCEPT_POLL) {
            Ok(connection) => connection,
            Err(IpcError::Io(err)) if err.kind() == io::ErrorKind::TimedOut => continue,
            // An impostor was disconnected; keep listening.
            Err(IpcError::PeerRejected(_)) => continue,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        if stopping.load(Ordering::Acquire) {
            break;
        }
        let event = match admit(connection, hello) {
            Admission::Shell(connection) => Event::ShellArrived(connection),
            Admission::Replaced => Event::Replaced,
            Admission::Refused => continue,
        };
        if events.blocking_send(event).is_err() {
            break;
        }
    }
}

/// Reads the first frame within [`HANDSHAKE_TIMEOUT`] and answers it.
fn admit(mut connection: Connection, local: &Hello) -> Admission {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let Ok(frame) = connection.recv_raw_frame_limited(ReadLimit::new(deadline, None)) else {
        return Admission::Refused;
    };
    let refused = match decode_preamble::<Preamble>(&frame) {
        Ok(Preamble::Hello(remote)) => negotiate(local, &remote).err(),
        Ok(Preamble::Shutdown {
            reason: ShutdownReason::Replaced,
        }) => {
            // Acknowledged before the exit; the client also takes the end of the stream.
            if let Ok(bytes) = encode_preamble(&Preamble::Shutdown {
                reason: ShutdownReason::ServiceExiting,
            }) {
                let _ = connection.send_raw_frame_until(&bytes, Some(deadline));
            }
            return Admission::Replaced;
        }
        Ok(Preamble::Shutdown { .. }) => return Admission::Refused,
        Err(_) => Some(ShutdownReason::MalformedHello),
    };
    let reply = HelloReply {
        protocol_version: local.protocol_version,
        channel: local.channel.clone(),
        refused,
    };
    let sent = encode_preamble(&reply).ok().is_some_and(|bytes| {
        connection
            .send_raw_frame_until(&bytes, Some(deadline))
            .is_ok()
    });
    if sent && refused.is_none() {
        Admission::Shell(connection)
    } else {
        connection.shutdown();
        Admission::Refused
    }
}

/// What a full outbound queue does to the shell ([`Core::enqueue`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnFull {
    /// Evict it: control replies and forwarded requests must never be lost silently.
    Evict,
    /// Drop the message and keep the shell: advisory notices only.
    Drop,
}

/// The active shell's outbound side.
struct Shell {
    generation: ShellGeneration,
    outbound: SyncSender<ServiceToShell>,
    shutdown: ShutdownHandle,
    writer: JoinHandle<()>,
    /// Forwarded requests written to this shell and not answered yet.
    in_flight: HashMap<ForwardedRequestId, InFlight>,
}

impl Shell {
    fn start(
        connection: Connection,
        generation: ShellGeneration,
        events: &mpsc::Sender<Event>,
    ) -> Result<Self, IpcError> {
        let mut writer_connection = connection.try_clone()?;
        writer_connection.set_write_timeout(Some(WRITE_TIMEOUT));
        let shutdown = connection.shutdown_handle()?;
        let (outbound, queue) = std_mpsc::sync_channel(OUTBOUND_QUEUE);
        let writer = {
            let events = events.clone();
            std::thread::Builder::new()
                .name(format!("cps-writer-{}", generation.0))
                .spawn(move || write_loop(generation, writer_connection, &queue, &events))?
        };
        let reader_events = events.clone();
        let reader = std::thread::Builder::new()
            .name(format!("cps-reader-{}", generation.0))
            .spawn(move || read_loop(generation, connection, &reader_events));
        if let Err(err) = reader {
            shutdown.shutdown();
            return Err(err.into());
        }
        Ok(Self {
            generation,
            outbound,
            shutdown,
            writer,
            in_flight: HashMap::new(),
        })
    }

    /// Disconnects the shell at once; its threads end on their own.
    fn disconnect(self) {
        self.shutdown.shutdown();
    }
}

fn write_loop(
    generation: ShellGeneration,
    mut connection: Connection,
    queue: &std_mpsc::Receiver<ServiceToShell>,
    events: &mpsc::Sender<Event>,
) {
    let mut chunker = Chunker::new();
    // Ends once the core dropped its sender and everything queued is written.
    while let Ok(mut message) = queue.recv() {
        let deadline = Instant::now() + WRITE_TIMEOUT;
        // A response body travels raw beside the metadata, never escaped into it.
        let body = message.take_body();
        let written = match chunker.encode(&message, &body) {
            Ok(frames) => frames.into_iter().try_for_each(|frame| {
                connection
                    .send_raw_frame_until(&frame, Some(deadline))
                    .map_err(|err| ErrorCategory::of_ipc(&err))
            }),
            Err(_) => Err(ErrorCategory::Codec),
        };
        if let Err(category) = written {
            connection.shutdown();
            // Never waits: the reader reports the same shell gone if this is lost.
            let _ = events.try_send(Event::WriterFailed(generation, category));
            return;
        }
    }
}

fn read_loop(
    generation: ShellGeneration,
    mut connection: Connection,
    events: &mpsc::Sender<Event>,
) {
    let mut reassembler = Reassembler::new();
    let category = loop {
        let frame = match connection.recv_raw_frame_limited(ReadLimit::default()) {
            Ok(frame) => frame,
            Err(err) => break ErrorCategory::of_ipc(&err),
        };
        let command = match reassembler.push(&frame) {
            Ok(None) => continue,
            Ok(Some(message)) => match message.decode::<ShellToService>() {
                Ok(command) => command,
                Err(_) => break ErrorCategory::Codec,
            },
            Err(_) => break ErrorCategory::Codec,
        };
        if events
            .blocking_send(Event::Command(generation, command))
            .is_err()
        {
            return;
        }
    };
    connection.shutdown();
    let _ = events.blocking_send(Event::ReaderEnded(generation, category));
}

/// A forwarded request waiting for a shell to attach its session.
struct Pending {
    request: ForwardKind,
    upstream_key: Option<String>,
    context_key: Option<String>,
    origin: Option<String>,
    reply: oneshot::Sender<ForwardResult>,
    queued_at: Instant,
}

/// A forwarded request written to the active shell, awaiting its answer.
struct InFlight {
    reply: oneshot::Sender<ForwardResult>,
    deadline: Instant,
}

fn fail(reply: oneshot::Sender<ForwardResult>, failure: ForwardFailure) {
    let _ = reply.send(ForwardResult::Failed(failure));
}

/// A session's bridge and its grace queue. Dropping it closes the bridge and ends what waits.
struct Session {
    bridge: BridgeServer,
    grace: VecDeque<Pending>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("bridge", &self.bridge)
            .field("grace", &self.grace.len())
            .finish()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for pending in self.grace.drain(..) {
            fail(pending.reply, ForwardFailure::SessionClosed);
        }
    }
}

/// Whether a session takes the shell's events and forwarded requests now: attached, holding the
/// bridge switch.
fn live(entry: &SessionEntry<Session>) -> bool {
    entry.detached_since.is_none() && entry.snapshot.config.capabilities.api_send
}

/// Sends `event` to the session's streams. One that tells the session's state is recorded first:
/// a stream that opens from then on starts with it, and one open already gets it in order.
fn push_to(entry: &mut SessionEntry<Session>, event: &SseEvent) {
    let bridge = &entry.server.bridge;
    if sse::record(event, &mut entry.snapshot.config) {
        bridge.update(&entry.snapshot.config);
    }
    bridge.shared().sse.push(event);
}

/// The core: the session table, the active shell and the bridges.
struct Core {
    state: ServiceState<Session>,
    shell: Option<Shell>,
    events: mpsc::Sender<Event>,
    limits: HttpLimits,
    relay_limits: RelayLimits,
    relay: Arc<RelayShared>,
    next_forward: u64,
    terminate_requested: fn() -> bool,
    nodes: NodesOverrides,
    /// MCP hosts of closed sessions, stopping their servers.
    teardowns: JoinSet<()>,
    log: ServiceLog,
}

impl Core {
    fn new(config: &DaemonConfig, events: mpsc::Sender<Event>, relay: Arc<RelayShared>) -> Self {
        Self {
            state: ServiceState::new(config.disconnect_grace, config.idle_exit, Instant::now()),
            shell: None,
            events,
            limits: config.http_limits,
            relay_limits: config.relay_limits,
            relay,
            next_forward: 1,
            terminate_requested: config.terminate_requested,
            nodes: config.nodes.clone(),
            teardowns: JoinSet::new(),
            log: config.log.clone(),
        }
    }

    async fn run(
        mut self,
        mut events: mpsc::Receiver<Event>,
        mut relay: mpsc::Receiver<RelayEvent>,
    ) -> ExitReason {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let reason = loop {
            tokio::select! {
                event = events.recv() => {
                    // The core holds a sender itself, so the channel never closes here.
                    let Some(event) = event else { break ExitReason::Terminated };
                    if let Some(reason) = self.on_event(event).await {
                        break reason;
                    }
                }
                // The core holds the bridges' shared sender, so this never ends either.
                Some(event) = relay.recv() => self.on_relay(event),
                _ = tick.tick() => {
                    if let Some(reason) = self.on_tick() {
                        break reason;
                    }
                }
            }
        };
        self.exit().await;
        reason
    }

    async fn on_event(&mut self, event: Event) -> Option<ExitReason> {
        let now = Instant::now();
        match event {
            Event::ShellArrived(connection) => {
                let shell_pid = connection.peer().pid;
                let (generation, superseded) = self.state.connect_shell(now);
                if let Some(old) = superseded {
                    self.log
                        .shell_lost(old.0, LostReason::Superseded, ErrorCategory::None);
                    self.on_detached();
                }
                if let Some(old) = self.shell.take() {
                    drop_shell(old);
                }
                match Shell::start(connection, generation, &self.events) {
                    Ok(shell) => {
                        self.log.shell_attached(generation.0, shell_pid);
                        self.shell = Some(shell);
                    }
                    Err(err) => {
                        if self.state.shell_lost(generation, now) {
                            self.log.shell_lost(
                                generation.0,
                                LostReason::ReaderEnded,
                                ErrorCategory::of_ipc(&err),
                            );
                            self.on_detached();
                        }
                    }
                }
                None
            }
            Event::Command(generation, command) => {
                if !self.state.is_active(generation) {
                    return None;
                }
                self.on_command(command).await
            }
            Event::ReaderEnded(generation, category) => {
                self.lose(generation, now, LostReason::ReaderEnded, category);
                None
            }
            Event::WriterFailed(generation, category) => {
                self.lose(generation, now, LostReason::WriterFailed, category);
                None
            }
            Event::Replaced => Some(ExitReason::Replaced),
        }
    }

    fn on_tick(&mut self) -> Option<ExitReason> {
        if (self.terminate_requested)() {
            return Some(ExitReason::Terminated);
        }
        let now = Instant::now();
        while self.teardowns.try_join_next().is_some() {}
        for entry in self.state.expire(now) {
            let session_id = entry.snapshot.session_id;
            self.log.session_expired(session_id.0);
            // The bridge closes as the entry drops, and what waited in its queue ends.
            self.close_entry(entry);
            self.send(ServiceToShell::SessionClosed {
                request_id: None,
                session_id,
                reason: CloseReason::Expired,
            });
        }
        let grace = self.relay_limits.grace;
        for entry in self.state.iter_mut() {
            let queue = &mut entry.server.grace;
            while queue
                .front()
                .is_some_and(|pending| now.saturating_duration_since(pending.queued_at) >= grace)
            {
                if let Some(pending) = queue.pop_front() {
                    fail(pending.reply, ForwardFailure::GraceTimeout);
                }
            }
        }
        if let Some(shell) = self.shell.as_mut() {
            let due: Vec<ForwardedRequestId> = shell
                .in_flight
                .iter()
                .filter(|(_, in_flight)| in_flight.deadline <= now)
                .map(|(id, _)| *id)
                .collect();
            for id in due {
                if let Some(in_flight) = shell.in_flight.remove(&id) {
                    fail(in_flight.reply, ForwardFailure::ShellReplyTimeout);
                }
            }
        }
        self.state.idle_exit_due(now).then_some(ExitReason::Idle)
    }

    /// The shell of `generation` is gone, if it is the active one.
    fn lose(
        &mut self,
        generation: ShellGeneration,
        now: Instant,
        reason: LostReason,
        category: ErrorCategory,
    ) {
        if self.state.shell_lost(generation, now) {
            self.log.shell_lost(generation.0, reason, category);
            self.on_detached();
            if let Some(shell) = self.shell.take() {
                drop_shell(shell);
            }
        }
    }

    /// No shell holds any session now: every MCP editor is hidden and a previewed legacy
    /// assignment forgotten at once. MCP servers and Nodes connections stay.
    fn on_detached(&mut self) {
        for entry in self.state.iter_mut() {
            entry.server.bridge.set_attached(false);
            entry.snapshot.config.mcp_editor_visible = false;
            if let Some(host) = entry.server.bridge.shared().mcp() {
                host.detached();
            }
        }
    }

    /// Closes a removed session: its MCP host is fenced and its servers stopped in the
    /// background (the exit waits for them), and its bridge and Nodes relay close as it drops.
    fn close_entry(&mut self, entry: SessionEntry<Session>) {
        if let Some(host) = entry.server.bridge.replace_mcp(None) {
            host.revoke();
            self.teardowns.spawn(async move { host.teardown().await });
        }
        drop(entry);
    }

    /// Starts, keeps, rebinds or ends a session's MCP host and Nodes relay to match its
    /// configuration, `old` being the one it replaced.
    fn sync_grants(&mut self, session_id: BridgeSessionId, old: Option<&SessionConfig>) {
        let Some(entry) = self.state.get(session_id) else {
            return;
        };
        let config = &entry.snapshot.config;
        let bridge = &entry.server.bridge;
        // MCP: the switch and a store. A new store is a new host.
        let store = config
            .capabilities
            .api_send
            .then(|| {
                crate::overrides::mcp_store_path_for_build(config)
                    .ok()
                    .flatten()
            })
            .flatten();
        let store_changed = old.is_some_and(|old| old.mcp_store_path != config.mcp_store_path);
        let mut retired = None;
        match (bridge.shared().mcp(), store) {
            (Some(host), Some(_)) if !store_changed => {
                host.bind(config.mcp_context.as_ref(), config.mcp_editor_visible);
            }
            (current, Some(store)) => {
                let host = McpHost::start(store);
                host.bind(config.mcp_context.as_ref(), config.mcp_editor_visible);
                retired = bridge.replace_mcp(Some(host));
                debug_assert_eq!(current.is_some(), retired.is_some(), "one host at a time");
            }
            (Some(_), None) => retired = bridge.replace_mcp(None),
            (None, None) => {}
        }
        // Nodes: the switch, a positive route and a mounted origin other than the bridge's own.
        let own = bridge.own_origin();
        let wanted = config
            .nodes_route
            .filter(|_| config.capabilities.api_send)
            .zip(config.mounted_origin.as_deref());
        let current = bridge.shared().nodes();
        let keys_changed = old.is_some_and(|old| {
            old.context_key != config.context_key || old.upstream_key != config.upstream_key
        });
        // A new page, document, navigation or host incarnation ends whatever the old document
        // was granted, in this same handler: no lease outlives the metadata that admitted it.
        let navigated = old.is_some_and(|old| old.navigation_changed(config));
        match (current, wanted) {
            (Some(relay), Some((route, origin))) if relay.serves(origin, route, &own) => {
                if navigated {
                    relay.revoke("Panel navigated");
                } else if keys_changed {
                    relay.revoke("Panel context changed");
                }
            }
            (current, wanted) => {
                if let Some(relay) = current {
                    relay.revoke(if config.capabilities.api_send {
                        "Panel target changed"
                    } else {
                        "Nodes relay grant revoked"
                    });
                }
                let relay =
                    wanted.and_then(|(route, origin)| Relay::new(origin, route, &own, &self.nodes));
                bridge.replace_nodes(relay);
            }
        }
        if let Some(host) = retired {
            host.revoke();
            self.teardowns.spawn(async move { host.teardown().await });
        }
    }

    /// Queues `message` for the active shell; a full queue evicts it.
    fn send(&mut self, message: ServiceToShell) {
        self.enqueue(message, OnFull::Evict);
    }

    /// Queues `message` for the active shell. A shell whose writer is gone is lost; a full queue
    /// evicts it or drops `message`, as `on_full` says.
    fn enqueue(&mut self, message: ServiceToShell, on_full: OnFull) {
        let Some(shell) = self.shell.as_ref() else {
            return;
        };
        match shell.outbound.try_send(message) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) if on_full == OnFull::Drop => {}
            Err(TrySendError::Full(_)) => {
                let generation = shell.generation;
                self.lose(
                    generation,
                    Instant::now(),
                    LostReason::QueueFull,
                    ErrorCategory::None,
                );
            }
            Err(TrySendError::Disconnected(_)) => {
                let generation = shell.generation;
                self.lose(
                    generation,
                    Instant::now(),
                    LostReason::WriterFailed,
                    ErrorCategory::Disconnected,
                );
            }
        }
    }

    fn error(&mut self, request_id: RequestId, code: ErrorCode, message: String) {
        self.send(ServiceToShell::Error {
            request_id: Some(request_id),
            code: Some(code),
            message,
        });
    }

    fn on_relay(&mut self, event: RelayEvent) {
        match event {
            RelayEvent::Forward {
                session_id,
                upstream_key,
                context_key,
                origin,
                request,
                reply,
            } => {
                let pending = Pending {
                    request,
                    upstream_key,
                    context_key,
                    origin,
                    reply,
                    queued_at: Instant::now(),
                };
                let shell_connected = self.shell.is_some();
                let capacity = self.relay_limits.grace_capacity;
                let Some(entry) = self.state.get_mut(session_id) else {
                    fail(pending.reply, ForwardFailure::SessionClosed);
                    return;
                };
                if shell_connected && entry.detached_since.is_none() {
                    self.dispatch(session_id, pending);
                } else if entry.server.grace.len() >= capacity {
                    fail(pending.reply, ForwardFailure::GraceQueueFull);
                } else {
                    entry.server.grace.push_back(pending);
                }
            }
            RelayEvent::ApiObserved {
                session_id,
                capture,
                method,
                url,
                response,
            } => self.observe(session_id, &capture, method, url, response),
        }
    }

    /// Reports an `/api/send` response only when everything the page asked under still holds.
    fn observe(
        &mut self,
        session_id: BridgeSessionId,
        capture: &Capture,
        method: String,
        url: String,
        response: ApiResponse,
    ) {
        if self.shell.is_none() {
            return;
        }
        let Some(entry) = self.state.get(session_id) else {
            return;
        };
        if entry.detached_since.is_some() {
            return;
        }
        let served = entry.server.bridge.shared().served();
        let config = &served.config;
        let Some((_, requests_origin)) = &served.requests else {
            return;
        };
        let still = config.observe_api_responses
            && capture
                .request_origin
                .as_deref()
                .is_none_or(|origin| origin == requests_origin)
            && capture.upstream_key == config.upstream_key
            && capture.context_key == config.context_key
            && capture.registration_id == config.registration_id;
        if still {
            // Advisory: a full queue drops it rather than evicting a shell that reads.
            self.enqueue(
                ServiceToShell::ApiResponseObserved {
                    session_id,
                    method,
                    url,
                    response,
                },
                OnFull::Drop,
            );
        }
    }

    /// Moves `pending` into the active shell's in-flight table, then writes it. Never retried.
    fn dispatch(&mut self, session_id: BridgeSessionId, pending: Pending) {
        let reply_timeout = self.relay_limits.reply_timeout;
        let max_in_flight = self.relay_limits.max_in_flight;
        let Some(shell) = self.shell.as_mut() else {
            fail(pending.reply, ForwardFailure::ShellDetachedInFlight);
            return;
        };
        if shell.in_flight.len() >= max_in_flight {
            fail(pending.reply, ForwardFailure::TooManyInFlight);
            return;
        }
        let forward_id = ForwardedRequestId(self.next_forward);
        self.next_forward += 1;
        shell.in_flight.insert(
            forward_id,
            InFlight {
                reply: pending.reply,
                deadline: Instant::now() + reply_timeout,
            },
        );
        // A writer that cannot take it loses the shell, and with it this request: `503`.
        self.send(ServiceToShell::ForwardRequest {
            forward_id,
            session_id,
            upstream_key: pending.upstream_key,
            context_key: pending.context_key,
            request: pending.request,
        });
    }

    /// Dispatches what waited for `session_id`'s shell, re-checking each request against the
    /// session as the attaching shell left it.
    fn drain_grace(&mut self, session_id: BridgeSessionId) {
        let Some(entry) = self.state.get_mut(session_id) else {
            return;
        };
        let queue = std::mem::take(&mut entry.server.grace);
        let served = entry.server.bridge.shared().served();
        for pending in queue {
            let config = &served.config;
            if !config.capabilities.api_send
                || !crate::http::origin_served(pending.origin.as_deref(), &served.mounted_origin)
            {
                fail(pending.reply, ForwardFailure::Forbidden);
            } else if pending.upstream_key != config.upstream_key
                || pending.context_key != config.context_key
            {
                fail(pending.reply, ForwardFailure::ContextChanged);
            } else {
                self.dispatch(session_id, pending);
            }
        }
    }

    /// Replaces an attached session's configuration (checked already). Returns the snapshot.
    fn apply_config(
        &mut self,
        session_id: BridgeSessionId,
        config: SessionConfig,
        announce: bool,
    ) -> Option<SessionSnapshot> {
        let entry = self.state.get_mut(session_id)?;
        let old = std::mem::replace(&mut entry.snapshot.config, config);
        let config = &entry.snapshot.config;
        entry.server.bridge.update(config);
        if announce && config.capabilities.api_send {
            let hub = &entry.server.bridge.shared().sse;
            if old.upstream_connected != config.upstream_connected {
                hub.push(&sse::connection_event(config.upstream_connected));
            }
            if old.orbit_tasks_status != config.orbit_tasks_status {
                hub.push(&sse::status_event(config.orbit_tasks_status));
            }
        }
        self.sync_grants(session_id, Some(&old));
        self.state
            .get(session_id)
            .map(|entry| entry.snapshot.clone())
    }

    /// Checks a configuration for `session_id`; the error is the answer.
    fn check_config(
        &self,
        session_id: BridgeSessionId,
        config: &SessionConfig,
    ) -> Result<(), (ErrorCode, String)> {
        validate_config(config).map_err(|err| (ErrorCode::InvalidConfig, err.to_string()))?;
        let entry = self.state.get(session_id).ok_or_else(|| {
            (
                ErrorCode::UnknownSession,
                format!("no session {}", session_id.0),
            )
        })?;
        entry.server.bridge.check_update(config).map_err(|_| {
            (
                ErrorCode::RequestsScopeAmbiguous,
                format!(
                    "session {} holds this project under another environment: open a new session",
                    session_id.0
                ),
            )
        })
    }

    /// An update of an attached session's configuration (`UpdateSession`,
    /// `UpdateRequestsScope`).
    fn update(
        &mut self,
        request_id: RequestId,
        session_id: BridgeSessionId,
        config: SessionConfig,
    ) {
        if self
            .state
            .get(session_id)
            .is_some_and(|entry| entry.detached_since.is_some())
        {
            self.error(
                request_id,
                ErrorCode::NotAttached,
                format!("attach session {} first", session_id.0),
            );
            return;
        }
        if let Err((code, message)) = self.check_config(session_id, &config) {
            self.error(request_id, code, message);
            return;
        }
        if let Some(session) = self.apply_config(session_id, config, true) {
            self.send(ServiceToShell::SessionAttached {
                request_id,
                session,
            });
        }
    }

    fn attach(
        &mut self,
        request_id: RequestId,
        session_id: BridgeSessionId,
        config: Option<SessionConfig>,
    ) {
        if let Some(config) = &config
            && let Err((code, message)) = self.check_config(session_id, config)
        {
            self.error(request_id, code, message);
            return;
        }
        if self.state.attach(session_id).is_none() {
            self.error(
                request_id,
                ErrorCode::UnknownSession,
                format!("no session {}", session_id.0),
            );
            return;
        }
        if let Some(entry) = self.state.get(session_id) {
            entry.server.bridge.set_attached(true);
        }
        match config {
            Some(config) => {
                self.apply_config(session_id, config, false);
            }
            // The configuration the service holds is authoritative again: its MCP context, and
            // an editor hidden since no shell held the session.
            None => self.sync_grants(session_id, None),
        }
        let Some(entry) = self.state.get(session_id) else {
            return;
        };
        let session = entry.snapshot.clone();
        // The streams that stayed open get the state now and reload their lists: whatever
        // happened while no shell was attached is not replayed.
        if session.config.capabilities.api_send {
            let hub = &entry.server.bridge.shared().sse;
            for event in sse::recovery_events(
                session.config.upstream_connected,
                session.config.orbit_tasks_status,
            ) {
                hub.push(&event);
            }
        }
        self.send(ServiceToShell::SessionAttached {
            request_id,
            session,
        });
        self.drain_grace(session_id);
    }

    fn push_event(&mut self, session_id: BridgeSessionId, event: &SseEvent) {
        if let Some(entry) = self.state.get_mut(session_id).filter(|entry| live(entry)) {
            push_to(entry, event);
        }
    }

    fn broadcast_event(&mut self, upstream_key: &str, event: &SseEvent) {
        for entry in self.state.iter_mut() {
            if live(entry) && entry.snapshot.config.upstream_key.as_deref() == Some(upstream_key) {
                push_to(entry, event);
            }
        }
    }

    fn forward_reply(&mut self, forward_id: ForwardedRequestId, outcome: ForwardOutcome) {
        // A late answer (timed out, or for a request of a superseded shell) is dropped.
        if let Some(in_flight) = self
            .shell
            .as_mut()
            .and_then(|shell| shell.in_flight.remove(&forward_id))
        {
            let _ = in_flight.reply.send(ForwardResult::Outcome(outcome));
        }
    }

    async fn on_command(&mut self, command: ShellToService) -> Option<ExitReason> {
        match command {
            ShellToService::CreateSession { request_id, config } => {
                if let Err(err) = validate_config(&config) {
                    self.error(request_id, ErrorCode::InvalidConfig, err.to_string());
                    return None;
                }
                let session_id = self.state.next_session_id();
                match BridgeServer::start(&config, self.limits, session_id, Arc::clone(&self.relay))
                    .await
                {
                    Ok(bridge) => {
                        let snapshot = SessionSnapshot {
                            session_id,
                            port: bridge.port(),
                            bearer_token: bridge.bearer_token().to_owned(),
                            config,
                        };
                        self.state.insert(
                            snapshot.clone(),
                            Session {
                                bridge,
                                grace: VecDeque::new(),
                            },
                        );
                        self.sync_grants(session_id, None);
                        self.send(ServiceToShell::SessionCreated {
                            request_id,
                            session: snapshot,
                        });
                    }
                    Err(err) => self.error(
                        request_id,
                        ErrorCode::BridgeFailed,
                        format!("the bridge did not start: {err}"),
                    ),
                }
            }
            ShellToService::AttachSession {
                request_id,
                session_id,
                config,
            } => self.attach(request_id, session_id, config),
            ShellToService::UpdateSession {
                request_id,
                session_id,
                config,
            } => self.update(request_id, session_id, config),
            ShellToService::UpdateRequestsScope {
                request_id,
                session_id,
                scope,
            } => match self.state.get(session_id) {
                Some(entry) => {
                    let mut config = entry.snapshot.config.clone();
                    config.requests_scope = scope;
                    self.update(request_id, session_id, config);
                }
                None => self.error(
                    request_id,
                    ErrorCode::UnknownSession,
                    format!("no session {}", session_id.0),
                ),
            },
            ShellToService::BeginRequestsClose {
                request_id,
                session_id,
            } => match self.state.get(session_id) {
                Some(entry) => {
                    // Registered before the answer, so the shell flushes the page only once
                    // other pages on the store wait for it.
                    let used = entry.server.bridge.begin_requests_close();
                    self.send(ServiceToShell::RequestsCloseBegun {
                        request_id,
                        session_id,
                        used,
                    });
                }
                None => self.error(
                    request_id,
                    ErrorCode::UnknownSession,
                    format!("no session {}", session_id.0),
                ),
            },
            ShellToService::CloseSession {
                request_id,
                session_id,
            } => match self.state.remove(session_id, Instant::now()) {
                Some(entry) => {
                    self.close_entry(entry);
                    self.send(ServiceToShell::SessionClosed {
                        request_id: Some(request_id),
                        session_id,
                        reason: CloseReason::Requested,
                    });
                }
                None => self.error(
                    request_id,
                    ErrorCode::UnknownSession,
                    format!("no session {}", session_id.0),
                ),
            },
            ShellToService::PushSseEvent { session_id, event } => {
                self.push_event(session_id, &event);
            }
            ShellToService::BroadcastSseEvent {
                upstream_key,
                event,
            } => self.broadcast_event(&upstream_key, &event),
            ShellToService::ForwardReply {
                forward_id,
                outcome,
            } => self.forward_reply(forward_id, outcome),
            ShellToService::SetMcpContext {
                request_id,
                session_id,
                context,
            } => self.update_with(request_id, session_id, |config| {
                config.mcp_context = context
            }),
            ShellToService::SetMcpEditorVisible {
                request_id,
                session_id,
                visible,
            } => self.update_with(request_id, session_id, |config| {
                config.mcp_editor_visible = visible;
            }),
            ShellToService::NotifyNodesUserInput {
                session_id,
                input_monotonic_ms,
            } => {
                if let Some(relay) = self.attached_relay(session_id) {
                    // Checked against the kernel clock now: a notice that arrives late never
                    // restarts the window.
                    relay.user_input_at(input_monotonic_ms, conn_web::monotonic_clock_ms());
                }
            }
            ShellToService::RevokeNodes { session_id, reason } => {
                if let Some(relay) = self.attached_relay(session_id) {
                    relay.revoke(&reason);
                }
            }
            ShellToService::ShutdownService => return Some(ExitReason::ShutdownRequested),
        }
        None
    }

    /// The Nodes relay of a session the active shell holds; otherwise the shell hears why.
    fn attached_relay(&mut self, session_id: BridgeSessionId) -> Option<Relay> {
        let refusal = match self.state.get(session_id) {
            None => (
                ErrorCode::UnknownSession,
                format!("no session {}", session_id.0),
            ),
            Some(entry) if entry.detached_since.is_some() => (
                ErrorCode::NotAttached,
                format!("attach session {} first", session_id.0),
            ),
            Some(entry) => return entry.server.bridge.shared().nodes(),
        };
        self.send(ServiceToShell::Error {
            request_id: None,
            code: Some(refusal.0),
            message: refusal.1,
        });
        None
    }

    /// An update of one part of an attached session's configuration.
    fn update_with(
        &mut self,
        request_id: RequestId,
        session_id: BridgeSessionId,
        change: impl FnOnce(&mut SessionConfig),
    ) {
        match self.state.get(session_id) {
            Some(entry) => {
                let mut config = entry.snapshot.config.clone();
                change(&mut config);
                self.update(request_id, session_id, config);
            }
            None => self.error(
                request_id,
                ErrorCode::UnknownSession,
                format!("no session {}", session_id.0),
            ),
        }
    }

    /// Closes every bridge, tells the shell, waits (bounded) for the message to go out, and
    /// stops every MCP server (bounded, in parallel).
    async fn exit(mut self) {
        for entry in self.state.drain() {
            self.close_entry(entry);
        }
        self.send(ServiceToShell::ServiceExiting);
        if let Some(shell) = self.shell.take() {
            let Shell {
                outbound,
                shutdown,
                writer,
                in_flight,
                ..
            } = shell;
            for (_, in_flight) in in_flight {
                fail(in_flight.reply, ForwardFailure::ShellDetachedInFlight);
            }
            // The writer drains what is queued, then sees the queue closed.
            drop(outbound);
            let joined = tokio::task::spawn_blocking(move || writer.join());
            let _ = tokio::time::timeout(WRITE_TIMEOUT + Duration::from_secs(1), joined).await;
            shutdown.shutdown();
        }
        let mut teardowns = std::mem::take(&mut self.teardowns);
        let _ = tokio::time::timeout(MCP_TEARDOWN, async {
            while teardowns.join_next().await.is_some() {}
        })
        .await;
    }
}

/// Disconnects a shell that is no longer the active one; what it held in flight fails, never to
/// be sent again.
fn drop_shell(mut shell: Shell) {
    for (_, in_flight) in shell.in_flight.drain() {
        fail(in_flight.reply, ForwardFailure::ShellDetachedInFlight);
    }
    shell.disconnect();
}
