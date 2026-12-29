//! A short-lived endpoint for exactly one Incus migration. Never bind or reconfigure
//! core.https_address. An established stream reaches only an upgraded migration websocket.
use super::{ActionError, Part, Ticket, invalid, lan_error};
#[cfg(not(test))]
use crate::executor::firewall::grants;
use crate::executor::{
    bus::{RelayHold, Running},
    firewall::grants::{End, REPLICA, Tuple},
    roles::Settings,
};
use futures::{Sink, SinkExt, Stream, StreamExt};
use orbit_incus::Failure;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, TcpListener},
    num::NonZeroU16,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    sync::{Notify, oneshot},
};
use tokio_websockets::{ClientBuilder, Error, Message, WebSocketStream};
use uuid::Uuid;

struct Session {
    operation: String,
    stop: oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

type Key = (Uuid, Part);

static ACTIVE: Mutex<BTreeMap<Key, Session>> = Mutex::new(BTreeMap::new());

/// The longest a source relay, and the wait on its Incus operation, may last.
pub(super) const TRANSFER: Duration = Duration::from_secs(7200);
/// A result outlives Inner's 1800s copy timeout, so an active copy never loses it.
const RETAIN: Duration = Duration::from_secs(3600);
const MAX_WAITERS: usize = 256;

type Outcome = Result<(), Failure>;
type Shared = Arc<(Mutex<WaitState>, Condvar)>;

enum WaitState {
    Pending,
    Done {
        result: Outcome,
        finished_at: Instant,
    },
}

/// The wait on a source operation, opened with its relay. Incus deletes an operation 5 seconds
/// after it ends and only a wait already open receives its result, so a Finish that arrives
/// after the destination's own checks reads it here. Kept apart from `ACTIVE`, so the end of
/// the streams still releases the listener, grant and swap protection at once.
pub(super) struct WaitEntry {
    operation: String,
    started: Instant,
    state: Shared,
}

impl WaitEntry {
    fn finished_at(&self) -> Option<Instant> {
        match *lock(&self.state.0) {
            WaitState::Pending => None,
            WaitState::Done { finished_at, .. } => Some(finished_at),
        }
    }
}

#[cfg(test)]
impl WaitEntry {
    /// An entry finished at `finished_at`, or still pending.
    pub(super) fn test(operation: &str, finished_at: Option<Instant>, started: Instant) -> Self {
        let state = finished_at.map_or(WaitState::Pending, |finished_at| WaitState::Done {
            result: Ok(()),
            finished_at,
        });
        Self {
            operation: operation.into(),
            started,
            state: Arc::new((Mutex::new(state), Condvar::new())),
        }
    }
}

// Lock order: `WAITERS`, then an entry's state. Never held together with `ACTIVE`.
static WAITERS: Mutex<BTreeMap<Key, WaitEntry>> = Mutex::new(BTreeMap::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Drops results older than [`RETAIN`], then the oldest entries beyond [`MAX_WAITERS`] to make
/// room for one more: finished ones first.
pub(super) fn prune(waiters: &mut BTreeMap<Key, WaitEntry>, now: Instant) {
    waiters.retain(|_, e| {
        e.finished_at()
            .is_none_or(|at| now.saturating_duration_since(at) < RETAIN)
    });
    while waiters.len() >= MAX_WAITERS {
        let done = waiters
            .iter()
            .filter_map(|(id, e)| e.finished_at().map(|at| (at, *id)))
            .min();
        let Some((_, id)) = done.or_else(|| {
            let oldest = waiters.iter().map(|(id, e)| (e.started, *id)).min();
            if let Some((_, id)) = oldest {
                tracing::warn!(generation=%id.0, part=?id.1, "evicting a pending replica source wait");
            }
            oldest
        }) else {
            return;
        };
        waiters.remove(&id);
    }
}

/// Starts waiting on the source operation an open relay serves. `wait` runs on its own thread
/// and must end by the transfer deadline.
pub(super) fn watch(id: Key, operation: &str, wait: impl FnOnce() -> Outcome + Send + 'static) {
    let state: Shared = Arc::new((Mutex::new(WaitState::Pending), Condvar::new()));
    {
        let mut waiters = lock(&WAITERS);
        waiters.remove(&id);
        prune(&mut waiters, Instant::now());
        waiters.insert(
            id,
            WaitEntry {
                operation: operation.into(),
                started: Instant::now(),
                state: Arc::clone(&state),
            },
        );
    }
    let shared = Arc::clone(&state);
    let spawned = std::thread::Builder::new()
        .name("replica-wait".into())
        .spawn(move || {
            let result = wait();
            let (done, changed) = &*shared;
            *lock(done) = WaitState::Done {
                result,
                finished_at: Instant::now(),
            };
            changed.notify_all();
        });
    if spawned.is_err() {
        // Without the thread a Finish waits on Incus itself.
        Receipt { id, state }.consume();
    }
}

/// What a Finish found for its source operation.
pub(super) enum Source {
    /// No wait was opened in this agent process, as after a restart.
    Unwatched,
    /// Incus did not finish in time. The wait stays for a later Finish.
    Running,
    /// Incus finished. The receipt forgets the result once the Finish is done.
    Finished(Outcome, Receipt),
}

pub(super) struct Receipt {
    id: Key,
    state: Shared,
}

impl Receipt {
    pub(super) fn consume(self) {
        let mut waiters = lock(&WAITERS);
        if waiters
            .get(&self.id)
            .is_some_and(|e| Arc::ptr_eq(&e.state, &self.state))
        {
            waiters.remove(&self.id);
        }
    }
}

/// Waits up to `wait` for the source operation of `id`. A different operation is refused, as
/// [`close`] refuses it, and its wait stays.
pub(super) fn settled(id: Key, operation: &str, wait: Duration) -> Result<Source, ActionError> {
    let state = match lock(&WAITERS).get(&id) {
        None => return Ok(Source::Unwatched),
        Some(e) if e.operation != operation => return Err(invalid()),
        Some(e) => Arc::clone(&e.state),
    };
    let (done, changed) = &*state;
    let (guard, _) = changed
        .wait_timeout_while(lock(done), wait, |s| matches!(s, WaitState::Pending))
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let WaitState::Done { result, .. } = &*guard else {
        return Ok(Source::Running);
    };
    let result = result.clone();
    drop(guard);
    Ok(Source::Finished(result, Receipt { id, state }))
}

/// A relay thread's own lifetime. Built first in the thread, so its end by completion, error,
/// cancellation, timeout or panic removes this thread's session (never a later one for the same
/// generation) and then releases the agent's swap protection.
pub(super) struct Live {
    id: Key,
    _hold: RelayHold,
}

impl Live {
    pub(super) fn new(id: Key, hold: RelayHold) -> Self {
        Self { id, _hold: hold }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut active = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active
            .get(&self.id)
            .is_some_and(|s| s.thread.thread().id() == std::thread::current().id())
        {
            active.remove(&self.id);
        }
    }
}

fn restarting() -> ActionError {
    ActionError::coded(
        "instance.replica_busy",
        "The agent is about to restart; no replica relay opens.",
    )
}

#[cfg(test)]
thread_local! {
    /// The Incus socket a relay opened on this thread admits streams to. Tests set a loopback fake.
    pub(super) static TEST_INCUS: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The Incus socket an admitted stream reaches.
fn incus_socket() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_INCUS.with(|p| p.borrow().clone()) {
        return path;
    }
    orbit_incus::DEFAULT_SOCKET.into()
}

pub(super) fn bind(ip: Ipv4Addr, first: u16, reserved: &[u16]) -> Result<TcpListener, ActionError> {
    if first < 1024 {
        return Err(lan_error());
    }
    (first..=first.saturating_add(15))
        .filter(|port| !reserved.contains(port))
        .find_map(|port| TcpListener::bind((ip, port)).ok())
        .ok_or_else(|| ActionError::coded("instance.replica_lan", "No free LAN migration port."))
}

/// The owner of the relay's grant.
fn owner((id, part): Key) -> String {
    match part {
        Part::Container => format!("{REPLICA}{id}"),
        Part::Inner => format!("{REPLICA}{id}:inner"),
    }
}

struct Permit(Option<Settings>, Key);
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(roles) = &self.0
            && grants::release(roles, &owner(self.1)).is_err()
        {
            tracing::warn!(generation=%self.1.0, part=?self.1.1, "retry releasing the replica grant during cleanup");
        }
    }
}

