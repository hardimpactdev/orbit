//! Rex's daemon on a Mac with a fake launchd ([`Mac`]), behind the real relay on loopback. The fake reads the plist from
//! the disk as launchd does, and listens in place of Rex if the account could: its folders must be there and its own, and
//! no old socket in the way.

use std::{
    collections::{BTreeMap, HashMap},
    io::{Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        MutexGuard,
        atomic::{AtomicU16, Ordering},
    },
};

use orbit_agent::remote_control_terminal::Report;
use orbit_proto::remote_control::RemoteControlTerminalOrder as Order;
use tokio::net::{TcpListener, TcpSocket};

use super::*;
use crate::macos::shared_relay::tests::alone;

pub(in crate::macos) const NODE: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 12);
const ANN: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 8);
const BOB: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);

/// A Mac with Rex, the accounts `orbit` and `ann`, and `toor`, which is root.
#[derive(Clone)]
pub(in crate::macos) struct Mac(Arc<Inner>);

struct Inner {
    dir: tempfile::TempDir,
    launchd: Mutex<Launchd>,
}

#[derive(Default)]
struct Launchd {
    /// Every command but `print`.
    calls: Vec<String>,
    /// The daemon as launchd read it, and Rex if it listens.
    loaded: Option<(String, Option<UnixListener>)>,
    starts: usize,
    /// The command that fails, and what it prints.
    fails: Option<(&'static str, &'static str)>,
    /// Rex starts but never listens.
    deaf: bool,
    /// So many connections to Rex's socket stay pending for good.
    pending_dials: usize,
    /// Rex ignores that it should stop.
    stuck: bool,
    accounts: BTreeMap<&'static str, Account>,
    /// Who got each path. The tests are not root, so the disk cannot say.
    owners: BTreeMap<PathBuf, Account>,
}

impl System for Mac {
    fn launchctl(&self, args: &[&str]) -> io::Result<(Option<i32>, String)> {
        let verb = args[0];
        let mut launchd = self.launchd();
        if verb != "print" {
            launchd.calls.push(verb.to_owned());
        }
        if let Some((_, why)) = launchd.fails.filter(|(fails, _)| *fails == verb) {
            return Ok((Some(5), why.to_owned()));
        }
        let code = match args {
            ["print", "system/dev.hardimpact.orbit.rex"] => {
                if launchd.loaded.is_some() {
                    0
                } else {
                    113
                }
            }
            ["bootout", "system/dev.hardimpact.orbit.rex"] => {
                if !launchd.stuck {
                    // Rex leaves its socket behind.
                    launchd.loaded = None;
                }
                36
            }
            ["bootstrap", "system", plist] => {
                assert_eq!(Path::new(plist), self.plist());
                if launchd.loaded.is_some() {
                    5
                } else {
                    let read = fs::read_to_string(plist)?;
                    let rex = self.run(&read, &launchd);
                    launchd.loaded = Some((read, rex));
                    launchd.starts += 1;
                    0
                }
            }
            _ => panic!("launchctl {args:?}"),
        };
        Ok((Some(code), String::new()))
    }

    fn account(&self, login_user: &str) -> Option<Account> {
        self.launchd().accounts.get(login_user).copied()
    }

    fn chown(&self, path: &Path, owner: Account) -> io::Result<()> {
        assert!(!fs::symlink_metadata(path)?.is_symlink());
        self.launchd().owners.insert(path.to_owned(), owner);
        Ok(())
    }

    fn dial(&self, socket: PathBuf) -> BoxFuture<'static, io::Result<()>> {
        let mut launchd = self.launchd();
        if launchd.pending_dials > 0 {
            launchd.pending_dials -= 1;
            return Box::pin(std::future::pending());
        }
        Box::pin(dial(socket))
    }
}

impl Mac {
    pub(in crate::macos) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["Library/LaunchDaemons", "Library/Logs", "var/run", "var/db"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let uid = fs::metadata(dir.path()).unwrap().uid();
        let account = |uid, gid| Account { uid, gid };
        let launchd = Launchd {
            accounts: [
                ("orbit", account(uid, 20)),
                ("ann", account(uid, 21)),
                ("toor", account(0, 0)),
            ]
            .into(),
            ..Launchd::default()
        };
        let mac = Self(Arc::new(Inner {
            dir,
            launchd: Mutex::new(launchd),
        }));
        mac.install_rex();
        mac
    }

