//! The host's I/O: the authenticated socket, one reader thread per client, and the registry loop.
//!
//! - An accept thread takes authenticated connections from [`IpcServer`] and runs each `HELLO`
//!   handshake on a thread of its own, so a slow or hostile client cannot stall the others. A
//!   mismatched `HELLO` gets the preamble's `SHUTDOWN` and is dropped.
//! - Each accepted client gets a reader thread that decodes [`ClientToHost`] messages.
//! - One loop owns the [`Registry`] and every client's send half: it applies messages in arrival
//!   order, drains backend events, paints frames, and sends what the registry queued. A client
//!   whose connection fails is detached from its pages; the pages live on.
//! - `ShutdownHost` closes every page, sends every client `SHUTDOWN` (`host_exiting`), and returns.

use crate::backend::PageBackend;
use crate::registry::{ConnId, Registry};
use conn_web::ipc::{Connection, IpcError, IpcServer, PeerRequirement};
use conn_web_proto::{ClientToHost, Hello, HostToClient, RejectReason, ShutdownReason};
use std::collections::BTreeMap;
use std::os::fd::AsFd as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How the daemon runs.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    /// The private socket directory.
    pub socket_dir: PathBuf,
    /// What a client must prove.
    pub requirement: PeerRequirement,
    /// This host's `HELLO`.
    pub hello: Hello,
    /// The time between paint passes.
    pub frame_interval: Duration,
    /// How long a client may take to send its `HELLO`.
    pub handshake_timeout: Duration,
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

enum Event {
    Connected(Connection),
    Message(ConnId, ClientToHost),
    Malformed(ConnId),
    Gone(ConnId),
}

/// Binds the socket and serves clients until one sends `ShutdownHost`. `ready` runs once the
/// socket accepts connections. Returns the backend, every page closed, for its own shutdown.
///
/// # Errors
///
/// [`DaemonError::Bind`] when another host serves the directory or it is not private.
pub fn run<B: PageBackend>(
    config: &DaemonConfig,
    backend: B,
    ready: impl FnOnce(),
) -> Result<B, DaemonError> {
    let server = IpcServer::bind(&config.socket_dir, config.requirement.clone())
        .map_err(DaemonError::Bind)?;
    let (tx, rx) = mpsc::channel::<Event>();
    let stop = Arc::new(AtomicBool::new(false));
    let acceptor = spawn_acceptor(server, config, tx.clone(), Arc::clone(&stop))?;
    ready();

    let mut registry = Registry::new(backend);
    let mut clients: BTreeMap<ConnId, Connection> = BTreeMap::new();
    let mut next_conn: ConnId = 1;
    let mut next_paint = Instant::now();
    while !registry.is_shutting_down() {
        let wait = next_paint.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(Event::Connected(conn)) => {
                let id = next_conn;
                next_conn += 1;
                match conn.try_clone() {
                    Ok(reader) => {
                        spawn_reader(id, reader, tx.clone());
                        clients.insert(id, conn);
                    }
                    Err(err) => eprintln!("conn-cef-host: client {id}: {err}"),
                }
            }
            Ok(Event::Message(id, message)) => {
                if clients.contains_key(&id) {
                    registry.handle(id, message);
                }
            }
            Ok(Event::Malformed(id)) => {
                if let Some(conn) = clients.get_mut(&id) {
                    let _ = conn.send_message(
                        &HostToClient::Rejected {
                            request: None,
                            page: None,
                            reason: RejectReason::InvalidArgument,
                        },
                        None,
                    );
                }
            }
            Ok(Event::Gone(id)) => {
                if clients.remove(&id).is_some() {
                    registry.disconnected(id);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        registry.pump_backend();
        if Instant::now() >= next_paint {
            registry.paint();
            next_paint = Instant::now() + config.frame_interval;
        }
        flush(&mut registry, &mut clients);
    }

    stop.store(true, Ordering::Release);
    for (_, conn) in std::mem::take(&mut clients) {
        conn.close(ShutdownReason::HostExiting);
    }
    let _ = acceptor.join();
    Ok(registry.into_backend())
}

/// Sends what the registry queued; a client that cannot be reached is detached.
fn flush<B: PageBackend>(registry: &mut Registry<B>, clients: &mut BTreeMap<ConnId, Connection>) {
    loop {
        let outbound = registry.take_outbound();
        if outbound.is_empty() {
            return;
        }
        let mut gone = Vec::new();
        for message in outbound {
            let Some(conn) = clients.get_mut(&message.to) else {
                continue;
            };
            let fd = message.fd.as_ref().map(|fd| fd.as_fd());
            if conn.send_message(&message.message, fd).is_err() {
                gone.push(message.to);
            }
        }
        for id in gone {
            if let Some(conn) = clients.remove(&id) {
                conn.shutdown();
                registry.disconnected(id);
            }
        }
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
    std::thread::Builder::new()
        .name("conn-cef-host-accept".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match server.accept_timeout(Duration::from_millis(100)) {
                    Ok(conn) => {
                        let (tx, hello) = (tx.clone(), hello.clone());
                        std::thread::spawn(move || handshake(conn, &hello, timeout, &tx));
                    }
                    Err(IpcError::Io(err)) if err.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(err) => eprintln!("conn-cef-host: refused a client: {err}"),
                }
            }
            // Dropping the server removes the socket file and releases the lock.
        })
        .map_err(DaemonError::Spawn)
}

fn handshake(mut conn: Connection, hello: &Hello, timeout: Duration, tx: &Sender<Event>) {
    let pid = conn.peer().pid;
    if conn.set_read_timeout(Some(timeout)).is_err() {
        return;
    }
    match conn.handshake(hello) {
        Ok(()) => {
            if conn.set_read_timeout(None).is_ok() {
                let _ = tx.send(Event::Connected(conn));
            }
        }
        Err(err) => {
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
                Err(_) => {
                    let _ = tx.send(Event::Gone(id));
                    return;
                }
            }
        }
    });
}
