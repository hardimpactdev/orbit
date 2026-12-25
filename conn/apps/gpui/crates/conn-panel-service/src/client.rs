//! Commander's side of the service: attach to the running service, or start one.
//!
//! [`PanelServiceClient::connect_or_start`] loops within its [`ReadLimit`] (an absolute deadline
//! and a cancel flag):
//!
//! 1. **Probe.** Connect to the socket and authenticate the service
//!    ([`PeerRequirement::for_role`]`(`[`PeerRole::PanelService`]`)`): release builds require the
//!    Developer ID signature (not pinned to one build); development builds accept a same-user
//!    peer in the `0700` directory only when it holds the directory's lock
//!    ([`ipc::host_lock_holder_pid`]), runs exactly this executable (canonical
//!    [`process_path`]), and both the code it runs (as the kernel reports it) and this executable
//!    have a code directory hash. Another
//!    path, a missing hash or an unsafe lock file is refused at once, never replaced. A service
//!    that exited or closed the connection meanwhile is contention: look again. Then the frozen
//!    `HELLO`.
//! 2. **Replace** a service of another protocol version or, in development, another build of the
//!    same executable (unequal hashes): revalidate it on a fresh authenticated connection, send
//!    `SHUTDOWN` (`replaced`) as the first frame, take `SHUTDOWN` (`service_exiting`) or the end
//!    of the stream, then wait until its lock is free and its process gone, probing all along so
//!    a successor is attached to at once.
//! 3. **Start** one when nothing answers and the lock is free: spawn the executable detached and
//!    read its `stdout` up to `READY`. A service that ends its output before `READY` gets a
//!    bounded natural-exit wait: `75` (another service won the lock) is contention, and the loop
//!    looks for the winner, or starts again when the lock is free with no winner. After `READY`
//!    the service that answers must be the one spawned, or it is reaped and the loop probes
//!    again.
//!
//! A lock held by something that does not answer yet is contention too. Dropping the client (or
//! [`PanelServiceClient::detach`]) only disconnects: the service keeps its sessions for their
//! disconnect grace, and a service this client spawned is reaped whenever it exits.
//! [`PanelServiceClient::shutdown`] stops the service.
//!
//! **Full duplex.** [`PanelServiceClient::split`] hands the connection to a dedicated reader
//! ([`ClientReader`], which blocks until a whole message arrived, however late or fragmented its
//! frames) and a dedicated writer ([`ClientWriter`], each message written whole within
//! [`WRITE_TIMEOUT`]), each on a handle of its own ([`Connection::try_clone`]), and keeps the
//! service process and an independent way to close the connection in a [`ClientControl`]. A read
//! is never cut by a deadline in the middle of a frame; a frame cut any other way poisons the
//! connection for both halves (`conn_web::ipc`), and either half's failure means the service is
//! gone.

use crate::READY_LINE;
use crate::channel::{ChannelMismatch, channel_name, check_build_channel};
use crate::daemon::WRITE_TIMEOUT;
use conn_panel_service_proto::{
    Chunker, CodecError, Hello, HelloReply, Preamble, Reassembler, ServiceToShell, ShellToService,
    ShutdownReason, decode_preamble, encode_preamble,
};
use conn_web::AppChannel;
use conn_web::ipc::{
    self, Connection, IpcError, PeerIdentity, PeerRejection, PeerRequirement, PeerRole, ReadLimit,
    RunningCode, ShutdownHandle,
};
use conn_web::spawn::{Exit, Spawned, SpawnedChild, process_path, spawn_detached};
use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use thiserror::Error;

/// How long [`PanelServiceClient::connect_or_start`] tries when its limit has no deadline.
pub const DEFAULT_CONNECT_BUDGET: Duration = Duration::from_secs(30);
/// How long a spawned service may take to print `READY`.
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a service may take to exit on its own before it is killed: one that ended its
/// output before `READY`, or one asked to shut down. It covers the bounded stop of its MCP
/// servers ([`crate::daemon::MCP_TEARDOWN`]), so no server is orphaned by the kill.
pub const DEFAULT_EXIT_GRACE: Duration = Duration::from_secs(12);
/// How long the `HELLO` exchange may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// The pause between probes.
const PROBE_POLL: Duration = Duration::from_millis(50);
/// How much of a failed service's `stderr` an error keeps.
const STDERR_TAIL_BYTES: usize = 4096;

