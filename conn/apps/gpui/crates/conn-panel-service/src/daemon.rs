//! The service process: one authenticated Unix socket for its shell (Commander) and one HTTP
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
//!   sessions start their disconnect grace and the service keeps serving.
//! - **Exit.** On `ShutdownService`, a first-frame `SHUTDOWN` (`replaced`), `SIGTERM`, or no
//!   session for the idle timeout, the core closes every bridge, tells the shell
//!   `ServiceExiting`, and returns; [`run`] then stops the acceptor and removes the socket. The
//!   caller drops the lock last.

use crate::channel::channel_name;
use crate::http::{BridgeServer, HttpLimits, validate_config};
use crate::state::{ServiceState, ShellGeneration};
use conn_panel_service_proto::{
    Chunker, CloseReason, Hello, HelloReply, Preamble, Reassembler, ServiceToShell,
    SessionSnapshot, ShellToService, ShutdownReason, decode_preamble, encode_preamble, negotiate,
};
use conn_web::AppChannel;
use conn_web::ipc::ShutdownHandle;
use conn_web::ipc::{Connection, HostLock, IpcError, IpcServer, PeerRequirement, ReadLimit};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self as std_mpsc, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::mpsc;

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
    /// Polled by the core: `true` stops the service (the `SIGTERM` flag).
    pub terminate_requested: fn() -> bool,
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
            terminate_requested: || false,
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
    ReaderEnded(ShellGeneration),
    /// That shell's writer failed or ran out of time.
    WriterFailed(ShellGeneration),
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
    let reason = runtime.block_on(Core::new(config, events_tx).run(events_rx));
    stopping.store(true, Ordering::Release);
    // The acceptor polls the flag every `ACCEPT_POLL`, whether or not the socket path still
    // exists, so it ends on its own; the join is bounded all the same, and an acceptor still
    // admitting a client past it is left behind rather than holding the lock.
    join_bounded(acceptor, ACCEPTOR_JOIN_BUDGET);
    runtime.shutdown_timeout(Duration::from_secs(1));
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