/// A finish must match the specific part's operation. Terminal cleanup may stop either part
/// and also forgets its source wait; a finish leaves that to its own receipt.
/// Answers whether a relay session was still open and had to be stopped.
pub(super) fn close(
    roles: &Settings,
    id: Uuid,
    operation: Option<(Part, &str)>,
) -> Result<bool, ActionError> {
    if let Some((part, op)) = operation {
        return close_part(roles, (id, part), Some(op));
    }
    // Attempt both removals even if the first firewall update fails.
    let root = close_part(roles, (id, Part::Container), None);
    let inner = close_part(roles, (id, Part::Inner), None);
    Ok(root? | inner?)
}

fn close_part(roles: &Settings, id: Key, operation: Option<&str>) -> Result<bool, ActionError> {
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(current) = active.get(&id)
        && operation.is_some_and(|op| current.operation != op)
    {
        return Err(invalid());
    }
    let session = active.remove(&id);
    drop(active);
    let was_active = session.is_some();
    if let Some(session) = session {
        let _ = session.stop.send(());
        let _ = session.thread.join();
    }
    if operation.is_none() {
        lock(&WAITERS).remove(&id);
    }
    grants::release(roles, &owner(id))?;
    Ok(was_active)
}

pub(super) fn open(
    listener: TcpListener,
    peer: Ipv4Addr,
    id: Key,
    operation: &str,
    secrets: &BTreeMap<String, String>,
    roles: Option<&Settings>,
    running: &Running,
) -> Result<(String, u16), ActionError> {
    validate_secrets(secrets)?;
    let incus = incus_socket();
    let addr = listener.local_addr().map_err(|_| lan_error())?;
    listener.set_nonblocking(true).map_err(|_| lan_error())?;
    let cert =
        rcgen::generate_simple_self_signed(vec![addr.ip().to_string()]).map_err(|_| invalid())?;
    #[expect(deprecated, reason = "Use the same ring provider as the agent")]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| invalid())?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .map_err(|_| invalid())?;
    let urls: BTreeSet<_> = secrets
        .values()
        .map(|secret| format!("GET {operation}/websocket?secret={secret} HTTP/1.1"))
        .collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| lan_error())?;
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if active.contains_key(&id) {
        return Err(invalid());
    }
    // Held before the Offer returns its ticket, until the relay thread ends.
    let hold = running.hold_relay().ok_or_else(restarting)?;
    if let Some(settings) = roles {
        let IpAddr::V4(destination) = addr.ip() else {
            return Err(lan_error());
        };
        let tuple = Tuple {
            source: peer,
            destination,
            port: NonZeroU16::new(addr.port()).ok_or_else(lan_error)?,
        };
        let end = End::Until(chrono::Utc::now() + TRANSFER);
        grants::grant(settings, &owner(id), &[tuple], end)?;
    }
    let permit = Permit(roles.cloned(), id);
    let (stop, cancelled) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("replica-pull".into())
        .spawn(move || {
            // The socket, scoped grant and streams go before it, even if the Hub never returned.
            let _live = Live::new(id, hold);
            runtime.block_on(async move {
                let session = serve(
                    listener,
                    peer,
                    tokio_rustls::TlsAcceptor::from(Arc::new(tls)),
                    urls,
                    permit,
                    incus,
                );
                tokio::select! {
                    _ = cancelled => {},
                    _ = tokio::time::timeout(TRANSFER, session) => {},
                }
            });
        })
        .map_err(|_| lan_error())?;
    active.insert(
        id,
        Session {
            operation: operation.into(),
            stop,
            thread,
        },
    );
    Ok((cert.cert.pem(), addr.port()))
}

