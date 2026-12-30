//! The relay against real sockets: loopback TCP in front, a Unix echo server as Rex behind. The clock is paused where a
//! test needs the refusal window. A paused clock would skip straight to a timeout around a socket, so [`within`] bounds
//! those waits by the wall clock: a broken relay fails its test instead of hanging it.
//!
//! On Linux each peer dials from an address of its own in 127.0.0.0/8. A Mac's loopback has 127.0.0.1 alone, so there
//! [`Peers`] says which peer a port speaks for.

use std::{
    collections::HashMap,
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::fs::PermissionsExt as _,
    },
    sync::{
        atomic::{AtomicU16, Ordering},
        mpsc::RecvTimeoutError,
    },
};

use orbit_proto::remote_control::DROP_REFUSAL_SECS;
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
    sync::{Semaphore, mpsc},
    time::{Instant, advance},
};

use super::*;

/// The node's address in every order. The tests listen on loopback in its place.
const NODE: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 12);
const OTHER_NODE: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 13);
const ANN: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const BOB: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);

fn order(user: &str, peers: &[Ipv4Addr]) -> RemoteControlTerminalOrder {
    RemoteControlTerminalOrder::enabled(user, NODE, peers.iter().copied())
}

fn reports(status: Status, order: &RemoteControlTerminalOrder) -> Report {
    Report {
        status: Some(status),
        digest: Some(order.digest()),
    }
}

/// Whether the calling test has its process to itself. If not, runs it in a process of its own, where it must pass, and
/// answers false: the caller is done.
///
/// A test that proves a listener closed, or binds its port again, needs that. A process that another test forks holds a
/// copy of every descriptor for a moment, and nothing would tell that copy from a listener the relay kept.
pub(crate) fn alone() -> bool {
    const CHILD: &str = "ORBIT_TEST_RELAY_ALONE";
    let thread = std::thread::current();
    let name = thread.name().expect("libtest names a test's thread");
    // libtest runs tests one at a time on its main thread.
    if std::env::var_os(CHILD).is_some() || name == "main" {
        return true;
    }
    let ran = std::process::Command::new(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .args(["--exact", name])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&ran.stdout);
    assert!(
        ran.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{name} alone: {}\n{stdout}\n{}",
        ran.status,
        String::from_utf8_lossy(&ran.stderr)
    );
    false
}

/// What the fake Rex does next, and what was asked of it.
#[derive(Default)]
struct Script {
    calls: Vec<String>,
    missing: bool,
    start_fails: bool,
    probe_fails: bool,
    stop_fails: bool,
    /// The next listener finds its port taken.
    bind_fails: bool,
    /// A copy of the next listener outlives the relay's.
    keeps_listener: bool,
    kept: Option<OwnedFd>,
    /// The addresses the relay asked to listen on.
    bound: Vec<Ipv4Addr>,
    echo: Option<JoinSet<()>>,
}

/// The peers that dial from one shared address, by their ports.
#[derive(Clone, Default)]
pub(super) struct Peers(Arc<Mutex<HashMap<u16, Ipv4Addr>>>);

impl Peers {
    /// A socket that dials as `peer`.
    pub(super) fn socket(&self, peer: Ipv4Addr) -> io::Result<TcpSocket> {
        let socket = TcpSocket::new_v4()?;
        if cfg!(target_os = "macos") {
            socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
            let port = socket.local_addr()?.port();
            self.0.lock().unwrap().insert(port, peer);
        } else {
            socket.bind((peer, 0).into())?;
        }
        Ok(socket)
    }

    pub(super) fn peer_of(&self, from: SocketAddrV4) -> Ipv4Addr {
        let named = self.0.lock().unwrap();
        named.get(&from.port()).copied().unwrap_or(*from.ip())
    }
}

struct FakeRex {
    script: Arc<Mutex<Script>>,
    /// Each start takes one permit, and says that it waits.
    starts: Arc<Semaphore>,
    starting: mpsc::UnboundedSender<()>,
    socket: PathBuf,
}

impl RexService for FakeRex {
    async fn start(&self, login_user: &str) -> Result<(), StartError> {
        self.note(format!("start {login_user}"));
        self.starting.send(()).unwrap();
        self.starts.acquire().await.unwrap().forget();
        let mut script = self.script.lock().unwrap();
        if script.missing {
            return Err(StartError::NotInstalled);
        }
        if script.start_fails {
            return Err(StartError::Failed(io::Error::other("synthetic start")));
        }
        if script.echo.is_none() {
            let _ = std::fs::remove_file(&self.socket);
            let listener = UnixListener::bind(&self.socket).unwrap();
            std::fs::set_permissions(&self.socket, std::fs::Permissions::from_mode(0o600)).unwrap();
            script.echo = Some(echo(listener));
        }
        Ok(())
    }