/// The active shell's outbound side.
struct Shell {
    generation: ShellGeneration,
    outbound: SyncSender<ServiceToShell>,
    shutdown: ShutdownHandle,
    writer: JoinHandle<()>,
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
    while let Ok(message) = queue.recv() {
        let deadline = Instant::now() + WRITE_TIMEOUT;
        let written = match chunker.encode(&message, &[]) {
            Ok(frames) => frames.into_iter().all(|frame| {
                connection
                    .send_raw_frame_until(&frame, Some(deadline))
                    .is_ok()
            }),
            Err(_) => false,
        };
        if !written {
            connection.shutdown();
            // Never waits: the reader reports the same shell gone if this is lost.
            let _ = events.try_send(Event::WriterFailed(generation));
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
    while let Ok(frame) = connection.recv_raw_frame_limited(ReadLimit::default()) {
        let command = match reassembler.push(&frame) {
            Ok(None) => continue,
            Ok(Some(message)) => match message.decode::<ShellToService>() {
                Ok(command) => command,
                Err(_) => break,
            },
            Err(_) => break,
        };
        if events
            .blocking_send(Event::Command(generation, command))
            .is_err()
        {
            return;
        }
    }
    connection.shutdown();
    let _ = events.blocking_send(Event::ReaderEnded(generation));
}

/// The core: the session table, the active shell and the bridges.
struct Core {
    state: ServiceState<BridgeServer>,
    shell: Option<Shell>,
    events: mpsc::Sender<Event>,
    limits: HttpLimits,
    terminate_requested: fn() -> bool,
}

impl Core {
    fn new(config: &DaemonConfig, events: mpsc::Sender<Event>) -> Self {
        Self {
            state: ServiceState::new(config.disconnect_grace, config.idle_exit, Instant::now()),
            shell: None,
            events,
            limits: config.http_limits,
            terminate_requested: config.terminate_requested,
        }
    }

    async fn run(mut self, mut events: mpsc::Receiver<Event>) -> ExitReason {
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
                let (generation, _) = self.state.connect_shell(now);
                if let Some(old) = self.shell.take() {
                    old.disconnect();
                }
                match Shell::start(connection, generation, &self.events) {
                    Ok(shell) => self.shell = Some(shell),
                    Err(_) => {
                        self.state.shell_lost(generation, now);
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
            Event::ReaderEnded(generation) | Event::WriterFailed(generation) => {
                self.lose(generation, now);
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
        for entry in self.state.expire(now) {
            let session_id = entry.snapshot.session_id;
            // The bridge closes as the entry drops.
            drop(entry);
            self.send(ServiceToShell::SessionClosed {
                request_id: None,
                session_id,
                reason: CloseReason::Expired,
            });
        }
        self.state.idle_exit_due(now).then_some(ExitReason::Idle)
    }

    /// The shell of `generation` is gone, if it is the active one.
    fn lose(&mut self, generation: ShellGeneration, now: Instant) {
        if self.state.shell_lost(generation, now)
            && let Some(shell) = self.shell.take()
        {
            shell.disconnect();
        }
    }

    /// Queues `message` for the active shell; a full queue evicts it.
    fn send(&mut self, message: ServiceToShell) {
        let Some(shell) = self.shell.as_ref() else {
            return;
        };
        match shell.outbound.try_send(message) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                let generation = shell.generation;
                self.lose(generation, Instant::now());
            }
        }
    }

    fn error(&mut self, request_id: conn_panel_service_proto::RequestId, message: String) {
        self.send(ServiceToShell::Error {
            request_id: Some(request_id),
            message,
        });
    }

    async fn on_command(&mut self, command: ShellToService) -> Option<ExitReason> {
        match command {
            ShellToService::CreateSession { request_id, config } => {
                if let Err(err) = validate_config(&config) {
                    self.error(request_id, err.to_string());
                    return None;
                }
                match BridgeServer::start(&config, self.limits).await {
                    Ok(server) => {
                        let snapshot = SessionSnapshot {
                            session_id: self.state.next_session_id(),
                            port: server.port(),
                            bearer_token: server.bearer_token().to_owned(),
                            config,
                        };
                        self.state.insert(snapshot.clone(), server);
                        self.send(ServiceToShell::SessionCreated {
                            request_id,
                            session: snapshot,
                        });
                    }
                    Err(err) => self.error(request_id, format!("the bridge did not start: {err}")),
                }
            }
            ShellToService::AttachSession {
                request_id,
                session_id,
            } => match self.state.attach(session_id).cloned() {
                Some(session) => self.send(ServiceToShell::SessionAttached {
                    request_id,
                    session,
                }),
                None => self.error(request_id, format!("no session {}", session_id.0)),
            },
            ShellToService::UpdateSession {
                request_id,
                session_id,
                config,
            } => {
                if let Err(err) = validate_config(&config) {
                    self.error(request_id, err.to_string());
                    return None;
                }
                let updated = match self.state.get_mut(session_id) {
                    None => Err(format!("no session {}", session_id.0)),
                    Some(entry) if entry.detached_since.is_some() => {
                        Err(format!("attach session {} first", session_id.0))
                    }
                    Some(entry) => {
                        entry.server.update(&config);
                        entry.snapshot.config = config;
                        Ok(entry.snapshot.clone())
                    }
                };
                match updated {
                    Ok(session) => self.send(ServiceToShell::SessionAttached {
                        request_id,
                        session,
                    }),
                    Err(message) => self.error(request_id, message),
                }
            }
            ShellToService::CloseSession {
                request_id,
                session_id,
            } => match self.state.remove(session_id, Instant::now()) {
                Some(entry) => {
                    drop(entry);
                    self.send(ServiceToShell::SessionClosed {
                        request_id: Some(request_id),
                        session_id,
                        reason: CloseReason::Requested,
                    });
                }
                None => self.error(request_id, format!("no session {}", session_id.0)),
            },
            ShellToService::ShutdownService => return Some(ExitReason::ShutdownRequested),
        }
        None
    }

    /// Closes every bridge, tells the shell, and waits (bounded) for the message to go out.
    async fn exit(mut self) {
        drop(self.state.drain());
        self.send(ServiceToShell::ServiceExiting);
        if let Some(shell) = self.shell.take() {
            let Shell {
                outbound,
                shutdown,
                writer,
                ..
            } = shell;
            // The writer drains what is queued, then sees the queue closed.
            drop(outbound);
            let joined = tokio::task::spawn_blocking(move || writer.join());
            let _ = tokio::time::timeout(WRITE_TIMEOUT + Duration::from_secs(1), joined).await;
            shutdown.shutdown();
        }
    }
}