async fn header(socket: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let mut bytes = Vec::new();
    while bytes.len() < 4096 {
        bytes.push(socket.read_u8().await?);
        if bytes.ends_with(b"\r\n\r\n") {
            return String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into());
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

async fn serve(
    listener: TcpListener,
    peer: Ipv4Addr,
    tls: tokio_rustls::TlsAcceptor,
    mut urls: BTreeSet<String>,
    permit: Permit,
    incus: PathBuf,
) -> io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let mut work = tokio::task::JoinSet::new();
    // Bound the admission window independently of the bulk transfer.
    tokio::time::timeout(Duration::from_secs(90), async {
        while !urls.is_empty() {
            let (tcp, from) = listener.accept().await?;
            if from.ip() != peer {
                continue;
            }
            let mut stream = tls.accept(tcp).await?;
            let text = header(&mut stream).await?;
            let request = text.lines().next().ok_or(io::ErrorKind::InvalidData)?;
            if !urls.remove(request) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let key = text
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                .filter(|s| {
                    s.len() == 24
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c))
                })
                .ok_or(io::ErrorKind::InvalidData)?;
            // Reconstruct the authorized request. Never pass through headers, paths or body bytes.
            let mut local = UnixStream::connect(&incus).await?;
            let upgrade = format!(
                "{request}\r\nHost: unix.socket\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
            );
            local.write_all(upgrade.as_bytes()).await?;
            let reply = header(&mut local).await?;
            if !reply.starts_with("HTTP/1.1 101 ") {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            stream.write_all(reply.as_bytes()).await?;
            work.spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut local).await;
            });
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    // Nobody else gets in without a listener. The grant goes after the streams, since releasing it ends them.
    drop(listener);
    while work.join_next().await.is_some() {}
    drop(permit);
    Ok(())
}