    async fn probe(&self) -> io::Result<PathBuf> {
        self.note("probe".into());
        if self.script.lock().unwrap().probe_fails {
            return Err(io::Error::other("synthetic probe"));
        }
        UnixStream::connect(&self.socket).await?;
        Ok(self.socket.clone())
    }

    async fn is_healthy(&self) -> bool {
        self.script.lock().unwrap().echo.is_some()
    }

    async fn stop(&self) -> io::Result<()> {
        self.note("stop".into());
        let mut script = self.script.lock().unwrap();
        if script.stop_fails {
            return Err(io::Error::other("synthetic stop"));
        }
        script.echo = None;
        Ok(())
    }
}

impl FakeRex {
    fn note(&self, call: String) {
        self.script.lock().unwrap().calls.push(call);
    }
}

/// Echoes each connection until its peer leaves. A connection outlives a stop, so only the relay can end a stream.
fn echo(listener: UnixListener) -> JoinSet<()> {
    let mut accepting = JoinSet::new();
    accepting.spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut from, mut to) = stream.split();
                let _ = tokio::io::copy(&mut from, &mut to).await;
            });
        }
    });
    accepting
}

struct Fixture {
    relay: Arc<Relay<FakeRex>>,
    script: Arc<Mutex<Script>>,
    starts: Arc<Semaphore>,
    starting: mpsc::UnboundedReceiver<()>,
    report_wanted: Arc<Notify>,
    /// The loopback port, taken at the first listen and kept.
    port: Arc<AtomicU16>,
    peers: Peers,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = Arc::new(Mutex::new(Script::default()));
        let starts = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
        let (starting, started) = mpsc::unbounded_channel();
        let report_wanted = Arc::new(Notify::new());
        let port = Arc::new(AtomicU16::new(0));
        let rex = FakeRex {
            script: Arc::clone(&script),
            starts: Arc::clone(&starts),
            starting,
            socket: dir.path().join("rex.sock"),
        };
        let bind: Bind = {
            let (script, port) = (Arc::clone(&script), Arc::clone(&port));
            Box::new(move |ip| {
                let mut script = script.lock().unwrap();
                script.calls.push("listen".into());
                script.bound.push(ip);
                let mut at = port.load(Ordering::SeqCst);
                // Another program holds this one, so the failure is the kernel's.
                let taken = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                if script.bind_fails {
                    at = taken.local_addr()?.port();
                }
                // Once, as the real relay does.
                let listener = listen(SocketAddrV4::new(Ipv4Addr::LOCALHOST, at))?;
                if script.keeps_listener {
                    script.kept = Some(listener.as_fd().try_clone_to_owned()?);
                }
                port.store(listener.local_addr()?.port(), Ordering::SeqCst);
                Ok(listener)
            })
        };
        let peers = Peers::default();
        let relay = Relay::with_bind(rex, Arc::clone(&report_wanted), bind);
        let relay = relay.naming_peers({
            let peers = peers.clone();
            move |from| peers.peer_of(from)
        });
        Self {
            relay: Arc::new(relay),
            script,
            starts,
            starting: started,
            report_wanted,
            port,
            peers,
            _dir: dir,
        }
    }

    /// A relay that serves `peers` as `orbit`, with the calls so far forgotten.
    async fn ready(peers: &[Ipv4Addr]) -> Self {
        let mut fixture = Self::new();
        let order = order("orbit", peers);
        assert_eq!(
            fixture.relay.apply(order.clone()).await,
            reports(Status::Ready, &order)
        );
        fixture.starting.recv().await.unwrap();
        assert_eq!(fixture.calls(), ["start orbit", "probe", "listen"]);
        fixture
    }

    fn set(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.lock().unwrap());
    }

    /// What was asked of Rex and the listener since the last look.
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.script.lock().unwrap().calls)
    }

    async fn dial(&self, peer: Ipv4Addr) -> io::Result<TcpStream> {
        let socket = self.peers.socket(peer)?;
        let port = self.port.load(Ordering::SeqCst);
        assert_ne!(port, 0, "nothing ever listened");
        socket.connect((Ipv4Addr::LOCALHOST, port).into()).await
    }

    /// Connects as `peer` and proves that bytes go both ways.
    async fn stream(&self, peer: Ipv4Addr) -> TcpStream {
        let mut stream = self.dial(peer).await.unwrap();
        assert_open(&mut stream).await;
        stream
    }

    async fn assert_refused(&self, peer: Ipv4Addr) {
        match self.dial(peer).await {
            Ok(stream) => assert_closed(stream).await,
            // A Mac tells the dial already that the relay closed the connection.
            Err(err) => assert_eq!(err.kind(), io::ErrorKind::ConnectionReset),
        }
    }

    /// Whether the first connection now finds nobody. Only a refusal says so: a relay that closes a connection resets it.
    /// For a test that runs [`alone`].
    async fn is_released(&self) -> bool {
        let port = self.port.load(Ordering::SeqCst);
        assert_ne!(port, 0, "nothing ever listened");
        let dialed = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await;
        dialed.is_err_and(|err| err.kind() == io::ErrorKind::ConnectionRefused)
    }

    async fn assert_no_listener(&self) {
        assert!(self.is_released().await, "the relay still listens");
    }

    /// Starts applying `order` and returns once Rex is starting, held there until [`Self::finish_start`].
    async fn apply_until_start(
        &mut self,
        order: RemoteControlTerminalOrder,
    ) -> tokio::task::JoinHandle<Report> {
        self.starts.forget_permits(self.starts.available_permits());
        let relay = Arc::clone(&self.relay);
        let applying = tokio::spawn(async move { relay.apply(order).await });
        self.starting.recv().await.unwrap();
        applying
    }

    /// Hands over `order` behind the one that holds the turn.
    async fn apply_later(
        &self,
        order: RemoteControlTerminalOrder,
    ) -> tokio::task::JoinHandle<Report> {
        let relay = Arc::clone(&self.relay);
        let waiting = tokio::spawn(async move { relay.apply(order).await });
        // One thread: the order arrives and finds the turn taken.
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        waiting
    }

    fn finish_start(&self) {
        self.starts.add_permits(1);
    }

    /// Whether the agent was asked for a report since the last look.
    fn report_was_wanted(&self) -> bool {
        use futures::FutureExt as _;
        self.report_wanted.notified().now_or_never().is_some()
    }
}