/// Where the service lives and how to start it.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    /// The `conn-panel-service` executable.
    pub executable: PathBuf,
    /// The socket directory.
    pub socket_dir: PathBuf,
    /// The channel; it must be this build's.
    pub channel: AppChannel,
    /// `--disconnect-grace-ms` for a service this client starts; `None` keeps the default.
    pub disconnect_grace: Option<Duration>,
    /// `--idle-exit-ms` for a service this client starts; `None` keeps the default.
    pub idle_exit: Option<Duration>,
    /// How long a spawned service may take to print `READY`.
    pub ready_timeout: Duration,
    /// See [`DEFAULT_EXIT_GRACE`].
    pub exit_grace: Duration,
    /// More arguments for a service this client starts (development test hooks).
    pub extra_args: Vec<OsString>,
    /// `--log-file` for a service this client starts: its lifecycle log
    /// ([`crate::lifelog`]). Its folder must exist; the service never creates it.
    pub log_file: Option<PathBuf>,
}

impl ClientOptions {
    /// The options for `executable` in `channel`'s default socket directory.
    ///
    /// # Errors
    ///
    /// As [`crate::channel::default_socket_dir`].
    pub fn new(executable: PathBuf, channel: AppChannel) -> io::Result<Self> {
        let socket_dir = crate::channel::default_socket_dir(channel, &executable)?;
        Ok(Self::with_socket_dir(executable, socket_dir, channel))
    }

    /// The options for `executable` with an explicit socket directory.
    #[must_use]
    pub fn with_socket_dir(executable: PathBuf, socket_dir: PathBuf, channel: AppChannel) -> Self {
        Self {
            executable,
            socket_dir,
            channel,
            disconnect_grace: None,
            idle_exit: None,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            exit_grace: DEFAULT_EXIT_GRACE,
            extra_args: Vec::new(),
            log_file: None,
        }
    }

    fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "--channel".into(),
            channel_name(self.channel).into(),
            "--socket-dir".into(),
            self.socket_dir.clone().into(),
        ];
        if let Some(grace) = self.disconnect_grace {
            args.push("--disconnect-grace-ms".into());
            args.push(grace.as_millis().to_string().into());
        }
        if let Some(idle) = self.idle_exit {
            args.push("--idle-exit-ms".into());
            args.push(idle.as_millis().to_string().into());
        }
        if let Some(path) = &self.log_file {
            args.push("--log-file".into());
            args.push(path.clone().into());
        }
        args.extend(self.extra_args.iter().cloned());
        args
    }
}

/// Why the client could not reach the service.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The options name another channel than this build's.
    #[error(transparent)]
    Channel(#[from] ChannelMismatch),
    /// The socket, its directory or its lock failed, or a peer failed authentication.
    #[error("panel service socket: {0}")]
    Ipc(IpcError),
    /// The service refused this client for a reason a restart does not fix.
    #[error("the panel service refused the connection: {0:?}")]
    Refused(ShutdownReason),
    /// The service answering is not one this client trusts; it is left alone.
    #[error("the panel service is not trusted: {0}")]
    Untrusted(String),
    /// A spawned service failed before `READY`.
    #[error("the panel service did not start: {0}")]
    Launch(String),
    /// The deadline passed.
    #[error("timed out: {0}")]
    TimedOut(String),
    /// The cancel flag was set.
    #[error("cancelled")]
    Cancelled,
    /// A message could not be encoded or decoded.
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// The service closed the connection.
    #[error("the panel service closed the connection")]
    Disconnected,
}

impl From<IpcError> for ClientError {
    fn from(err: IpcError) -> Self {
        match err {
            // A stream cut mid-frame was shut down: the service is as gone as after a clean end.
            IpcError::Disconnected | IpcError::Poisoned => Self::Disconnected,
            IpcError::Cancelled => Self::Cancelled,
            IpcError::TimedOut => Self::TimedOut("waiting for the panel service".into()),
            other => Self::Ipc(other),
        }
    }
}

/// A connection to the service.
#[derive(Debug)]
pub struct PanelServiceClient {
    connection: Option<Connection>,
    peer: PeerIdentity,
    chunker: Chunker,
    reassembler: Reassembler,
    /// The service, when this client spawned it.
    child: Option<SpawnedChild>,
    exit_grace: Duration,
}

/// What a development build knows about the peer beyond its authentication.
#[derive(Debug, PartialEq, Eq)]
enum Identity {
    /// This executable, this build.
    Trusted,
    /// This executable's path, another build of it.
    Rebuilt,
    /// Not decidable yet (the lock's pid is not written, or names another process), or the
    /// service is leaving.
    Transient(String),
}

fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// See the module docs, step 1.
fn check_identity(
    options: &ClientOptions,
    connection: &Connection,
) -> Result<Identity, ClientError> {
    let peer = connection.peer();
    if options.channel == AppChannel::Release {
        // The Developer ID requirement already held; a release service is not pinned to a build.
        return Ok(Identity::Trusted);
    }
    let Ok(peer_pid) = u32::try_from(peer.pid) else {
        return Err(ClientError::Untrusted(format!("peer pid {}", peer.pid)));
    };
    match ipc::host_lock_holder_pid(&options.socket_dir)? {
        Some(holder) if holder == peer_pid => {}
        Some(holder) => {
            return Ok(Identity::Transient(format!(
                "the service {peer_pid} is not the lock holder {holder}"
            )));
        }
        None => {
            return Ok(Identity::Transient(
                "the lock holder has not written its pid".into(),
            ));
        }
    }
    let Some(peer_path) = process_path(peer_pid) else {
        return Ok(Identity::Transient(format!(
            "the service {peer_pid} exited"
        )));
    };
    let ours = canonical(&options.executable).ok_or_else(|| {
        ClientError::Untrusted(format!("{} does not resolve", options.executable.display()))
    })?;
    if canonical(&peer_path).as_ref() != Some(&ours) {
        return Err(ClientError::Untrusted(format!(
            "the service runs {}, not {}",
            peer_path.display(),
            ours.display()
        )));
    }
    // What the kernel runs, not what the file says now: a rebuild at the same path changes the
    // file under a service still running the old build.
    let expected = ipc::executable_cdhash(&ours).ok_or_else(|| {
        ClientError::Untrusted(format!("{} has no code directory hash", ours.display()))
    })?;
    judge_code(
        connection.peer_running_code(),
        &expected,
        connection.peer_closed(),
    )
}

/// [`check_identity`] of the lock holder at this executable's path, by the code it runs. Only a
/// process that is gone, or a signed one that `closed` the connection, is leaving: unsigned code
/// in a live process is refused whatever its socket does.
fn judge_code(code: RunningCode, expected: &[u8], closed: bool) -> Result<Identity, ClientError> {
    match code {
        RunningCode::Unsigned => Err(ClientError::Untrusted(
            "the service has no code directory hash".into(),
        )),
        RunningCode::Exited => Ok(Identity::Transient("the service exited".into())),
        RunningCode::Cdhash(_) if closed => Ok(Identity::Transient(
            "the service closed the connection".into(),
        )),
        RunningCode::Cdhash(theirs) if theirs == expected => Ok(Identity::Trusted),
        RunningCode::Cdhash(_) => Ok(Identity::Rebuilt),
    }
}

/// One look at the socket.
enum Probe {
    Attached(PanelServiceClient),
    Absent,
    Busy(String),
    Replace { pid: i32, why: String },
}

/// One spawn.
enum Launch {
    Started(PanelServiceClient),
    Contention(String),
}

/// After a replacement.
enum Reboot {
    Attached(PanelServiceClient),
    Again,
}

fn requirement() -> PeerRequirement {
    PeerRequirement::for_role(PeerRole::PanelService)
}

fn cancelled(cancel: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
}

/// An authenticated connection, or `None` when nothing answers on the socket.
fn connect(options: &ClientOptions) -> Result<Option<Connection>, ClientError> {
    match ipc::connect(&options.socket_dir, &requirement()) {
        Ok(connection) => Ok(Some(connection)),
        Err(IpcError::Io(err))
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        // It stopped listening before it could be identified: the kernel names no peer for a
        // closed socket.
        Err(IpcError::PeerRejected(PeerRejection::Credentials(_))) => Ok(None),
        Err(err) => Err(ClientError::Ipc(err)),
    }
}