// Stopped containers and filesystem volumes have exactly these two channels.
// Never allow a ticket to supply extra query parameters in an upgrade.
pub(super) fn validate_secrets(secrets: &BTreeMap<String, String>) -> Result<(), ActionError> {
    let control = secrets.get("control").ok_or_else(invalid)?;
    let fs = secrets.get("fs").ok_or_else(invalid)?;
    if secrets.len() != 2
        || control == fs
        || secrets.values().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        })
    {
        return Err(invalid());
    }
    Ok(())
}

fn failed() -> ActionError {
    ActionError::coded(
        "incus.api_failed",
        "Could not connect the replica WebSockets.",
    )
}

fn timeout() -> ActionError {
    ActionError::coded("incus.operation_timeout", "Replica relay timed out.")
}

pub(super) fn bridge(
    ticket: &Ticket,
    operation: &str,
    secrets: &BTreeMap<String, String>,
    until: Instant,
) -> Result<(), ActionError> {
    validate_secrets(secrets)?;
    // The synchronous executor may already be inside Tokio. Keep all four streams
    // on one scoped runtime so an error or timeout drops the whole transfer.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("replica-receive".into())
            .spawn_scoped(scope, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| failed())?;
                runtime.block_on(async {
                    tokio::time::timeout_at(until.into(), connect(ticket, operation, secrets))
                        .await
                        .map_err(|_| timeout())?
                })
            })
            .map_err(|_| failed())?
            .join()
            .map_err(|_| failed())?
    })
}