/// Waits for `socket`, for no longer than a stuck stream needs to show itself.
pub(super) async fn within<T>(socket: impl Future<Output = T>) -> T {
    let (done, waiting) = std::sync::mpsc::channel::<()>();
    let (stuck, is_stuck) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        if waiting.recv_timeout(Duration::from_secs(10)) == Err(RecvTimeoutError::Timeout) {
            let _ = stuck.send(());
        }
    });
    let value = tokio::select! {
        value = socket => value,
        Ok(()) = is_stuck => panic!("the stream neither carried bytes nor ended"),
    };
    drop(done);
    value
}

async fn assert_open(stream: &mut TcpStream) {
    // Longer than the relay's buffer, so both directions flow at once.
    let sent: Vec<u8> = (0..40_000_u32).map(|at| at.to_le_bytes()[0]).collect();
    let mut echoed = vec![0; sent.len()];
    let (mut from, mut to) = stream.split();
    let (wrote, read) =
        within(async { tokio::join!(to.write_all(&sent), from.read_exact(&mut echoed)) }).await;
    wrote.unwrap();
    read.unwrap();
    assert!(sent == echoed, "the echo differs");
}

/// The relay closed the stream without a byte.
async fn assert_closed(mut stream: TcpStream) {
    let mut byte = [0];
    match within(stream.read(&mut byte)).await {
        Ok(read) => assert_eq!(read, 0, "the stream still carries bytes"),
        Err(err) => assert_eq!(err.kind(), io::ErrorKind::ConnectionReset),
    }
}

// admission-and-revocation