fn probe(options: &ClientOptions, limit: ReadLimit<'_>) -> Result<Probe, ClientError> {
    let Some(mut connection) = connect(options)? else {
        return Ok(Probe::Absent);
    };
    let peer = connection.peer().clone();
    match check_identity(options, &connection)? {
        Identity::Transient(why) => return Ok(Probe::Busy(why)),
        Identity::Rebuilt => {
            return Ok(Probe::Replace {
                pid: peer.pid,
                why: "the service is another build of this executable".into(),
            });
        }
        Identity::Trusted => {}
    }
    let local = Hello::new(channel_name(options.channel));
    let deadline = (Instant::now() + HANDSHAKE_TIMEOUT)
        .min(limit.deadline.unwrap_or(Instant::now() + HANDSHAKE_TIMEOUT));
    let hello = encode_preamble(&Preamble::Hello(local.clone()))?;
    if connection
        .send_raw_frame_until(&hello, Some(deadline))
        .is_err()
    {
        return Ok(Probe::Busy("the service closed during the HELLO".into()));
    }
    let reply = match connection.recv_raw_frame_limited(ReadLimit::new(deadline, limit.cancel)) {
        Ok(reply) => reply,
        Err(IpcError::Cancelled) => return Err(ClientError::Cancelled),
        Err(err) => return Ok(Probe::Busy(format!("no HELLO reply: {err}"))),
    };
    let Ok(reply) = decode_preamble::<HelloReply>(&reply) else {
        return Ok(Probe::Busy("a malformed HELLO reply".into()));
    };
    match reply.refused {
        Some(ShutdownReason::ProtocolMismatch) => Ok(Probe::Replace {
            pid: peer.pid,
            why: format!(
                "the service speaks protocol {}, this client {}",
                reply.protocol_version, local.protocol_version
            ),
        }),
        Some(ShutdownReason::ChannelMismatch) => {
            Err(ClientError::Refused(ShutdownReason::ChannelMismatch))
        }
        Some(other) => Ok(Probe::Busy(format!("the service refused: {other:?}"))),
        None if reply.protocol_version != local.protocol_version => Ok(Probe::Replace {
            pid: peer.pid,
            why: format!("the service speaks protocol {}", reply.protocol_version),
        }),
        None if reply.channel != local.channel => {
            Err(ClientError::Refused(ShutdownReason::ChannelMismatch))
        }
        None => Ok(Probe::Attached(PanelServiceClient {
            connection: Some(connection),
            peer,
            chunker: Chunker::new(),
            reassembler: Reassembler::new(),
            child: None,
            exit_grace: options.exit_grace,
        })),
    }
}

/// Whether process `pid` still exists (a reaped one does not).
fn alive(pid: i32) -> bool {
    u32::try_from(pid).is_ok_and(|pid| process_path(pid).is_some())
}

/// Collects the last [`STDERR_TAIL_BYTES`] of a pipe until it ends.
fn tail_of(mut pipe: std::fs::File) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut tail = Vec::new();
        let mut chunk = [0u8; 1024];
        while let Ok(read) = pipe.read(&mut chunk) {
            if read == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..read]);
            if tail.len() > STDERR_TAIL_BYTES {
                tail.drain(..tail.len() - STDERR_TAIL_BYTES);
            }
        }
        String::from_utf8_lossy(&tail).trim().to_owned()
    })
}