async fn connect(
    ticket: &Ticket,
    operation: &str,
    secrets: &BTreeMap<String, String>,
) -> Result<(), ActionError> {
    let cert =
        CertificateDer::from_pem_slice(ticket.certificate.as_bytes()).map_err(|_| invalid())?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).map_err(|_| invalid())?;
    #[expect(deprecated, reason = "Use the same ring provider as the agent")]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| invalid())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
    let ip = ticket.plan.source_ip;
    let mut work = tokio::task::JoinSet::new();
    tokio::time::timeout(Duration::from_secs(90), async {
        for channel in ["control", "fs"] {
            let tcp = tokio::net::TcpStream::connect((ip, ticket.port))
                .await
                .map_err(|_| failed())?;
            tcp.set_nodelay(true).map_err(|_| failed())?;
            let stream = tls.connect(ip.into(), tcp).await.map_err(|_| {
                ActionError::coded("incus.api_failed", "Replica relay TLS handshake failed.")
            })?;
            if stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|chain| chain.first())
                != Some(&cert)
            {
                return Err(invalid());
            }
            let secret = ticket.secrets.get(channel).ok_or_else(invalid)?;
            let source = upgrade(stream, &ticket.operation, secret).await?;
            let unix = UnixStream::connect(orbit_incus::DEFAULT_SOCKET)
                .await
                .map_err(|_| failed())?;
            let target = upgrade(unix, operation, &secrets[channel]).await?;
            work.spawn(proxy(source, target));
        }
        Ok(())
    })
    .await
    .map_err(|_| timeout())??;
    // A socket close is not proof of success. The caller checks the Incus operation.
    while let Some(done) = work.join_next().await {
        done.map_err(|_| failed())?;
    }
    Ok(())
}

async fn upgrade<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    operation: &str,
    secret: &str,
) -> Result<WebSocketStream<S>, ActionError> {
    let url = format!("ws://incus{operation}/websocket?secret={secret}");
    ClientBuilder::new()
        .uri(&url)
        .map_err(|_| invalid())?
        .connect_on(stream)
        .await
        .map(|(socket, _)| socket)
        .map_err(|_| failed())
}

// Both ends are servers. Reframe and mask as a client in each direction, preserving
// binary messages and the empty text barriers that delimit filesystem streams.
async fn proxy(
    source: WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    target: WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
) {
    let (to_source, from_source) = source.split();
    let (to_target, from_target) = target.split();
    let closing = Notify::new();
    let transfer = async {
        tokio::try_join!(
            forward(from_source, to_target, &closing),
            forward(from_target, to_source, &closing),
        )
    };
    tokio::pin!(transfer);
    // Bound the entire close handshake, including writes to a stalled peer.
    tokio::select! {
        _ = &mut transfer => {},
        _ = closing.notified() => {
            let _ = tokio::time::timeout(Duration::from_secs(5), transfer).await;
        }
    }
}