#[tokio::test(start_paused = true)]
async fn admission_starts_unsynced_and_admits_nobody_before_the_first_order() {
    let mut fixture = Fixture::new();
    assert_eq!(fixture.relay.report(), Report::default());
    assert!(lock(&fixture.relay.admission).admit(ANN).is_none());

    let first = order("orbit", &[ANN]);
    let applying = fixture.apply_until_start(first.clone()).await;
    let starting = Report {
        status: Some(Status::Starting),
        digest: None,
    };
    assert_eq!(fixture.relay.report(), starting);
    assert!(lock(&fixture.relay.admission).admit(ANN).is_none());
    assert_eq!(fixture.calls(), ["start orbit"], "nothing listens yet");

    fixture.finish_start();
    assert_eq!(applying.await.unwrap(), reports(Status::Ready, &first));
    assert_eq!(fixture.relay.report(), reports(Status::Ready, &first));
    fixture.stream(ANN).await;
}

#[tokio::test(start_paused = true)]
async fn admission_relays_a_granted_peer_and_closes_an_ungranted_one() {
    let fixture = Fixture::ready(&[ANN]).await;
    let mut ann = fixture.stream(ANN).await;
    fixture.assert_refused(BOB).await;
    assert_open(&mut ann).await;

    // The end of one direction reaches Rex, and its answer still comes back.
    ann.write_all(b"last").await.unwrap();
    ann.shutdown().await.unwrap();
    let mut rest = Vec::new();
    within(ann.read_to_end(&mut rest)).await.unwrap();
    assert_eq!(rest, b"last");
}

#[tokio::test(start_paused = true)]
async fn admission_drop_ends_only_that_peers_streams_and_refuses_it_for_the_window() {
    let fixture = Fixture::ready(&[ANN, BOB]).await;
    let (mut first, second) = (fixture.stream(ANN).await, fixture.stream(ANN).await);
    let mut bob = fixture.stream(BOB).await;

    // The host's screen and devices are not the Terminal.
    fixture.relay.drop_peer(ANN, DropPeerScope::Host);
    assert_open(&mut first).await;

    let dropped = Instant::now();
    fixture.relay.drop_peer(ANN, DropPeerScope::Terminal);
    assert_closed(first).await;
    assert_closed(second).await;
    assert_eq!(dropped.elapsed(), Duration::ZERO, "at once");
    assert_open(&mut bob).await;
    fixture.assert_refused(ANN).await;

    // A new grant does not shorten the refusal, and needs no other order once it ends.
    let granted = order("orbit", &[ANN, BOB]);
    let report = fixture.relay.apply(granted.clone()).await;
    assert_eq!(report, reports(Status::Ready, &granted));
    fixture.assert_refused(ANN).await;
    let window = Duration::from_secs(DROP_REFUSAL_SECS.unsigned_abs());
    advance(window - Duration::from_millis(1)).await;
    fixture.assert_refused(ANN).await;
    advance(Duration::from_millis(1)).await;
    fixture.stream(ANN).await;
    assert_open(&mut bob).await;
    assert!(fixture.calls().is_empty(), "Rex was left alone");
}

#[tokio::test(start_paused = true)]
async fn admission_drop_without_a_new_grant_outlasts_the_window() {
    let fixture = Fixture::ready(&[ANN]).await;
    let ann = fixture.stream(ANN).await;
    fixture.relay.drop_peer(ANN, DropPeerScope::All);
    assert_closed(ann).await;
    advance(Duration::from_secs(DROP_REFUSAL_SECS.unsigned_abs() + 1)).await;
    fixture.assert_refused(ANN).await;
}

#[tokio::test(start_paused = true)]
async fn admission_drop_of_an_allowed_peer_asks_for_the_order_again() {
    let fixture = Fixture::ready(&[ANN]).await;
    // Nobody allowed Bob: the order in force stays whole.
    fixture.relay.drop_peer(BOB, DropPeerScope::All);
    assert!(!fixture.report_was_wanted());
    assert!(fixture.relay.report().digest.is_some());

    // Else a grant renewed under the same digest would never reach the relay.
    fixture.relay.drop_peer(ANN, DropPeerScope::All);
    assert!(fixture.report_was_wanted());
    let ready = Report {
        status: Some(Status::Ready),
        digest: None,
    };
    assert_eq!(fixture.relay.report(), ready);
}

#[tokio::test(start_paused = true)]
async fn admission_drop_while_rex_starts_takes_the_peer_out_of_that_order() {
    let mut fixture = Fixture::new();
    let applying = fixture.apply_until_start(order("orbit", &[ANN, BOB])).await;
    fixture.relay.drop_peer(ANN, DropPeerScope::All);
    fixture.finish_start();
    let report = applying.await.unwrap();
    assert_eq!((report.status, report.digest), (Some(Status::Ready), None));
    fixture.stream(BOB).await;
    advance(Duration::from_secs(DROP_REFUSAL_SECS.unsigned_abs() + 1)).await;
    fixture.assert_refused(ANN).await;
}