fn launch(
    options: &ClientOptions,
    limit: ReadLimit<'_>,
    deadline: Instant,
) -> Result<Launch, ClientError> {
    let Spawned {
        mut child,
        stdout,
        stderr,
    } = spawn_detached(&options.executable, &options.args(), None)
        .map_err(|err| ClientError::Launch(format!("{}: {err}", options.executable.display())))?;
    let stderr = tail_of(stderr);
    let (lines_tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    let ready_by = deadline.min(Instant::now() + options.ready_timeout);
    let ready = loop {
        match lines.recv_timeout(Duration::from_millis(25)) {
            Ok(line) if line.trim() == READY_LINE => break true,
            Ok(_) => {}
            Err(RecvTimeoutError::Disconnected) => break false,
            Err(RecvTimeoutError::Timeout) => {
                let gave_up = if cancelled(limit.cancel) {
                    Some(ClientError::Cancelled)
                } else if Instant::now() >= ready_by {
                    Some(ClientError::TimedOut(
                        "the panel service never printed READY".into(),
                    ))
                } else {
                    None
                };
                if let Some(err) = gave_up {
                    let _ = child.wait_or_kill(Duration::ZERO);
                    return Err(err);
                }
            }
        }
    };
    if !ready {
        // It ended its output before `READY`: it is exiting. Let it, within a bound.
        let (status, exit) = child
            .wait_or_kill(options.exit_grace)
            .map_err(|err| ClientError::Launch(format!("waiting for it: {err}")))?;
        let tail = stderr.join().unwrap_or_default();
        if exit == Exit::Natural && status.code() == Some(i32::from(crate::EXIT_ALREADY_RUNNING)) {
            return Ok(Launch::Contention(format!(
                "another service holds the lock: {tail}"
            )));
        }
        return Err(ClientError::Launch(format!("{status}: {tail}")));
    }
    match probe(options, limit)? {
        Probe::Attached(mut client) if u32::try_from(client.peer.pid).ok() == Some(child.id()) => {
            client.child = Some(child);
            Ok(Launch::Started(client))
        }
        other => {
            // Another process answers, or none: this child is not the one to use.
            let why = match &other {
                Probe::Attached(client) => format!("the service {} answered", client.peer.pid),
                Probe::Absent => "nothing answered after READY".to_owned(),
                Probe::Busy(why) | Probe::Replace { why, .. } => why.clone(),
            };
            drop(other);
            child.reap_eventually();
            Ok(Launch::Contention(why))
        }
    }
}

fn reboot(
    options: &ClientOptions,
    target: i32,
    limit: ReadLimit<'_>,
    deadline: Instant,
) -> Result<Reboot, ClientError> {
    // A fresh authenticated connection, revalidated: never ask an impostor, or another process
    // than the one judged, to make way.
    let Some(mut connection) = connect(options)? else {
        return Ok(Reboot::Again);
    };
    if connection.peer().pid != target {
        return Ok(Reboot::Again);
    }
    if let Identity::Transient(_) = check_identity(options, &connection)? {
        return Ok(Reboot::Again);
    }
    let by = deadline.min(Instant::now() + HANDSHAKE_TIMEOUT);
    let shutdown = encode_preamble(&Preamble::Shutdown {
        reason: ShutdownReason::Replaced,
    })?;
    if connection.send_raw_frame_until(&shutdown, Some(by)).is_ok() {
        // `SHUTDOWN` (`service_exiting`), or the end of the stream: either will do.
        if let Err(IpcError::Cancelled) =
            connection.recv_raw_frame_limited(ReadLimit::new(by, limit.cancel))
        {
            return Err(ClientError::Cancelled);
        }
    }
    drop(connection);
    loop {
        if cancelled(limit.cancel) {
            return Err(ClientError::Cancelled);
        }
        match probe(options, limit)? {
            Probe::Attached(client) if client.peer.pid != target => {
                return Ok(Reboot::Attached(client));
            }
            Probe::Replace { pid, .. } if pid != target => return Ok(Reboot::Again),
            _ => {}
        }
        if !ipc::host_lock_is_held(&options.socket_dir)? && !alive(target) {
            return Ok(Reboot::Again);
        }
        if Instant::now() >= deadline {
            return Err(ClientError::TimedOut(format!(
                "the replaced panel service {target} did not exit"
            )));
        }
        std::thread::sleep(PROBE_POLL);
    }
}

impl PanelServiceClient {
    /// Attaches to the service, or starts one (see the module docs), within `limit`: its
    /// deadline ([`DEFAULT_CONNECT_BUDGET`] when it has none) bounds the whole loop, and its
    /// cancel flag ends it.
    ///
    /// # Errors
    ///
    /// [`ClientError::Channel`] when `options.channel` is not this build's,
    /// [`ClientError::Untrusted`] or [`ClientError::Ipc`] for a service or directory that is
    /// refused (never replaced), [`ClientError::Launch`] when a spawned service failed,
    /// [`ClientError::TimedOut`] or [`ClientError::Cancelled`].
    pub fn connect_or_start(
        options: &ClientOptions,
        limit: ReadLimit<'_>,
    ) -> Result<Self, ClientError> {
        check_build_channel(options.channel)?;
        let deadline = limit
            .deadline
            .unwrap_or_else(|| Instant::now() + DEFAULT_CONNECT_BUDGET);
        let limit = ReadLimit::new(deadline, limit.cancel);
        ipc::ensure_private_dir(&options.socket_dir)?;
        loop {
            if cancelled(limit.cancel) {
                return Err(ClientError::Cancelled);
            }
            let last = match probe(options, limit)? {
                Probe::Attached(client) => return Ok(client),
                Probe::Replace { pid, why } => match reboot(options, pid, limit, deadline)? {
                    Reboot::Attached(client) => return Ok(client),
                    Reboot::Again => why,
                },
                Probe::Busy(why) => why,
                Probe::Absent if ipc::host_lock_is_held(&options.socket_dir)? => {
                    "a service holds the lock but does not answer yet".to_owned()
                }
                Probe::Absent => match launch(options, limit, deadline)? {
                    Launch::Started(client) => return Ok(client),
                    // Look for the winner, or start again, at once.
                    Launch::Contention(_) if Instant::now() < deadline => continue,
                    Launch::Contention(why) => why,
                },
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ClientError::TimedOut(last));
            }
            std::thread::sleep(left.min(PROBE_POLL));
        }
    }

    /// Attaches to a service that runs already, within `limit`, and never starts or replaces
    /// one: `Ok(None)` when nothing answers, when a service of another protocol version or build
    /// answers (only [`PanelServiceClient::connect_or_start`] replaces it), or when the lock is
    /// held by a service that does not answer before the deadline. A Commander that recovers its
    /// sessions after a restart uses it, so recovery alone never spawns a service.
    ///
    /// # Errors
    ///
    /// As [`PanelServiceClient::connect_or_start`], except that nothing is launched.
    pub fn connect_existing(
        options: &ClientOptions,
        limit: ReadLimit<'_>,
    ) -> Result<Option<Self>, ClientError> {
        check_build_channel(options.channel)?;
        let deadline = limit
            .deadline
            .unwrap_or_else(|| Instant::now() + HANDSHAKE_TIMEOUT);
        let limit = ReadLimit::new(deadline, limit.cancel);
        if !options.socket_dir.is_dir() {
            return Ok(None);
        }
        loop {
            if cancelled(limit.cancel) {
                return Err(ClientError::Cancelled);
            }
            match probe(options, limit)? {
                Probe::Attached(client) => return Ok(Some(client)),
                Probe::Replace { .. } => return Ok(None),
                Probe::Absent if !ipc::host_lock_is_held(&options.socket_dir)? => {
                    return Ok(None);
                }
                Probe::Absent | Probe::Busy(_) => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(left.min(PROBE_POLL));
        }
    }

    /// The service, as authenticated.
    #[must_use]
    pub fn peer(&self) -> &PeerIdentity {
        &self.peer
    }

    /// The service's process id.
    #[must_use]
    pub fn service_pid(&self) -> u32 {
        self.peer.pid.unsigned_abs()
    }

    /// Whether this client spawned the service it is connected to.
    #[must_use]
    pub fn spawned_service(&self) -> bool {
        self.child.is_some()
    }

    /// Sends `command`, written whole within the service's write timeout.
    ///
    /// # Errors
    ///
    /// [`ClientError::Disconnected`] when the service is gone or does not read, or
    /// [`ClientError::Codec`].
    pub fn send(&mut self, command: &ShellToService) -> Result<(), ClientError> {
        let connection = self.connection.as_mut().ok_or(ClientError::Disconnected)?;
        send_on(connection, &mut self.chunker, command)
    }

    /// Receives the next message within `limit`.
    ///
    /// # Errors
    ///
    /// [`ClientError::Disconnected`] when the service closed the connection (or an earlier frame
    /// was cut), [`ClientError::TimedOut`], [`ClientError::Cancelled`], or
    /// [`ClientError::Codec`] for a malformed message (drop the client then). A deadline or
    /// cancel that cuts a frame poisons the connection: every later call is `Disconnected`.
    pub fn recv(&mut self, limit: ReadLimit<'_>) -> Result<ServiceToShell, ClientError> {
        let connection = self.connection.as_mut().ok_or(ClientError::Disconnected)?;
        recv_on(connection, &mut self.reassembler, limit)
    }

    /// Splits the client into a reader, a writer and their control, for one thread each (see
    /// the module docs). A service this client spawned goes with the control.
    ///
    /// # Errors
    ///
    /// [`ClientError::Disconnected`] when the connection is gone, or [`ClientError::Ipc`] when
    /// its socket could not be duplicated (the client is closed then).
    pub fn split(mut self) -> Result<SplitClient, ClientError> {
        let connection = self.connection.take().ok_or(ClientError::Disconnected)?;
        let halves = connection.try_clone().and_then(|writer| {
            let shutdown = connection.shutdown_handle()?;
            Ok((writer, shutdown))
        });
        let (writer, shutdown) = match halves {
            Ok(halves) => halves,
            Err(err) => {
                connection.shutdown();
                return Err(ClientError::Ipc(err));
            }
        };
        Ok(SplitClient {
            reader: ClientReader {
                connection,
                reassembler: std::mem::take(&mut self.reassembler),
            },
            writer: ClientWriter {
                connection: writer,
                chunker: std::mem::take(&mut self.chunker),
            },
            control: ClientControl {
                shutdown,
                pid: self.peer.pid,
                child: Mutex::new(self.child.take()),
                exit_grace: self.exit_grace,
            },
        })
    }

    /// Disconnects and leaves the service running; see the module docs.
    pub fn detach(self) {
        drop(self);
    }

    /// Stops the service: sends `ShutdownService`, reads until `ServiceExiting` or the end of
    /// the stream within `limit`, then waits for the process to exit (killing one this client
    /// spawned after the exit grace).
    ///
    /// # Errors
    ///
    /// As [`PanelServiceClient::send`] and [`PanelServiceClient::recv`], or
    /// [`ClientError::TimedOut`] when the process did not exit.
    pub fn shutdown(mut self, limit: ReadLimit<'_>) -> Result<(), ClientError> {
        self.send(&ShellToService::ShutdownService)?;
        loop {
            match self.recv(limit) {
                Ok(ServiceToShell::ServiceExiting) | Err(ClientError::Disconnected) => break,
                Ok(_) => {}
                Err(err) => return Err(err),
            }
        }
        if let Some(connection) = self.connection.take() {
            connection.shutdown();
        }
        wait_for_exit(self.child.take(), self.peer.pid, self.exit_grace)
    }
}

/// Encodes `command` and writes its frames whole within [`WRITE_TIMEOUT`].
fn send_on(
    connection: &mut Connection,
    chunker: &mut Chunker,
    command: &ShellToService,
) -> Result<(), ClientError> {
    let frames = chunker.encode(command, &[])?;
    let deadline = Instant::now() + WRITE_TIMEOUT;
    for frame in frames {
        connection.send_raw_frame_until(&frame, Some(deadline))?;
    }
    Ok(())
}

/// Reads frames within `limit` until one completes a message.
fn recv_on(
    connection: &mut Connection,
    reassembler: &mut Reassembler,
    limit: ReadLimit<'_>,
) -> Result<ServiceToShell, ClientError> {
    loop {
        let frame = connection.recv_raw_frame_limited(limit)?;
        if let Some(message) = reassembler.push(&frame)? {
            let mut decoded: ServiceToShell = message.decode()?;
            decoded.put_body(message.body);
            return Ok(decoded);
        }
    }
}

/// Waits for the service to exit once its connection is closed: a `child` this client spawned
/// is killed after `grace`; another process is only watched.
fn wait_for_exit(
    child: Option<SpawnedChild>,
    pid: i32,
    grace: Duration,
) -> Result<(), ClientError> {
    if let Some(mut child) = child {
        child
            .wait_or_kill(grace)
            .map_err(|err| ClientError::Launch(format!("waiting for the service: {err}")))?;
        return Ok(());
    }
    let deadline = Instant::now() + grace;
    while alive(pid) {
        if Instant::now() >= deadline {
            return Err(ClientError::TimedOut(format!(
                "the panel service {pid} did not exit"
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// A client split for full duplex ([`PanelServiceClient::split`]).
#[derive(Debug)]
pub struct SplitClient {
    /// The receiving half, for a dedicated reader thread.
    pub reader: ClientReader,
    /// The sending half, for a dedicated writer thread.
    pub writer: ClientWriter,
    /// Closes the connection from any thread and owns the service process.
    pub control: ClientControl,
}

/// The receiving half of a split client.
#[derive(Debug)]
pub struct ClientReader {
    connection: Connection,
    reassembler: Reassembler,
}

impl ClientReader {
    /// A reader on its own handle of an authenticated connection that spoke the preamble already.
    #[must_use]
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            reassembler: Reassembler::new(),
        }
    }

    /// Waits as long as it takes for the next whole message.
    ///
    /// # Errors
    ///
    /// [`ClientError::Disconnected`] when the connection ended, was closed
    /// ([`ClientControl::disconnect`]) or was cut mid-frame by either half, or
    /// [`ClientError::Codec`] / [`ClientError::Ipc`] for a malformed message. Every error ends
    /// the connection.
    pub fn recv(&mut self) -> Result<ServiceToShell, ClientError> {
        self.recv_limited(ReadLimit::default())
    }

    /// [`ClientReader::recv`] within `limit`; see [`PanelServiceClient::recv`].
    ///
    /// # Errors
    ///
    /// As [`PanelServiceClient::recv`].
    pub fn recv_limited(&mut self, limit: ReadLimit<'_>) -> Result<ServiceToShell, ClientError> {
        recv_on(&mut self.connection, &mut self.reassembler, limit)
    }
}

/// The sending half of a split client.
#[derive(Debug)]
pub struct ClientWriter {
    connection: Connection,
    chunker: Chunker,
}

impl ClientWriter {
    /// A writer on its own handle of an authenticated connection that spoke the preamble already.
    #[must_use]
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            chunker: Chunker::new(),
        }
    }

    /// Sends `command`, written whole within the service's write timeout.
    ///
    /// # Errors
    ///
    /// As [`PanelServiceClient::send`]. A message cut part-way poisons the connection, so the
    /// reader ends too.
    pub fn send(&mut self, command: &ShellToService) -> Result<(), ClientError> {
        send_on(&mut self.connection, &mut self.chunker, command)
    }
}

/// What the owner of a split client keeps: an independent way to close the connection and the
/// service process. Dropping it closes the connection and reaps a spawned service whenever it
/// exits, leaving the service running.
#[derive(Debug)]
pub struct ClientControl {
    shutdown: ShutdownHandle,
    pid: i32,
    child: Mutex<Option<SpawnedChild>>,
    exit_grace: Duration,
}

impl ClientControl {
    /// A control over `shutdown` for the service process `pid` this client did not spawn.
    #[must_use]
    pub fn new(shutdown: ShutdownHandle, pid: i32, exit_grace: Duration) -> Self {
        Self {
            shutdown,
            pid,
            child: Mutex::new(None),
            exit_grace,
        }
    }

    /// The service's process id.
    #[must_use]
    pub fn service_pid(&self) -> u32 {
        self.pid.unsigned_abs()
    }

    /// Closes the connection both ways: a blocked read or write ends at once, and the service
    /// sees this shell go. Idempotent.
    pub fn disconnect(&self) {
        self.shutdown.shutdown();
    }

    /// Closes the connection, then waits for a service that was asked to stop to exit, killing
    /// one this client spawned after the exit grace.
    ///
    /// # Errors
    ///
    /// [`ClientError::TimedOut`] when the process did not exit, or [`ClientError::Launch`] when
    /// waiting for it failed.
    pub fn wait_exit(&self) -> Result<(), ClientError> {
        self.disconnect();
        let child = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        wait_for_exit(child, self.pid, self.exit_grace)
    }
}

impl Drop for ClientControl {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(child) = child {
            child.reap_eventually();
        }
    }
}

impl Drop for PanelServiceClient {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.shutdown();
        }
        if let Some(child) = self.child.take() {
            child.reap_eventually();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This test process serves the socket, so it is the lock holder and runs `executable`.
    #[test]
    fn a_service_that_closed_the_connection_while_it_holds_the_lock_is_contention() {
        let root = tempfile::tempdir().expect("tempdir");
        let options = ClientOptions::with_socket_dir(
            std::env::current_exe().expect("exe"),
            root.path().join("ns"),
            AppChannel::Dev,
        );
        let server = ipc::IpcServer::bind(&options.socket_dir, requirement()).expect("bind");
        let connection = connect(&options).expect("connect").expect("answers");
        let accepted = server.accept_raw().expect("accept");
        assert_eq!(
            check_identity(&options, &connection).expect("open"),
            Identity::Trusted
        );

        drop(accepted);
        assert!(alive(connection.peer().pid), "the service still runs");
        assert_eq!(
            ipc::host_lock_holder_pid(&options.socket_dir).expect("lock"),
            Some(std::process::id()),
            "and still holds its lock"
        );
        let closed = check_identity(&options, &connection);
        assert!(matches!(closed, Ok(Identity::Transient(_))), "{closed:?}");
    }

    /// Apple silicon runs no unsigned process, so the kernel's answer about one is given here.
    #[test]
    fn only_unsigned_code_in_a_live_service_is_refused() {
        let ours = [7; 20];
        for closed in [false, true] {
            let refused = judge_code(RunningCode::Unsigned, &ours, closed);
            assert!(
                matches!(&refused, Err(ClientError::Untrusted(why))
                    if why == "the service has no code directory hash"),
                "closed {closed}: {refused:?}"
            );
            let exited = judge_code(RunningCode::Exited, &ours, closed);
            assert!(matches!(exited, Ok(Identity::Transient(_))), "{exited:?}");
        }
        let running = |hash: [u8; 20], closed| {
            judge_code(RunningCode::Cdhash(hash.to_vec()), &ours, closed).expect("signed")
        };
        assert_eq!(running(ours, false), Identity::Trusted);
        assert_eq!(running([8; 20], false), Identity::Rebuilt);
        assert!(matches!(running([8; 20], true), Identity::Transient(_)));
    }
}