    fn launchd(&self) -> MutexGuard<'_, Launchd> {
        self.0.launchd.lock().unwrap()
    }

    fn at(&self, path: &str) -> PathBuf {
        self.0.dir.path().join(path.trim_start_matches('/'))
    }

    fn host(&self) -> Host {
        Host {
            root: self.0.dir.path().into(),
            system: Box::new(self.clone()),
            stop_limit: Duration::from_millis(250),
        }
    }

    pub(in crate::macos) fn plist(&self) -> PathBuf {
        self.at("/Library/LaunchDaemons/dev.hardimpact.orbit.rex.plist")
    }

    pub(in crate::macos) fn socket(&self) -> PathBuf {
        self.at("/var/run/orbit-rex/server.sock")
    }

    /// What Rex keeps for `login_user`.
    pub(in crate::macos) fn state(&self, login_user: &str) -> PathBuf {
        self.at("/var/db/orbit-rex").join(login_user)
    }

    fn install(&self, program: &str) {
        let program = self.at(program);
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(&program, "").unwrap();
        set_mode(&program, 0o755);
    }

    pub(in crate::macos) fn install_rex(&self) {
        self.install("/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex");
    }

    pub(in crate::macos) fn uninstall_rex(&self) {
        fs::remove_dir_all(self.at("/Applications/Rex.app")).unwrap();
    }

    /// Each `verb` fails from now on and prints `why`.
    pub(in crate::macos) fn fail(&self, verb: &'static str, why: &'static str) {
        self.launchd().fails = Some((verb, why));
    }

    pub(in crate::macos) fn set_stuck(&self, stuck: bool) {
        self.launchd().stuck = stuck;
    }

    /// Everything works again.
    fn heal(&self) {
        let mut launchd = self.launchd();
        (launchd.fails, launchd.deaf, launchd.stuck) = (None, false, false);
        launchd.pending_dials = 0;
    }

    /// Rex ended by itself, and launchd did not get it back. Its socket stays, and nobody listens there.
    ///
    /// Closing the listener alone would not do: a process that another test forks just then holds a copy of it for a
    /// moment, and the socket still answers. So another socket takes its place, one that never listened.
    fn crash(&self) {
        self.launchd().loaded.as_mut().unwrap().1 = None;
        fs::remove_file(self.socket()).unwrap();
        let silent = tokio::net::UnixSocket::new_stream().unwrap();
        silent.bind(self.socket()).unwrap();
        set_mode(&self.socket(), 0o600);
    }

    /// What changed launchd since the last look.
    pub(in crate::macos) fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.launchd().calls)
    }

    pub(in crate::macos) fn starts(&self) -> usize {
        self.launchd().starts
    }

    /// The daemon that launchd holds.
    pub(in crate::macos) fn loaded(&self) -> Option<String> {
        let launchd = self.launchd();
        launchd.loaded.as_ref().map(|(plist, _)| plist.clone())
    }

    /// The mode of `path`, and the gid of who got it: `orbit` is 20 and `ann` 21.
    fn mode_and_group(&self, path: &Path) -> (u32, u32) {
        let mode = fs::symlink_metadata(path).unwrap().mode() & 0o7777;
        (mode, self.launchd().owners[path].gid)
    }

    /// Rex as `plist` runs it. It ends at once when its account cannot use its folders or its socket.
    fn run(&self, plist: &str, launchd: &Launchd) -> Option<UnixListener> {
        let plist = plist::Value::from_reader_xml(plist.as_bytes()).unwrap();
        let plist = plist.as_dictionary().unwrap();
        let account = launchd.accounts[plist["UserName"].as_string().unwrap()];
        let args = plist["ProgramArguments"].as_array().unwrap();
        let args: Vec<_> = args.iter().map(|arg| arg.as_string().unwrap()).collect();
        let after = |flag| args[args.iter().position(|arg| *arg == flag).unwrap() + 1];
        let socket = self.at(after("--listen").strip_prefix("unix://").unwrap());
        let logs = |key: &str| self.at(plist[key].as_string().unwrap());
        let (out, err) = (logs("StandardOutPath"), logs("StandardErrorPath"));
        let folders = [
            socket.parent().unwrap().to_owned(),
            self.at(after("--state-dir")),
            out.parent().unwrap().to_owned(),
            err.parent().unwrap().to_owned(),
        ];
        let usable = |path: &PathBuf| path.is_dir() && launchd.owners.get(path) == Some(&account);
        if launchd.deaf || !self.at(args[0]).is_file() || !folders.iter().all(usable) {
            return None;
        }
        let rex = UnixListener::bind(&socket).ok()?;
        set_mode(
            &socket,
            u32::from_str_radix(after("--socket-mode"), 8).unwrap(),
        );
        Some(rex)
    }

    /// Rex's end of the connection that said `in`. The probes connected too, and said nothing.
    fn accept(&self) -> UnixStream {
        let listener = {
            let launchd = self.launchd();
            let (_, rex) = launchd.loaded.as_ref().unwrap();
            rex.as_ref().unwrap().try_clone().unwrap()
        };
        listener.set_nonblocking(true).unwrap();
        for _ in 0..500 {
            let Ok((mut rex, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            rex.set_nonblocking(false).unwrap();
            let mut said = [0; 2];
            // A probe is gone by now, which macOS says already here.
            if rex.set_read_timeout(Some(PATIENCE)).is_ok() && rex.read_exact(&mut said).is_ok() {
                assert_eq!(&said, b"in");
                return rex;
            }
        }
        panic!("nobody connected to Rex");
    }
}

/// How long a stuck stream needs to show itself.
const PATIENCE: Duration = Duration::from_secs(5);

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A Terminal for tests of other things: nobody orders it.
pub(in crate::macos) fn unused() -> Arc<Terminal> {
    Agent::on(&Mac::new()).terminal
}

/// The Terminal of an agent that just started on a [`Mac`].
#[derive(Clone)]
pub(in crate::macos) struct Agent {
    pub(in crate::macos) terminal: Arc<Terminal>,
    pub(in crate::macos) report_wanted: Arc<Notify>,
    mac: Mac,
    /// The loopback port the relay listens on, 0 before it does. A test that has it listen again runs [`alone`].
    port: Arc<AtomicU16>,
    wireguard_ip: Arc<Mutex<Option<Ipv4Addr>>>,
    /// The peers by the ports they dial from: a Mac's loopback has one address.
    peers: Arc<Mutex<HashMap<u16, Ipv4Addr>>>,
}

/// A stream through the relay: its peer's end, and Rex's.
pub(in crate::macos) struct Session(std::net::TcpStream, UnixStream);

impl Agent {
    pub(in crate::macos) fn on(mac: &Mac) -> Self {
        let port = Arc::new(AtomicU16::new(0));
        let report_wanted = Arc::new(Notify::new());
        let wireguard_ip = Arc::new(Mutex::new(Some(NODE)));
        let peers = Arc::<Mutex<HashMap<_, _>>>::default();
        let (bound, address, names) = (
            Arc::clone(&port),
            Arc::clone(&wireguard_ip),
            Arc::clone(&peers),
        );
        let rex = MacRex::new(mac.host(), move || *address.lock().unwrap());
        let terminal = Relay::listening_on(rex, Arc::clone(&report_wanted), move |ip| {
            assert_eq!(ip, NODE);
            // The same port each time, so that a listener the relay kept fails the next order.
            let at = bound.load(Ordering::SeqCst);
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, at))?;
            listener.set_nonblocking(true)?;
            bound.store(listener.local_addr()?.port(), Ordering::SeqCst);
            TcpListener::from_std(listener)
        });
        let terminal = terminal.naming_peers(move |from| names.lock().unwrap()[&from.port()]);
        Self {
            terminal: Arc::new(terminal),
            report_wanted,
            mac: mac.clone(),
            port,
            wireguard_ip,
            peers,
        }
    }

    async fn apply(&self, order: &Order) -> Report {
        apply(&self.terminal, order.clone()).await
    }

    /// The first connection finds nobody, or the relay never listened. Only a refusal says so: a relay that closes a
    /// connection resets it. For a test that runs [`alone`].
    fn assert_no_listener(&self) {
        if self.port.load(Ordering::SeqCst) != 0 {
            // As nobody: the relay names every peer it accepts, so say who it is not.
            let refused = self.dial(Ipv4Addr::BROADCAST).expect_err("still listens");
            assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
        }
    }

    fn dial_to(&self, to: std::net::SocketAddr, peer: Ipv4Addr) -> io::Result<std::net::TcpStream> {
        // Its own thread and runtime: a caller may be in one.
        thread::scope(|scope| {
            let dialed = scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let socket = TcpSocket::new_v4()?;
                    socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
                    let from = socket.local_addr()?.port();
                    self.peers.lock().unwrap().insert(from, peer);
                    socket.connect(to).await?.into_std()
                })
            });
            let stream = dialed.join().unwrap()?;
            stream.set_nonblocking(false)?;
            Ok(stream)
        })
    }

    fn dial(&self, peer: Ipv4Addr) -> io::Result<std::net::TcpStream> {
        let port = self.port.load(Ordering::SeqCst);
        self.dial_to((Ipv4Addr::LOCALHOST, port).into(), peer)
    }

    /// Opens a stream as `peer` and proves that bytes go both ways. Blocks, while the relay runs on other threads.
    pub(in crate::macos) fn session(&self, peer: Ipv4Addr) -> Session {
        let mut stream = self.dial(peer).unwrap();
        stream.write_all(b"in").unwrap();
        let mut session = Session(stream, self.mac.accept());
        session.assert_open();
        session
    }

    /// The relay closes a new connection of `peer` without a byte.
    pub(in crate::macos) fn assert_refused(&self, peer: Ipv4Addr) {
        match self.dial(peer) {
            Ok(stream) => assert_ended(stream),
            // macOS tells the dial already.
            Err(err) => assert_eq!(err.kind(), io::ErrorKind::ConnectionReset),
        }
    }

    pub(in crate::macos) fn report_was_wanted(&self) -> bool {
        use futures::FutureExt as _;
        self.report_wanted.notified().now_or_never().is_some()
    }

    /// Nothing of the daemon is left, and nobody can connect.
    fn assert_removed(&self) {
        assert_eq!(self.mac.loaded(), None);
        assert!(!self.mac.plist().exists());
        assert!(!self.mac.socket().exists());
        self.assert_no_listener();
    }
}