#[tokio::test(start_paused = true)]
async fn admission_drop_takes_the_peer_out_of_an_order_that_waits_for_its_turn() {
    let window = Duration::from_secs(DROP_REFUSAL_SECS.unsigned_abs() + 1);
    // Rex may also take longer to start than the refusal lasts.
    for slow_start in [false, true] {
        let mut fixture = Fixture::new();
        let applying = fixture.apply_until_start(order("orbit", &[ANN])).await;
        let both = order("orbit", &[ANN, BOB]);
        let waiting = fixture.apply_later(both.clone()).await;
        fixture.relay.drop_peer(ANN, DropPeerScope::Terminal);
        if slow_start {
            advance(window).await;
        }
        fixture.finish_start();
        applying.await.unwrap();
        // Not the whole order, so the Hub must send it again.
        let report = waiting.await.unwrap();
        assert_eq!((report.status, report.digest), (Some(Status::Ready), None));
        let mut bob = fixture.stream(BOB).await;
        fixture.assert_refused(ANN).await;
        advance(window).await;
        fixture.assert_refused(ANN).await;
        assert_open(&mut bob).await;

        // A grant from after the drop counts.
        let report = fixture.relay.apply(both.clone()).await;
        assert_eq!(report, reports(Status::Ready, &both));
        fixture.stream(ANN).await;
        assert_open(&mut bob).await;
        assert_eq!(fixture.calls(), ["start orbit", "probe", "listen"]);
    }
}

#[tokio::test(start_paused = true)]
async fn admission_grant_after_a_drop_waits_for_its_turn_and_the_whole_window() {
    let mut fixture = Fixture::new();
    let applying = fixture.apply_until_start(order("orbit", &[ANN])).await;
    fixture.relay.drop_peer(ANN, DropPeerScope::All);
    let granted = order("orbit", &[ANN, BOB]);
    let waiting = fixture.apply_later(granted.clone()).await;
    fixture.finish_start();
    applying.await.unwrap();
    assert_eq!(waiting.await.unwrap(), reports(Status::Ready, &granted));
    let window = Duration::from_secs(DROP_REFUSAL_SECS.unsigned_abs());
    advance(window - Duration::from_millis(1)).await;
    fixture.assert_refused(ANN).await;
    advance(Duration::from_millis(1)).await;
    fixture.stream(ANN).await;
}

/// Real threads, so that the drop lands before, between and after the accept, the admission and the dial.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_drop_racing_a_connect_never_leaves_a_stream_open() {
    let peers: Vec<Ipv4Addr> = (1..=200).map(|n| Ipv4Addr::new(127, 0, 1, n)).collect();
    let fixture = Arc::new(Fixture::ready(&peers).await);
    let mut races = JoinSet::new();
    for (at, peer) in peers.into_iter().enumerate() {
        let racing = Arc::clone(&fixture);
        races.spawn(async move {
            let relay = Arc::clone(&racing.relay);
            let dropping = tokio::spawn(async move {
                for _ in 0..at % 20 {
                    tokio::task::yield_now().await;
                }
                relay.drop_peer(peer, DropPeerScope::Terminal);
            });
            let dialed = racing.dial(peer).await;
            if let Ok(mut stream) = dialed {
                let _ = stream.write_all(b"x").await;
                dropping.await.unwrap();
                // Whatever was echoed before the drop, the stream ends.
                let _ = within(stream.read_to_end(&mut Vec::new())).await;
            } else {
                // As in [`Fixture::assert_refused`].
                assert_eq!(dialed.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
                dropping.await.unwrap();
            }
        });
    }
    while let Some(raced) = races.join_next().await {
        raced.unwrap();
    }

    // The narrowest case: admitted, and dropped before the stream ever ran.
    let mut admission = Admission::unsynced();
    admission.allow(admission.arrival(), &[ANN]);
    admission.ready(
        admission.arrival(),
        &Arc::from(Path::new("/rex")),
        &[ANN],
        String::new(),
    );
    let (_, ended) = admission.admit(ANN).unwrap();
    assert!(!ended.is_cancelled());
    admission.drop_peer(ANN);
    assert!(ended.is_cancelled());
    assert!(admission.admit(ANN).is_none());
}