async fn forward(
    mut from: impl Stream<Item = Result<Message, Error>> + Unpin,
    mut to: impl Sink<Message, Error = Error> + Unpin,
    closing: &Notify,
) -> Result<(), Error> {
    loop {
        let message = from.next().await.transpose()?;
        let eof = message.is_none();
        let message = message.unwrap_or_else(|| Message::close(None, ""));
        let close = message.is_close();
        if close {
            closing.notify_one();
        } else if !message.is_binary() && !message.is_text() {
            continue; // Ping and pong are hop-local.
        }
        // After peer Close, tokio-websockets queues its own acknowledgement and
        // rejects writes. Still read the other peer's in-flight frames to completion.
        match to.send(message).await {
            Ok(()) | Err(Error::AlreadyClosed) => {}
            Err(e) => return Err(e),
        }
        if close {
            if !eof {
                // Poll once more to flush the queued acknowledgement.
                from.next().await.transpose()?;
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod grants {
    use super::*;
    use crate::executor::firewall::tests::TestKernel;

    pub(super) fn grant(
        roles: &Settings,
        owner: &str,
        tuples: &[Tuple],
        end: End,
    ) -> Result<(), String> {
        TestKernel::default().grant(roles, owner, tuples, end)
    }

    pub(super) fn release(roles: &Settings, owner: &str) -> Result<(), String> {
        TestKernel::default().release(roles, owner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio_websockets::ServerBuilder;

    #[test]
    fn finish_is_part_scoped_and_cleanup_releases_both_parts() {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = crate::executor::tests::ctx().roles;
        roles.state = dir.path().to_string_lossy().into_owned();
        crate::executor::firewall::tests::TestKernel::default()
            .restore(&roles, || Ok(orbit_firewall::policy::PolicyMode::Enforce))
            .unwrap();
        let grants = || crate::executor::firewall::tests::TestKernel::default().owners(&roles);
        let running = Running::default();
        let id = Uuid::new_v4();
        let secrets = BTreeMap::from([("control".into(), "c".into()), ("fs".into(), "f".into())]);
        let start = |part, op| {
            let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let (_, port) = open(
                socket,
                Ipv4Addr::LOCALHOST,
                (id, part),
                op,
                &secrets,
                Some(&roles),
                &running,
            )
            .unwrap();
            watch((id, part), op, || Ok(()));
            port
        };
        let root = start(Part::Container, "root");
        let inner = start(Part::Inner, "inner");
        assert_eq!(grants()[&format!("replica:{id}")][0].port.get(), root);
        let Source::Finished(Ok(()), receipt) =
            settled((id, Part::Container), "root", TRANSFER).unwrap()
        else {
            panic!()
        };
        assert!(close(&roles, id, Some((Part::Container, "root"))).unwrap());
        receipt.consume();
        assert_eq!(grants().len(), 1);
        assert_eq!(
            grants()[&format!("replica:{id}:inner")][0].port.get(),
            inner
        );
        assert!(lock(&ACTIVE).contains_key(&(id, Part::Inner)));
        assert!(matches!(
            settled((id, Part::Inner), "inner", TRANSFER).unwrap(),
            Source::Finished(Ok(()), _)
        ));
        start(Part::Container, "again");
        close(&roles, id, None).unwrap();
        assert!(grants().is_empty());
        assert_eq!(running.relays_now(), 0);
        assert!(!lock(&WAITERS).keys().any(|key| key.0 == id));
    }

    type Socket = WebSocketStream<DuplexStream>;

    fn pair() -> (Socket, Socket) {
        let (client, server) = tokio::io::duplex(64);
        (
            ClientBuilder::new().take_over(client),
            ServerBuilder::new().serve(server),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn clean_eof_still_delivers_the_reverse_completion() {
        let (a, mut source) = pair();
        let (b, mut target) = pair();
        target.get_mut().shutdown().await.unwrap();
        let mut relay = Box::pin(proxy(a, b));
        assert!(futures::poll!(&mut relay).is_pending());
        let relay = tokio::spawn(relay);
        source
            .send(Message::binary(b"done".as_slice()))
            .await
            .unwrap();
        assert_eq!(
            &**target.next().await.unwrap().unwrap().as_payload(),
            b"done"
        );
        assert!(source.next().await.unwrap().unwrap().is_close());
        source.flush().await.unwrap();
        assert!(target.next().await.unwrap().unwrap().is_close());
        relay.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn control_close_drains_source_completion_and_bounds_a_stalled_peer() {
        for stalled in [false, true] {
            let (a, mut source) = pair();
            let (b, mut target) = pair();
            let relay = tokio::spawn(proxy(a, b));
            target.send(Message::close(None, "")).await.unwrap();
            assert!(target.next().await.unwrap().unwrap().is_close());
            let start = tokio::time::Instant::now();
            if !stalled {
                // Larger than the duplex buffer, so the proxy must keep reading.
                source.send(Message::binary(vec![1; 256])).await.unwrap();
            }
            assert!(source.next().await.unwrap().unwrap().is_close());
            if !stalled {
                source.flush().await.unwrap();
            }
            relay.await.unwrap();
            assert_eq!(
                start.elapsed(),
                Duration::from_secs(if stalled { 5 } else { 0 })
            );
        }
    }
}