impl Session {
    pub(in crate::macos) fn assert_open(&mut self) {
        let Self(peer, rex) = self;
        rex.write_all(b"out").unwrap();
        peer.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut heard = [0; 3];
        peer.read_exact(&mut heard).unwrap();
        assert_eq!(&heard, b"out");
    }

    pub(in crate::macos) fn assert_ended(self) {
        assert_ended(self.0);
    }
}

fn assert_ended(mut stream: std::net::TcpStream) {
    // macOS refuses a timeout on a connection that is gone, and then the read does not wait.
    let _ = stream.set_read_timeout(Some(PATIENCE));
    match stream.read(&mut [0]) {
        Ok(read) => assert_eq!(read, 0, "the stream still carries bytes"),
        Err(err) => assert_eq!(err.kind(), io::ErrorKind::ConnectionReset),
    }
}

/// [`Agent::session`] of [`ANN`] for a test whose own thread runs the relay.
async fn session_beside(agent: &Agent) -> Session {
    let agent = agent.clone();
    tokio::task::spawn_blocking(move || agent.session(ANN))
        .await
        .unwrap()
}

fn order(login_user: &str) -> Order {
    Order::enabled(login_user, NODE, [ANN, BOB])
}

fn reports(status: Status, order: &Order) -> Report {
    Report {
        status: Some(status),
        digest: Some(order.digest()),
    }
}