#[tokio::test(start_paused = true)]
async fn admission_ends_with_the_relay() {
    if !alone() {
        return;
    }
    let fixture = Fixture::ready(&[ANN]).await;
    let ann = fixture.stream(ANN).await;
    let Fixture { relay, port, .. } = fixture;
    drop(relay);
    assert_closed(ann).await;
    let address = (Ipv4Addr::LOCALHOST, port.load(Ordering::SeqCst));
    let refused = TcpStream::connect(address).await.unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
}

// bus-reconnect-without-stale-grants

#[tokio::test(start_paused = true)]
async fn bus_outage_keeps_streams_and_admits_nobody_until_a_fresh_order() {
    let fixture = Fixture::ready(&[ANN, BOB]).await;
    let (ann, mut bob) = (fixture.stream(ANN).await, fixture.stream(BOB).await);

    fixture.relay.bus_disconnected();
    let unsynced = Report {
        status: Some(Status::Ready),
        digest: None,
    };
    assert_eq!(fixture.relay.report(), unsynced);
    fixture.assert_refused(BOB).await;
    assert_open(&mut bob).await;
    // An order that arrives on no bus is as stale as one from before.
    let offline = fixture.relay.apply(order("orbit", &[ANN, BOB]));
    assert!(!fixture.report_was_wanted());

    fixture.relay.bus_connected();
    assert!(fixture.report_was_wanted(), "the Hub must hear of it");
    assert_eq!(offline.await, unsynced);
    assert_eq!(fixture.relay.report(), unsynced);
    fixture.assert_refused(BOB).await;

    // Ann's grant went while the node was away.
    let fresh = order("orbit", &[BOB]);
    let report = fixture.relay.apply(fresh.clone()).await;
    assert_eq!(report, reports(Status::Ready, &fresh));
    assert_closed(ann).await;
    assert_open(&mut bob).await;
    fixture.assert_refused(ANN).await;
    fixture.stream(BOB).await;
    assert!(fixture.calls().is_empty(), "Rex was left alone");
}