const ORBIT_DAEMON: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.hardimpact.orbit.rex</string>
  <key>AssociatedBundleIdentifiers</key>
  <array>
    <string>dev.hardimpact.orbit.agent</string>
  </array>
  <key>UserName</key><string>orbit</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex</string>
    <string>server</string>
    <string>run</string>
    <string>--listen</string>
    <string>unix:///var/run/orbit-rex/server.sock</string>
    <string>--state-dir</string>
    <string>/var/db/orbit-rex/orbit</string>
    <string>--socket-mode</string>
    <string>0600</string>
    <string>--log-format</string>
    <string>text</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>/Library/Logs/Orbit/rex/orbit/rex.log</string>
  <key>StandardErrorPath</key><string>/Library/Logs/Orbit/rex/orbit/rex.err.log</string>
</dict>
</plist>
"#;

// A test that opens a stream blocks its thread, so the relay runs on others.

/// What happens to a Mac.
type Change = fn(&Mac);

#[test]
fn the_daemon_is_exactly_the_private_one() {
    assert_eq!(definition("orbit"), ORBIT_DAEMON);
    let ann = definition("ann");
    plist::Value::from_reader_xml(ann.as_bytes()).unwrap();
    for word in [
        "--extra-listen",
        "--allow-anonymous",
        "--tailscale",
        "http://10",
        "7297",
        "orbit</string>\n    <string>--socket-mode",
    ] {
        assert!(!ann.contains(word), "{word}");
    }
    assert_eq!(
        Host::system().plist(),
        Path::new("/Library/LaunchDaemons/dev.hardimpact.orbit.rex.plist")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_server_inside_rex_app_counts_as_rex() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    mac.uninstall_rex();
    // Homebrew's `rex`, and the app without its server.
    for program in [
        "/opt/homebrew/bin/rex",
        "/usr/local/bin/rex",
        "/usr/bin/rex",
        "/Applications/Rex.app/Contents/MacOS/Rex",
    ] {
        mac.install(program);
    }
    let agent = Agent::on(&mac);
    let orbit = order("orbit");
    assert_eq!(
        agent.apply(&orbit).await,
        reports(Status::NotInstalled, &orbit)
    );
    mac.install_rex();
    // A file that nobody may run is no Rex.
    set_mode(&mac.at(REX), 0o644);
    assert_eq!(
        agent.apply(&orbit).await,
        reports(Status::NotInstalled, &orbit)
    );
    assert_eq!(mac.starts(), 0);
    set_mode(&mac.at(REX), 0o755);
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rex_is_ready_after_its_private_socket_answers_and_the_same_order_keeps_it() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let agent = Agent::on(&mac);
    assert_eq!(agent.terminal.report(), Report::default(), "unsynced");
    agent.assert_no_listener();

    let orbit = order("orbit");
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
    assert_eq!(mac.calls(), ["bootstrap"]);
    assert_eq!(mac.loaded().as_deref(), Some(ORBIT_DAEMON));
    for (path, mode, group) in [
        (
            "/Library/LaunchDaemons/dev.hardimpact.orbit.rex.plist",
            0o644,
            0,
        ),
        ("/var/run/orbit-rex", 0o700, 20),
        ("/var/db/orbit-rex", 0o755, 0),
        ("/var/db/orbit-rex/orbit", 0o700, 20),
        ("/Library/Logs/Orbit", 0o755, 0),
        ("/Library/Logs/Orbit/rex", 0o755, 0),
        ("/Library/Logs/Orbit/rex/orbit", 0o755, 20),
    ] {
        assert_eq!(mac.mode_and_group(&mac.at(path)), (mode, group), "{path}");
    }
    assert_eq!(fs::metadata(mac.socket()).unwrap().mode() & 0o777, 0o600);
    let (mut ann, bob) = (agent.session(ANN), agent.session(BOB));

    // The same order again, also when launchd does not answer once, and one that only changes the peers.
    for broken in [false, true] {
        if broken {
            mac.fail("print", "synthetic failure");
        }
        assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
        ann.assert_open();
    }
    mac.heal();
    let without_bob = Order::enabled("orbit", NODE, [ANN]);
    assert_eq!(
        agent.apply(&without_bob).await,
        reports(Status::Ready, &without_bob)
    );
    ann.assert_open();
    bob.assert_ended();
    agent.assert_refused(BOB);
    assert_eq!((mac.calls().len(), mac.starts()), (0, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_restarts_stays_closed_and_then_adopts_a_healthy_rex() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let orbit = order("orbit");
    Agent::on(&mac).apply(&orbit).await;
    // A program of the account that Rex keeps, which no relay carries.
    let mut program = UnixStream::connect(mac.socket()).unwrap();
    program.write_all(b"in").unwrap();
    let mut kept = mac.accept();
    mac.calls();

    let agent = Agent::on(&mac);
    assert_eq!(agent.terminal.report(), Report::default(), "unsynced");
    agent.assert_no_listener();
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
    assert_eq!((mac.calls().len(), mac.starts()), (0, 1));
    kept.write_all(b"out").unwrap();
    program.read_exact(&mut [0; 3]).unwrap();
    agent.session(ANN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_restarts_replaces_a_rex_that_drifted() {
    let drifts: [(&str, Change); 7] = [
        ("another flag", |mac| {
            fs::write(mac.plist(), ORBIT_DAEMON.replace("0600", "0666")).unwrap();
        }),
        ("another account", |mac| {
            fs::write(mac.plist(), definition("ann")).unwrap()
        }),
        ("no plist", |mac| fs::remove_file(mac.plist()).unwrap()),
        ("an open socket", |mac| set_mode(&mac.socket(), 0o666)),
        ("no socket", |mac| fs::remove_file(mac.socket()).unwrap()),
        ("a crash that left the socket", Mac::crash),
        ("a boot, which empties /var/run", |mac| {
            mac.crash();
            fs::remove_dir_all(mac.at("/var/run/orbit-rex")).unwrap();
        }),
    ];
    for (name, drift) in drifts {
        let mac = Mac::new();
        let orbit = order("orbit");
        Agent::on(&mac).apply(&orbit).await;
        drift(&mac);
        mac.calls();
        let agent = Agent::on(&mac);
        assert_eq!(
            agent.apply(&orbit).await,
            reports(Status::Ready, &orbit),
            "{name}"
        );
        assert_eq!(mac.calls(), ["bootout", "bootstrap"], "{name}");
        assert_eq!(mac.loaded().as_deref(), Some(ORBIT_DAEMON), "{name}");
        assert_eq!(
            fs::read_to_string(mac.plist()).unwrap(),
            ORBIT_DAEMON,
            "{name}"
        );
        assert_eq!(
            fs::metadata(mac.socket()).unwrap().mode() & 0o777,
            0o600,
            "{name}"
        );
        agent.session(ANN);
    }
}

/// The clock is paused: the wait for a Rex that ended takes no time.
#[tokio::test(start_paused = true)]
async fn the_same_order_starts_a_rex_that_ended_and_fails_closed_when_it_cannot() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let agent = Agent::on(&mac);
    let orbit = order("orbit");
    agent.apply(&orbit).await;
    mac.crash();
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
    assert_eq!(mac.starts(), 2);
    session_beside(&agent).await;

    // An app that went away takes its running server along at the next order.
    let session = session_beside(&agent).await;
    mac.uninstall_rex();
    assert_eq!(
        agent.apply(&orbit).await,
        reports(Status::NotInstalled, &orbit)
    );
    session.assert_ended();
    agent.assert_removed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_removes_the_daemon_and_the_same_order_recovers() {
    if !alone() {
        return;
    }
    let fails: [(&str, Change); 2] = [
        ("bootstrap", |mac| {
            mac.fail("bootstrap", "synthetic failure")
        }),
        ("a folder that is a link", |mac| {
            let elsewhere = mac.at("/elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            set_mode(&elsewhere, 0o751);
            std::os::unix::fs::symlink(elsewhere, mac.at("/var/db/orbit-rex")).unwrap();
        }),
    ];
    for (name, fail) in fails {
        let mac = Mac::new();
        fail(&mac);
        let agent = Agent::on(&mac);
        let orbit = order("orbit");
        assert_eq!(
            agent.apply(&orbit).await,
            reports(Status::Failed, &orbit),
            "{name}"
        );
        assert_eq!(
            agent.terminal.report(),
            reports(Status::Failed, &orbit),
            "{name}"
        );
        agent.assert_removed();

        mac.heal();
        let linked = mac.at("/elsewhere");
        if linked.exists() {
            assert_eq!(fs::metadata(&linked).unwrap().mode() & 0o777, 0o751);
            assert_eq!(fs::read_dir(linked).unwrap().count(), 0);
            fs::remove_file(mac.at("/var/db/orbit-rex")).unwrap();
        }
        assert_eq!(
            agent.apply(&orbit).await,
            reports(Status::Ready, &orbit),
            "{name}"
        );
        agent.session(ANN);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_that_is_taken_removes_the_daemon() {
    let mac = Mac::new();
    let rex = MacRex::new(mac.host(), || Some(NODE));
    let taken = |_| Err(io::ErrorKind::AddrInUse.into());
    let terminal = Relay::listening_on(rex, Arc::default(), taken);
    let orbit = order("orbit");
    assert_eq!(
        apply(&terminal, orbit.clone()).await,
        reports(Status::Failed, &orbit)
    );
    assert_eq!(mac.calls(), ["bootstrap", "bootout"]);
    assert_eq!((mac.loaded(), mac.plist().exists()), (None, false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rex_that_does_not_stop_is_never_joined_by_another() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let agent = Agent::on(&mac);
    agent.apply(&order("orbit")).await;
    let session = agent.session(ANN);
    mac.set_stuck(true);
    let ann = order("ann");
    assert_eq!(agent.apply(&ann).await, reports(Status::Failed, &ann));
    session.assert_ended();
    assert_eq!(mac.loaded().as_deref(), Some(ORBIT_DAEMON));
    assert_eq!(mac.starts(), 1);
    // It runs on, but out of reach and not beyond a boot.
    agent.assert_no_listener();
    assert!(!mac.socket().exists() && !mac.plist().exists());
    let off = Order::disabled();
    assert_eq!(agent.apply(&off).await, reports(Status::Failed, &off));

    mac.heal();
    assert_eq!(agent.apply(&ann).await, reports(Status::Ready, &ann));
    assert_eq!(mac.loaded(), Some(definition("ann")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_rex_a_stale_daemon_stops_and_nothing_starts_until_the_next_order() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let orbit = order("orbit");
    Agent::on(&mac).apply(&orbit).await;
    mac.uninstall_rex();
    mac.calls();

    let agent = Agent::on(&mac);
    let missing = reports(Status::NotInstalled, &orbit);
    assert_eq!(agent.apply(&orbit).await, missing);
    assert_eq!(mac.calls(), ["bootout"]);
    assert_eq!(
        agent.port.load(Ordering::SeqCst),
        0,
        "nothing ever listened"
    );
    agent.assert_removed();

    // Its installation is not noticed: no report reads the Mac.
    mac.install_rex();
    assert_eq!(agent.terminal.report(), missing);
    assert!(!agent.report_was_wanted());
    assert_eq!((mac.calls().len(), mac.starts()), (0, 1));

    // The next `node:converge` sends the order again; an agent that restarts gets it too.
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
    mac.uninstall_rex();
    assert_eq!(Agent::on(&mac).apply(&orbit).await, missing);
    mac.install_rex();
    assert_eq!(
        Agent::on(&mac).apply(&orbit).await,
        reports(Status::Ready, &orbit)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_login_user_starts_clean_and_the_former_state_stays_private() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let agent = Agent::on(&mac);
    agent.apply(&order("orbit")).await;
    let former = mac.state("orbit");
    fs::write(former.join("sessions"), "orbit's").unwrap();
    // Something the former account left where the next one's socket goes.
    fs::write(mac.at("/var/run/orbit-rex/left"), "").unwrap();
    let session = agent.session(ANN);
    mac.calls();

    let ann = order("ann");
    assert_eq!(agent.apply(&ann).await, reports(Status::Ready, &ann));
    session.assert_ended();
    assert_eq!(mac.calls(), ["bootout", "bootstrap"]);
    assert_eq!(mac.loaded(), Some(definition("ann")));
    let runtime = mac.at("/var/run/orbit-rex");
    assert_eq!(mac.mode_and_group(&runtime), (0o700, 21));
    assert!(!runtime.join("left").exists());
    assert_eq!(mac.mode_and_group(&mac.state("ann")), (0o700, 21));
    assert_eq!(fs::read_dir(mac.state("ann")).unwrap().count(), 0);
    assert_eq!(mac.mode_and_group(&former), (0o700, 20));
    assert_eq!(
        fs::read_to_string(former.join("sessions")).unwrap(),
        "orbit's"
    );
    agent.session(BOB);

    // The same change while the agent was away.
    let orbit = order("orbit");
    assert_eq!(
        Agent::on(&mac).apply(&orbit).await,
        reports(Status::Ready, &orbit)
    );
    assert_eq!(mac.loaded().as_deref(), Some(ORBIT_DAEMON));
    assert_eq!(mac.mode_and_group(&mac.state("ann")), (0o700, 21));
    assert_eq!(
        fs::read_to_string(former.join("sessions")).unwrap(),
        "orbit's"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn off_removes_only_the_daemon_and_can_be_repeated() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let theirs = mac.plist().with_file_name("dev.example.rex.plist");
    fs::write(&theirs, "theirs").unwrap();
    let agent = Agent::on(&mac);
    agent.apply(&order("orbit")).await;
    let sessions = mac.state("orbit").join("sessions");
    fs::write(&sessions, "kept").unwrap();
    let session = agent.session(ANN);
    mac.calls();

    let off = Order::disabled();
    assert_eq!((&off.login_user, off.listen_ip), (&None, None));
    assert_eq!(agent.apply(&off).await, reports(Status::Off, &off));
    session.assert_ended();
    agent.assert_removed();
    assert_eq!(mac.calls(), ["bootout"]);
    // A Mac without a daemon is left alone, also by an agent that just started.
    assert_eq!(agent.apply(&off).await, reports(Status::Off, &off));
    assert_eq!(
        Agent::on(&mac).apply(&off).await,
        reports(Status::Off, &off)
    );
    assert_eq!(mac.calls(), [""; 0]);

    assert_eq!(fs::read_to_string(&sessions).unwrap(), "kept");
    assert_eq!(mac.mode_and_group(&mac.state("orbit")), (0o700, 20));
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "theirs");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_accounts_root_and_metacharacters_never_reach_launchd() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    for name in [
        "nobody-here",
        "root",
        "toor",
        "orbit</string><key>x",
        "../orbit",
        "a b",
        "",
    ] {
        // An earlier agent left Rex running.
        Agent::on(&mac).apply(&order("orbit")).await;
        let starts = mac.starts();
        mac.calls();

        let agent = Agent::on(&mac);
        let refused = order(name);
        assert_eq!(
            agent.apply(&refused).await,
            reports(Status::Failed, &refused),
            "{name:?}"
        );
        agent.assert_removed();
        assert_eq!(
            (mac.calls(), mac.starts()),
            (vec!["bootout".to_owned()], starts)
        );
        // The service refuses the name by itself too, without repeating it.
        match MacRex::new(mac.host(), || None).start(name).await {
            Err(StartError::Failed(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(name.is_empty() || name == "root" || !err.to_string().contains(name));
            }
            other => panic!("{name:?}: {other:?}"),
        }
    }
    // macOS's own answer.
    assert_eq!(ThisMac.account("orbit-no-such-account"), None);
    assert_eq!(ThisMac.account("root"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_macs_active_wireguard_address_is_served() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    let agent = Agent::on(&mac);
    let orbit = order("orbit");
    for other in [None, Some(Ipv4Addr::new(10, 44, 0, 13))] {
        *agent.wireguard_ip.lock().unwrap() = other;
        assert_eq!(agent.apply(&orbit).await, reports(Status::Failed, &orbit));
        assert_eq!(mac.starts(), 0);
        agent.assert_removed();
    }
    let mut nowhere = orbit.clone();
    nowhere.listen_ip = Some(Ipv4Addr::UNSPECIFIED);
    *agent.wireguard_ip.lock().unwrap() = nowhere.listen_ip;
    assert_eq!(
        agent.apply(&nowhere).await,
        reports(Status::Failed, &nowhere)
    );

    // The address moved under a Terminal that serves.
    *agent.wireguard_ip.lock().unwrap() = Some(NODE);
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
    let session = agent.session(ANN);
    *agent.wireguard_ip.lock().unwrap() = Some(Ipv4Addr::new(10, 44, 0, 13));
    assert_eq!(agent.apply(&orbit).await, reports(Status::Failed, &orbit));
    session.assert_ended();
    agent.assert_removed();
}

/// The clock is paused: the wait for Rex takes no time.
#[tokio::test(start_paused = true)]
async fn a_rex_that_never_listens_fails_within_its_time_and_goes_away() {
    if !alone() {
        return;
    }
    let mac = Mac::new();
    mac.launchd().deaf = true;
    let agent = Agent::on(&mac);
    let orbit = order("orbit");
    let begun = tokio::time::Instant::now();
    assert_eq!(agent.apply(&orbit).await, reports(Status::Failed, &orbit));
    assert!(begun.elapsed() <= Duration::from_secs(11));
    assert_eq!(mac.calls(), ["bootstrap", "bootout"]);
    assert_eq!(
        agent.port.load(Ordering::SeqCst),
        0,
        "nothing ever listened"
    );
    agent.assert_removed();
    mac.heal();
    assert_eq!(agent.apply(&orbit).await, reports(Status::Ready, &orbit));
}

/// The clock is paused: only a wait without an end would take longer than the test allows.
#[tokio::test(start_paused = true)]
async fn a_restarted_agent_replaces_a_rex_whose_socket_leaves_it_waiting() {
    if !alone() {
        return;
    }
    // The first dial alone, or every one.
    for (pending, status) in [(1, Status::Ready), (usize::MAX, Status::Failed)] {
        let mac = Mac::new();
        let orbit = order("orbit");
        Agent::on(&mac).apply(&orbit).await;
        mac.calls();
        mac.launchd().pending_dials = pending;

        let agent = Agent::on(&mac);
        let mut applying = Box::pin(agent.apply(&orbit));
        let second = Duration::from_secs(1);
        let early = tokio::time::timeout(second, &mut applying).await;
        assert!(early.is_err(), "the dial pends");
        let starting = Report {
            status: Some(Status::Starting),
            digest: None,
        };
        assert_eq!(agent.terminal.report(), starting);
        assert_eq!(agent.port.load(Ordering::SeqCst), 0, "nothing listens");
        // An order that comes meanwhile waits for this one, no longer.
        let off = Order::disabled();
        let next = agent.apply(&off);

        let applied = tokio::time::timeout(30 * second, applying).await;
        assert_eq!(applied.expect("bounded"), reports(status, &orbit));
        if status == Status::Ready {
            assert_eq!(mac.calls(), ["bootout", "bootstrap"]);
            assert_eq!(mac.loaded().as_deref(), Some(ORBIT_DAEMON));
        } else {
            assert_eq!(mac.calls(), ["bootout", "bootstrap", "bootout"]);
            agent.assert_removed();
        }
        let turned_off = tokio::time::timeout(second, next).await;
        assert_eq!(turned_off.expect("bounded"), reports(Status::Off, &off));
        agent.assert_removed();
    }
}

#[tokio::test]
async fn errors_of_launchd_carry_no_credentials() {
    let mac = Mac::new();
    mac.fail(
        "bootstrap",
        "proxy https://ann:synthetic-secret@example.test/ refused\nTOKEN=synthetic-secret",
    );
    let rex = MacRex::new(mac.host(), || Some(NODE));
    let Err(StartError::Failed(err)) = rex.start("orbit").await else {
        panic!("the start failed");
    };
    let err = err.to_string();
    assert!(
        err.starts_with("launchctl bootstrap: ") && err.contains("refused"),
        "{err}"
    );
    assert!(
        !err.contains("synthetic-secret") && !err.contains('\n'),
        "{err}"
    );
}

/// This Mac's launchd answers as the service expects for a job it does not hold. Changes nothing.
#[test]
fn launchd_says_that_it_holds_no_such_job() {
    let (code, _) = ThisMac
        .launchctl(&["print", "system/dev.hardimpact.orbit.rex-test-absent"])
        .unwrap();
    assert_eq!(code, Some(NO_SERVICE));
}