#[tokio::test(start_paused = true)]
async fn bus_disconnect_during_an_order_leaves_its_success_without_effect() {
    for reconnect_first in [true, false] {
        let mut fixture = Fixture::new();
        let stale = order("orbit", &[ANN]);
        let applying = fixture.apply_until_start(stale.clone()).await;
        fixture.relay.bus_disconnected();
        if reconnect_first {
            fixture.relay.bus_connected();
        }
        // Rex's successful answer to the order of the epoch before.
        fixture.finish_start();
        let report = applying.await.unwrap();
        assert_eq!((report.status, report.digest), (Some(Status::Ready), None));
        fixture.assert_refused(ANN).await;
        if !reconnect_first {
            fixture.relay.bus_connected();
        }
        fixture.assert_refused(ANN).await;
        assert_eq!(fixture.relay.report().digest, None);
        assert_eq!(fixture.calls(), ["start orbit", "probe", "listen"]);

        // The fresh order opens without another start.
        let report = fixture.relay.apply(stale.clone()).await;
        assert_eq!(report, reports(Status::Ready, &stale));
        fixture.stream(ANN).await;
        assert!(fixture.calls().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn bus_disconnect_makes_a_waiting_order_stale() {
    let mut fixture = Fixture::new();
    let applying = fixture.apply_until_start(order("orbit", &[ANN])).await;
    // Both wait for the first; only one of them arrived on the bus that is there now.
    let stale = fixture.relay.apply(order("mallory", &[ANN, BOB]));
    fixture.relay.bus_disconnected();
    fixture.relay.bus_connected();
    let fresh = order("orbit", &[BOB]);
    let current = fixture.relay.apply(fresh.clone());
    fixture.finish_start();
    applying.await.unwrap();
    assert_eq!(stale.await.digest, None);
    fixture.assert_refused(BOB).await;
    assert_eq!(current.await, reports(Status::Ready, &fresh));
    fixture.assert_refused(ANN).await;
    fixture.stream(BOB).await;
    assert_eq!(fixture.calls(), ["start orbit", "probe", "listen"]);
}

#[tokio::test(start_paused = true)]
async fn bus_disconnect_hides_the_digest_of_an_order_that_fails() {
    let mut fixture = Fixture::new();
    fixture.set(|script| script.start_fails = true);
    let applying = fixture.apply_until_start(order("orbit", &[ANN])).await;
    fixture.relay.bus_disconnected();
    fixture.relay.bus_connected();
    fixture.finish_start();
    let report = applying.await.unwrap();
    assert_eq!((report.status, report.digest), (Some(Status::Failed), None));
}

#[tokio::test(start_paused = true)]
async fn bus_outage_does_not_shield_a_dropped_peer() {
    let fixture = Fixture::ready(&[ANN, BOB]).await;
    let (ann, mut bob) = (fixture.stream(ANN).await, fixture.stream(BOB).await);
    fixture.relay.bus_disconnected();
    fixture.relay.drop_peer(ANN, DropPeerScope::Terminal);
    assert_closed(ann).await;
    assert_open(&mut bob).await;
}

// service-orders-fail-closed

#[tokio::test(start_paused = true)]
async fn service_is_left_alone_when_only_peers_change() {
    let fixture = Fixture::ready(&[ANN]).await;
    let mut ann = fixture.stream(ANN).await;
    for peers in [&[ANN, BOB][..], &[ANN], &[ANN]] {
        let next = order("orbit", peers);
        let report = fixture.relay.apply(next.clone()).await;
        assert_eq!(report, reports(Status::Ready, &next));
        assert_open(&mut ann).await;
    }
    fixture.assert_refused(BOB).await;
    fixture.relay.apply(order("orbit", &[])).await;
    assert_closed(ann).await;
    assert!(fixture.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn service_stops_for_the_old_user_before_it_starts_for_the_new_one() {
    if !alone() {
        return;
    }
    let mut fixture = Fixture::ready(&[ANN]).await;
    let ann = fixture.stream(ANN).await;
    let next = order("nick", &[ANN]);
    let applying = fixture.apply_until_start(next.clone()).await;
    // Before Rex runs for the new user, nothing of the old one is left.
    assert_eq!(fixture.calls(), ["stop", "start nick"]);
    assert_closed(ann).await;
    fixture.assert_no_listener().await;
    fixture.finish_start();
    assert_eq!(applying.await.unwrap(), reports(Status::Ready, &next));
    assert_eq!(fixture.calls(), ["probe", "listen"]);
    fixture.stream(ANN).await;

    // One that does not stop is never joined by another.
    fixture.set(|script| script.stop_fails = true);
    let back = order("orbit", &[ANN]);
    let report = fixture.relay.apply(back.clone()).await;
    assert_eq!(report, reports(Status::Failed, &back));
    assert!(fixture.calls().iter().all(|call| call == "stop"));
    fixture.assert_no_listener().await;
    fixture.set(|script| script.stop_fails = false);
    fixture.starts.add_permits(1);
    let report = fixture.relay.apply(back.clone()).await;
    assert_eq!(report, reports(Status::Ready, &back));
    assert_eq!(fixture.calls(), ["stop", "start orbit", "probe", "listen"]);
}

#[tokio::test(start_paused = true)]
async fn service_moves_to_another_address_without_a_stop() {
    if !alone() {
        return;
    }
    let fixture = Fixture::ready(&[ANN]).await;
    let ann = fixture.stream(ANN).await;
    let moved = RemoteControlTerminalOrder::enabled("orbit", OTHER_NODE, [ANN]);
    let report = fixture.relay.apply(moved.clone()).await;
    assert_eq!(report, reports(Status::Ready, &moved));
    assert_closed(ann).await;
    assert_eq!(fixture.calls(), ["start orbit", "probe", "listen"]);
    assert_eq!(fixture.script.lock().unwrap().bound, [NODE, OTHER_NODE]);
    fixture.stream(ANN).await;
}

#[tokio::test(start_paused = true)]
async fn service_failures_close_everything_and_the_same_order_recovers() {
    if !alone() {
        return;
    }
    type Fault = fn(&mut Script, bool);
    let faults: [(Fault, Status, &[&str]); 4] = [
        (
            |script, on| script.missing = on,
            Status::NotInstalled,
            &["stop", "start nick", "stop"],
        ),
        (
            |script, on| script.start_fails = on,
            Status::Failed,
            &["stop", "start nick", "stop"],
        ),
        (
            |script, on| script.probe_fails = on,
            Status::Failed,
            &["stop", "start nick", "probe", "stop"],
        ),
        (
            |script, on| script.bind_fails = on,
            Status::Failed,
            &["stop", "start nick", "probe", "listen", "stop"],
        ),
    ];
    for (fault, status, calls) in faults {
        // From a Terminal that serves, so that there is something to close.
        let fixture = Fixture::ready(&[ANN]).await;
        let ann = fixture.stream(ANN).await;
        let next = order("nick", &[ANN]);
        fixture.set(|script| fault(script, true));
        let report = fixture.relay.apply(next.clone()).await;
        assert_eq!(report, reports(status, &next));
        assert_eq!(fixture.relay.report(), report);
        assert_eq!(fixture.calls(), calls);
        assert_closed(ann).await;
        fixture.assert_no_listener().await;
        assert!(lock(&fixture.relay.admission).admit(ANN).is_none());
        assert!(fixture.script.lock().unwrap().echo.is_none(), "Rex stopped");

        fixture.set(|script| fault(script, false));
        let report = fixture.relay.apply(next.clone()).await;
        assert_eq!(report, reports(Status::Ready, &next));
        assert_eq!(fixture.calls(), ["start nick", "probe", "listen"]);
        fixture.stream(ANN).await;
    }
}

/// The other tests of a cleanup rest on this: a listener that stays past it shows in the first connection and in the
/// first bind, however soon it goes.
#[tokio::test(start_paused = true)]
async fn service_cleanup_that_leaves_a_listener_fails_its_proof() {
    if !alone() {
        return;
    }
    let fixture = Fixture::new();
    fixture.set(|script| script.keeps_listener = true);
    let (on, off) = (
        order("orbit", &[ANN]),
        RemoteControlTerminalOrder::disabled(),
    );
    fixture.relay.apply(on.clone()).await;
    fixture.set(|script| script.keeps_listener = false);
    assert_eq!(
        fixture.relay.apply(off.clone()).await,
        reports(Status::Off, &off)
    );
    assert!(!fixture.is_released().await);
    assert_eq!(
        fixture.relay.apply(on.clone()).await,
        reports(Status::Failed, &on)
    );
    fixture.set(|script| script.kept = None);
    fixture.assert_no_listener().await;
    assert_eq!(
        fixture.relay.apply(on.clone()).await,
        reports(Status::Ready, &on)
    );
    fixture.stream(ANN).await;
}

#[tokio::test(start_paused = true)]
async fn service_turns_off_without_an_account_or_an_address() {
    if !alone() {
        return;
    }
    let off = RemoteControlTerminalOrder::disabled();
    let fixture = Fixture::ready(&[ANN]).await;
    let ann = fixture.stream(ANN).await;

    // Still running is not off, and the same order tries again.
    fixture.set(|script| script.stop_fails = true);
    let report = fixture.relay.apply(off.clone()).await;
    assert_eq!(report, reports(Status::Failed, &off));
    assert_closed(ann).await;
    fixture.assert_no_listener().await;
    fixture.set(|script| script.stop_fails = false);
    let report = fixture.relay.apply(off.clone()).await;
    assert_eq!(report, reports(Status::Off, &off));
    assert_eq!(fixture.calls(), ["stop", "stop"]);

    // A first order that says off also stops what an earlier agent left.
    let fresh = Fixture::new();
    let report = fresh.relay.apply(off.clone()).await;
    assert_eq!(report, reports(Status::Off, &off));
    assert_eq!(fresh.calls(), ["stop"]);
}

#[tokio::test(start_paused = true)]
async fn service_never_starts_for_an_unsafe_order() {
    if !alone() {
        return;
    }
    let at = |ip| RemoteControlTerminalOrder::enabled("orbit", ip, [ANN]);
    let unsafe_orders = [
        at(Ipv4Addr::UNSPECIFIED),
        at(Ipv4Addr::new(8, 8, 8, 8)),
        at(Ipv4Addr::LOCALHOST),
        order("root", &[ANN]),
        order("orbit;id", &[ANN]),
        order("$(id)", &[ANN]),
        order("../orbit", &[ANN]),
        order("", &[ANN]),
    ];
    let fixture = Fixture::ready(&[ANN]).await;
    for bad in unsafe_orders {
        let good = order("orbit", &[ANN]);
        fixture.relay.apply(good).await;
        let ann = fixture.stream(ANN).await;
        fixture.calls();
        let report = fixture.relay.apply(bad.clone()).await;
        assert_eq!(report, reports(Status::Failed, &bad), "{bad:?}");
        assert_eq!(fixture.calls(), ["stop"], "{bad:?}");
        assert_closed(ann).await;
        fixture.assert_no_listener().await;
    }
}
