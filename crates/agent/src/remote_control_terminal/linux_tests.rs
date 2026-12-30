//! Rex's unit on a machine with a fake systemd ([`machine`]), alone and behind the real relay on loopback. The clock is
//! paused, so a probe that waits for Rex takes no time.

use std::{
    io::{Read as _, Write as _},
    net::SocketAddrV4,
    os::unix::fs::PermissionsExt as _,
    sync::atomic::{AtomicU16, Ordering},
};

use orbit_proto::{
    remote_control::RemoteControlTerminalOrder, state::NodeRemoteControlTerminalStatus as Status,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    sync::Notify,
    time::{Instant, sleep},
};

use super::super::{
    Report, converge,
    host::{PROBE_LIMIT, PROBE_RETRY},
    listen, on_bus_event,
    tests::{Peers, within},
};
use super::*;

#[path = "machine_tests.rs"]
mod machine;
use machine::Machine;

const ANN: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const BOB: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);

/// What happens to a machine.
type Change = fn(&Machine);

const ORBIT_UNIT: &str = "\
# Managed by Orbit. Remote Control Terminal: Orbit Agent relays the peers it allows to this socket.
[Unit]
Description=Orbit Remote Control Terminal

[Service]
User=orbit
RuntimeDirectory=orbit-rex
RuntimeDirectoryMode=0700
StateDirectory=orbit-rex/orbit
StateDirectoryMode=0700
ExecStart=/usr/bin/rex server run --listen unix:///run/orbit-rex/server.sock --state-dir /var/lib/orbit-rex/orbit --socket-mode 0600 --log-format text
";

fn rex(machine: &Machine) -> LinuxRex {
    let (systemctl, uid) = (machine.clone(), machine.clone());
    LinuxRex::new(Host {
        root: machine.root(),
        systemctl: Box::new(move |args| systemctl.systemctl(args)),
        uid: Box::new(move |name| Ok(uid.uid(name))),
    })
}

/// An agent that just started on `machine`.
struct Agent {
    relay: Relay<LinuxRex>,
    port: Arc<AtomicU16>,
    peers: Peers,
    report_wanted: Arc<Notify>,
}

impl Agent {
    fn on(machine: &Machine) -> Self {
        let port = Arc::new(AtomicU16::new(0));
        let report_wanted = Arc::new(Notify::new());
        let bound = Arc::clone(&port);
        let relay = Relay::with_bind(
            rex(machine),
            Arc::clone(&report_wanted),
            Box::new(move |_| {
                let listener = listen(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
                bound.store(listener.local_addr()?.port(), Ordering::SeqCst);
                Ok(listener)
            }),
        );
        let peers = Peers::default();
        let relay = relay.naming_peers({
            let peers = peers.clone();
            move |from| peers.peer_of(from)
        });
        Self {
            relay,
            port,
            peers,
            report_wanted,
        }
    }

    async fn apply(&self, order: RemoteControlTerminalOrder) -> Report {
        converge(&self.relay, order).await
    }

    async fn dial(&self, peer: Ipv4Addr) -> TcpStream {
        self.try_dial(peer).await.unwrap()
    }

    async fn try_dial(&self, peer: Ipv4Addr) -> io::Result<TcpStream> {
        let socket = self.peers.socket(peer)?;
        let to = (Ipv4Addr::LOCALHOST, self.port.load(Ordering::SeqCst));
        socket.connect(to.into()).await
    }

    /// A Terminal of `peer`: its end, and Rex's.
    async fn session(
        &self,
        machine: &Machine,
        peer: Ipv4Addr,
    ) -> (TcpStream, std::os::unix::net::UnixStream) {
        let mut stream = self.dial(peer).await;
        stream.write_all(b"in").await.unwrap();
        // The probes connected too, and said nothing.
        let machine = machine.clone();
        let rex = tokio::task::spawn_blocking(move || {
            loop {
                let mut rex = machine.accept();
                let mut said = [0; 2];
                if rex.read_exact(&mut said).is_ok() {
                    assert_eq!(&said, b"in");
                    return rex;
                }
            }
        });
        let mut session = (stream, rex.await.unwrap());
        assert_open(&mut session).await;
        session
    }

    async fn assert_refused(&self, peer: Ipv4Addr) {
        assert_ended(self.dial(peer).await).await;
    }

    fn report_was_wanted(&self) -> bool {
        use futures::FutureExt as _;
        self.report_wanted.notified().now_or_never().is_some()
    }
}

async fn assert_open((peer, rex): &mut (TcpStream, std::os::unix::net::UnixStream)) {
    rex.write_all(b"out").unwrap();
    let mut heard = [0; 3];
    within(peer.read_exact(&mut heard)).await.unwrap();
    assert_eq!(&heard, b"out");
}

async fn assert_ended(mut peer: TcpStream) {
    match within(peer.read(&mut [0])).await {
        Ok(read) => assert_eq!(read, 0, "the stream still carries bytes"),
        Err(err) => assert_eq!(err.kind(), io::ErrorKind::ConnectionReset),
    }
}

fn order(user: &str) -> RemoteControlTerminalOrder {
    RemoteControlTerminalOrder::enabled(user, Ipv4Addr::new(10, 44, 0, 12), [ANN, BOB])
}

fn reports(status: Status, order: &RemoteControlTerminalOrder) -> Report {
    Report {
        status: Some(status),
        digest: Some(order.digest()),
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o7777
}

/// Nothing of the unit is left, and Rex does not run.
fn assert_removed(machine: &Machine) {
    assert_eq!(machine.running(), None);
    assert!(!machine.unit_file().exists());
    assert!(!machine.socket().exists());
}

#[test]
fn rex_unit_is_exactly_the_private_service() {
    assert_eq!(render("orbit"), ORBIT_UNIT);
    let unit = render("ann");
    for flag in [
        "--extra-listen",
        "--allow-anonymous",
        "--tailscale",
        "http",
        "7297",
    ] {
        assert!(!unit.contains(flag), "{flag}");
    }
    assert_eq!(
        unit_file(),
        Path::new("/etc/systemd/system/orbit-rex.service")
    );
}

#[tokio::test(start_paused = true)]
async fn rex_is_ready_only_after_its_private_socket_answers() {
    let machine = Machine::new();
    let agent = Agent::on(&machine);
    assert_eq!(agent.relay.report(), Report::default());
    assert_eq!((machine.calls().len(), machine.shows()), (0, 0));

    let orbit = order("orbit");
    assert_eq!(
        agent.apply(orbit.clone()).await,
        reports(Status::Ready, &orbit)
    );
    assert_eq!(machine.calls(), ["daemon-reload", "start"]);
    assert_eq!(fs::read_to_string(machine.unit_file()).unwrap(), ORBIT_UNIT);
    assert_eq!(mode(&machine.unit_file()), 0o644);
    assert_eq!(mode(&machine.at("/run/orbit-rex")), 0o700);
    assert_eq!(mode(&machine.socket()), 0o600);
    assert_eq!(mode(&machine.at("/var/lib/orbit-rex/orbit")), 0o700);
    let mut session = agent.session(&machine, ANN).await;

    // The same order again changes nothing, also when systemd does not answer once.
    for again in 0..3 {
        if again == 2 {
            machine.fail("show", "synthetic failure");
        }
        assert_eq!(
            agent.apply(orbit.clone()).await,
            reports(Status::Ready, &orbit)
        );
        assert_open(&mut session).await;
    }
    assert_eq!((machine.calls().len(), machine.starts()), (0, 1));
}

#[tokio::test(start_paused = true)]
async fn the_same_order_starts_a_rex_that_ended_again() {
    let breaks: [(&str, Change); 2] = [
        ("a crash", Machine::crash),
        ("a Rex that runs without its socket", |machine| {
            fs::remove_file(machine.socket()).unwrap();
        }),
    ];
    for (name, break_rex) in breaks {
        let machine = Machine::new();
        let agent = Agent::on(&machine);
        let orbit = order("orbit");
        agent.apply(orbit.clone()).await;
        let sessions = machine.at("/var/lib/orbit-rex/orbit/sessions");
        fs::write(&sessions, "kept").unwrap();
        break_rex(&machine);

        assert_eq!(
            agent.apply(orbit.clone()).await,
            reports(Status::Ready, &orbit),
            "{name}"
        );
        assert_eq!(machine.starts(), 2, "{name}");
        assert_eq!(mode(&machine.socket()), 0o600);
        assert_eq!(fs::read_to_string(&sessions).unwrap(), "kept");
        let mut session = agent.session(&machine, ANN).await;
        // Once it answers again, the order leaves it alone.
        agent.apply(orbit).await;
        assert_open(&mut session).await;
        assert_eq!(machine.starts(), 2, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_rex_that_cannot_start_again_fails_the_order_and_admits_nobody() {
    let fails: [(Status, Change); 3] = [
        (Status::Failed, |machine| {
            machine.fail("start", "synthetic failure");
        }),
        (Status::Failed, |machine| machine.set_deaf(true)),
        (Status::NotInstalled, Machine::uninstall_rex),
    ];
    for (status, fail) in fails {
        let machine = Machine::new();
        let agent = Agent::on(&machine);
        let orbit = order("orbit");
        agent.apply(orbit.clone()).await;
        machine.crash();
        fail(&machine);
        assert_eq!(agent.apply(orbit.clone()).await, reports(status, &orbit));
        assert_eq!(agent.relay.report(), reports(status, &orbit));
        assert_removed(&machine);
        let closed = agent.try_dial(ANN).await.unwrap_err();
        assert_eq!(closed.kind(), io::ErrorKind::ConnectionRefused);
    }
}

/// The unit and the socket outlive the executable, so both still look healthy.
#[tokio::test(start_paused = true)]
async fn the_same_order_stops_a_running_rex_whose_executable_is_gone() {
    let machine = Machine::new();
    let agent = Agent::on(&machine);
    let orbit = order("orbit");
    agent.apply(orbit.clone()).await;
    let (peer, _rex) = agent.session(&machine, ANN).await;
    machine.uninstall_rex();
    assert_eq!(machine.running().as_deref(), Some(ORBIT_UNIT));

    let gone = reports(Status::NotInstalled, &orbit);
    assert_eq!(agent.apply(orbit.clone()).await, gone);
    assert_eq!(agent.relay.report(), gone);
    assert_ended(peer).await;
    assert_removed(&machine);
    assert_eq!(machine.starts(), 1);
    let closed = agent.try_dial(ANN).await.unwrap_err();
    assert_eq!(closed.kind(), io::ErrorKind::ConnectionRefused);
}

/// What happens after an order arrived outranks it, also when it has to start Rex again.
#[tokio::test(start_paused = true)]
async fn a_restart_of_rex_keeps_to_the_arrival_of_its_order() {
    let machine = Machine::new();
    let agent = Agent::on(&machine);
    let orbit = order("orbit");
    agent.apply(orbit.clone()).await;
    machine.crash();
    let arrived = converge(&agent.relay, orbit.clone());
    drop_peer(&agent.relay, &json!({"peer_ip": ANN})).unwrap();
    let report = arrived.await;
    assert_eq!((report.status, report.digest), (Some(Status::Ready), None));
    assert_eq!(machine.starts(), 2);
    // Past the time a drop refuses its peer in any case.
    tokio::time::advance(Duration::from_secs(120)).await;
    agent.assert_refused(ANN).await;
    agent.session(&machine, BOB).await;

    machine.crash();
    let arrived = converge(&agent.relay, orbit);
    on_bus_event(&agent.relay, &async_nats::Event::Disconnected);
    on_bus_event(&agent.relay, &async_nats::Event::Connected);
    assert_eq!(arrived.await.digest, None);
    assert_eq!(machine.starts(), 2, "a stale order starts nothing");
    agent.assert_refused(BOB).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_or_probe_stops_rex_and_reports_failed_with_the_digest() {
    let machine = Machine::new();
    let agent = Agent::on(&machine);
    let orbit = order("orbit");

    for verb in ["show", "daemon-reload", "start"] {
        machine.fail(verb, "synthetic failure");
        assert_eq!(
            agent.apply(orbit.clone()).await,
            reports(Status::Failed, &orbit)
        );
        assert_removed(&machine);
    }

    machine.set_deaf(true);
    machine.calls();
    let begun = Instant::now();
    assert_eq!(
        agent.apply(orbit.clone()).await,
        reports(Status::Failed, &orbit)
    );
    assert!(begun.elapsed() <= PROBE_LIMIT + PROBE_RETRY);
    assert_removed(&machine);
    assert_eq!(
        machine.calls(),
        [
            "daemon-reload",
            "start",
            "stop",
            "reset-failed",
            "disable",
            "daemon-reload"
        ]
    );

    // The next order starts from nothing, and finds the state folder as it was.
    let state = machine.at("/var/lib/orbit-rex/orbit");
    fs::write(state.join("sessions"), "kept").unwrap();
    machine.set_deaf(false);
    assert_eq!(
        agent.apply(orbit.clone()).await,
        reports(Status::Ready, &orbit)
    );
    assert_eq!(fs::read_to_string(machine.unit_file()).unwrap(), ORBIT_UNIT);
    assert_eq!(fs::read_to_string(state.join("sessions")).unwrap(), "kept");
    assert_eq!(mode(&state), 0o700);
}

#[tokio::test(start_paused = true)]
async fn without_rex_a_stale_unit_stops_and_nothing_starts_until_the_next_order() {
    let machine = Machine::new();
    let orbit = order("orbit");
    Agent::on(&machine).apply(orbit.clone()).await;
    machine.uninstall_rex();
    machine.calls();

    let agent = Agent::on(&machine);
    let missing = reports(Status::NotInstalled, &orbit);
    assert_eq!(agent.apply(orbit.clone()).await, missing);
    assert_eq!(agent.port.load(Ordering::SeqCst), 0, "nothing listens");
    assert_removed(&machine);
    assert_eq!(
        machine.calls(),
        ["stop", "reset-failed", "disable", "daemon-reload"]
    );

    // Reports read nothing of the machine, and no file watcher notices the installation.
    let shows = machine.shows();
    machine.install_rex();
    for _ in 0..5 {
        assert_eq!(agent.relay.report(), missing);
        sleep(Duration::from_secs(60)).await;
    }
    assert!(!agent.report_was_wanted());
    assert_eq!(
        (machine.calls().len(), machine.shows(), machine.starts()),
        (0, shows, 1)
    );

    // The next `node:converge` sends the order again; an agent that restarts gets it too.
    assert_eq!(
        agent.apply(orbit.clone()).await,
        reports(Status::Ready, &orbit)
    );
    machine.uninstall_rex();
    assert_eq!(Agent::on(&machine).apply(orbit.clone()).await, missing);
    machine.install_rex();
    let restarted = Agent::on(&machine);
    assert_eq!(
        restarted.apply(orbit.clone()).await,
        reports(Status::Ready, &orbit)
    );

    // A file that nobody may run is no Rex.
    fs::set_permissions(
        machine.at("/usr/bin/rex"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_eq!(Agent::on(&machine).apply(orbit).await, missing);
}

#[tokio::test(start_paused = true)]
async fn another_login_user_starts_clean_and_the_former_state_stays_private() {
    let machine = Machine::new();
    let agent = Agent::on(&machine);
    agent.apply(order("orbit")).await;
    let former = machine.at("/var/lib/orbit-rex/orbit");
    fs::write(former.join("sessions"), "orbit's").unwrap();
    let (peer, _rex) = agent.session(&machine, ANN).await;
    machine.calls();

    let ann = order("ann");
    assert_eq!(agent.apply(ann.clone()).await, reports(Status::Ready, &ann));
    assert_ended(peer).await;
    assert_eq!(
        machine.calls(),
        [
            "stop",
            "reset-failed",
            "disable",
            "daemon-reload",
            "daemon-reload",
            "start"
        ]
    );
    assert_eq!(machine.running(), Some(render("ann")));
    let own = machine.at("/var/lib/orbit-rex/ann");
    assert_eq!(
        (mode(&own), fs::read_dir(&own).unwrap().count()),
        (0o700, 0)
    );
    assert_eq!(mode(&former), 0o700);
    assert_eq!(
        fs::read_to_string(former.join("sessions")).unwrap(),
        "orbit's"
    );

    // The same change while the agent was away.
    let orbit = order("orbit");
    let restarted = Agent::on(&machine);
    assert_eq!(
        restarted.apply(orbit.clone()).await,
        reports(Status::Ready, &orbit)
    );
    assert_eq!(machine.running().as_deref(), Some(ORBIT_UNIT));
    assert_eq!((mode(&own), mode(&former)), (0o700, 0o700));
}

#[tokio::test(start_paused = true)]
async fn off_removes_only_the_unit_and_can_be_repeated() {
    let machine = Machine::new();
    let theirs = ["rex.service", "rex.socket", "rex-login-server.service"];
    let theirs = theirs.map(|unit| machine.unit_file().with_file_name(unit));
    for unit in &theirs {
        fs::write(unit, "theirs").unwrap();
    }
    let agent = Agent::on(&machine);
    agent.apply(order("orbit")).await;
    let sessions = machine.at("/var/lib/orbit-rex/orbit/sessions");
    fs::write(&sessions, "kept").unwrap();
    let (peer, _rex) = agent.session(&machine, ANN).await;
    machine.calls();

    let off = RemoteControlTerminalOrder::disabled();
    // Cut off after the file went and before systemd knew.
    machine.fail("daemon-reload", "synthetic failure");
    assert_eq!(
        agent.apply(off.clone()).await,
        reports(Status::Failed, &off)
    );
    assert_ended(peer).await;
    assert_removed(&machine);
    assert_eq!(
        machine.calls(),
        ["stop", "reset-failed", "disable", "daemon-reload"]
    );
    assert_eq!(agent.apply(off.clone()).await, reports(Status::Off, &off));
    assert_eq!(machine.calls(), ["daemon-reload"]);
    // A node that has no Terminal is left alone.
    assert_eq!(agent.apply(off.clone()).await, reports(Status::Off, &off));
    assert_eq!(machine.calls(), [""; 0]);

    assert_removed(&machine);
    assert_eq!(fs::read_to_string(&sessions).unwrap(), "kept");
    assert_eq!(mode(sessions.parent().unwrap()), 0o700);
    assert!(
        theirs
            .iter()
            .all(|unit| fs::read(unit).unwrap() == b"theirs")
    );
}

#[tokio::test(start_paused = true)]
async fn unknown_accounts_root_and_metacharacters_never_reach_systemd() {
    let machine = Machine::new();
    for name in [
        "nobody-here",
        "root",
        "toor",
        "orbit\nExecStartPre=/bin/id",
        "%i",
        "../orbit",
        "a b",
        "",
    ] {
        // An earlier agent left Rex running.
        let agent = Agent::on(&machine);
        agent.apply(order("orbit")).await;
        machine.calls();
        let starts = machine.starts();

        let refused = order(name);
        let restarted = Agent::on(&machine);
        assert_eq!(
            restarted.apply(refused.clone()).await,
            reports(Status::Failed, &refused),
            "{name:?}"
        );
        assert_removed(&machine);
        assert_eq!(machine.starts(), starts);
        // The service refuses the name by itself too, without repeating it.
        match rex(&machine).start(name).await {
            Err(StartError::Failed(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(name.is_empty() || name == "root" || !err.to_string().contains(name));
            }
            other => panic!("{name:?}: {other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_restarts_adopts_a_healthy_rex_with_its_sessions() {
    let machine = Machine::new();
    let orbit = order("orbit");
    let former = Agent::on(&machine);
    former.apply(orbit.clone()).await;
    // A program of the account that Rex keeps, which no relay carries.
    let mut program = std::os::unix::net::UnixStream::connect(machine.socket()).unwrap();
    // The probe of the first start came before.
    drop(machine.accept());
    let mut session = machine.accept();
    drop(former);
    machine.calls();

    let agent = Agent::on(&machine);
    assert_eq!(machine.starts(), 1);
    assert_eq!(agent.relay.report(), Report::default(), "unsynced");
    assert_eq!(
        agent.apply(orbit.clone()).await,
        reports(Status::Ready, &orbit)
    );
    assert_eq!(machine.calls(), [""; 0], "nothing changed systemd");
    assert_eq!(machine.starts(), 1);
    program.write_all(b"in").unwrap();
    let mut said = [0; 2];
    session.read_exact(&mut said).unwrap();
    assert_eq!(&said, b"in");
    agent.session(&machine, BOB).await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_restarts_corrects_a_rex_that_drifted() {
    let drifts: [(&str, Change); 7] = [
        ("another flag", |machine| {
            fs::write(
                machine.unit_file(),
                ORBIT_UNIT.replace(" --log-format text", ""),
            )
            .unwrap();
            machine.systemctl(&["daemon-reload"]).unwrap();
        }),
        ("another account", |machine| {
            fs::write(machine.unit_file(), render("ann")).unwrap();
        }),
        ("a file systemd has not read", |machine| {
            fs::write(machine.unit_file(), render("ann")).unwrap();
            machine.systemctl(&["daemon-reload"]).unwrap();
            fs::write(machine.unit_file(), ORBIT_UNIT).unwrap();
        }),
        ("no unit file", |machine| {
            fs::remove_file(machine.unit_file()).unwrap()
        }),
        ("an open socket", |machine| {
            fs::set_permissions(machine.socket(), fs::Permissions::from_mode(0o666)).unwrap();
        }),
        ("no socket", |machine| {
            fs::remove_file(machine.socket()).unwrap()
        }),
        ("a crash", Machine::crash),
    ];
    for (name, drift) in drifts {
        let machine = Machine::new();
        let orbit = order("orbit");
        Agent::on(&machine).apply(orbit.clone()).await;
        drift(&machine);
        let agent = Agent::on(&machine);
        assert_eq!(
            agent.apply(orbit.clone()).await,
            reports(Status::Ready, &orbit),
            "{name}"
        );
        assert_eq!(machine.starts(), 2, "{name}");
        assert_eq!(machine.running().as_deref(), Some(ORBIT_UNIT), "{name}");
        assert_eq!(
            fs::read_to_string(machine.unit_file()).unwrap(),
            ORBIT_UNIT,
            "{name}"
        );
        assert_eq!(mode(&machine.socket()), 0o600, "{name}");
    }

    // The account was made anew: the socket of the former one is not trusted, whoever answers there.
    let machine = Machine::new();
    let orbit = order("orbit");
    Agent::on(&machine).apply(orbit.clone()).await;
    machine.set_uid("orbit", 4_000_000);
    let failed = Agent::on(&machine).apply(orbit.clone()).await;
    if fs::metadata(machine.root()).unwrap().uid() == 0 {
        assert_eq!(failed, reports(Status::Ready, &orbit));
    } else {
        // The fake cannot give the new socket to another account.
        assert_eq!(failed, reports(Status::Failed, &orbit));
        assert_removed(&machine);
    }
    assert_eq!(machine.starts(), 2);
}

#[tokio::test(start_paused = true)]
async fn errors_of_systemd_carry_no_credentials() {
    let machine = Machine::new();
    machine.fail(
        "start",
        "proxy https://ann:synthetic-secret@example.test/ refused\nTOKEN=synthetic-secret",
    );
    let Err(StartError::Failed(err)) = rex(&machine).start("orbit").await else {
        panic!("the start failed");
    };
    let err = err.to_string();
    assert!(
        err.starts_with("systemctl start: ") && err.contains("refused"),
        "{err}"
    );
    assert!(!err.contains("synthetic-secret"), "{err}");
    assert!(!err.contains('\n'), "{err}");
}

#[tokio::test(start_paused = true)]
async fn drop_peer_ends_one_peers_terminals_and_leaves_rex_and_the_others() {
    let everyone = json!({"peer_ip": ANN});
    let terminal = json!({"peer_ip": ANN, "scope": "terminal"});
    for params in [everyone, terminal] {
        let machine = Machine::new();
        let agent = Agent::on(&machine);
        let orbit = order("orbit");
        agent.apply(orbit.clone()).await;
        let (ann, _rex) = agent.session(&machine, ANN).await;
        let mut bob = agent.session(&machine, BOB).await;
        machine.calls();

        for refused in [
            json!({"peer_ip": ANN, "instance_id": 7}),
            json!({"peer_ip": ANN, "scope": "screen"}),
            json!({"peer_ip": ANN, "scope": {"terminal": null}}),
            json!({"peer_ip": "ann"}),
            json!([ANN, "terminal"]),
            json!([ANN]),
            json!({}),
        ] {
            let error = drop_peer(&agent.relay, &refused).unwrap_err();
            assert_eq!(error.code(), "remote_control.params_invalid");
        }
        let absent = json!({"peer_ip": "10.44.0.99"});
        let host = json!({"peer_ip": ANN, "scope": "host"});
        for harmless in [absent, host] {
            assert_eq!(
                drop_peer(&agent.relay, &harmless).unwrap(),
                json!({"dropped": 0})
            );
        }
        assert_eq!(agent.relay.report(), reports(Status::Ready, &orbit));
        assert!(!agent.report_was_wanted());

        assert_eq!(
            drop_peer(&agent.relay, &params).unwrap(),
            json!({"dropped": 0})
        );
        assert_ended(ann).await;
        agent.assert_refused(ANN).await;
        assert_open(&mut bob).await;
        assert_eq!(machine.calls(), [""; 0]);
        assert!(agent.report_was_wanted());
        let report = agent.relay.report();
        assert_eq!((report.status, report.digest), (Some(Status::Ready), None));
    }
}

#[tokio::test(start_paused = true)]
async fn bus_events_keep_live_terminals_and_admit_nobody_new_until_the_next_order() {
    use async_nats::Event;
    let machine = Machine::new();
    let agent = Agent::on(&machine);
    let orbit = order("orbit");
    agent.apply(orbit.clone()).await;
    let (ann, _rex) = agent.session(&machine, ANN).await;
    let mut bob = agent.session(&machine, BOB).await;
    machine.calls();

    let unsynced = Report {
        status: Some(Status::Ready),
        digest: None,
    };
    on_bus_event(&agent.relay, &Event::Disconnected);
    assert_eq!(agent.relay.report(), unsynced);
    agent.assert_refused(BOB).await;
    assert_open(&mut bob).await;
    assert!(!agent.report_was_wanted());

    on_bus_event(&agent.relay, &Event::Connected);
    assert_eq!(agent.relay.report(), unsynced);
    assert!(agent.report_was_wanted());
    agent.assert_refused(BOB).await;

    // Ann lost access meanwhile.
    let without = RemoteControlTerminalOrder::enabled("orbit", Ipv4Addr::new(10, 44, 0, 12), [BOB]);
    assert_eq!(
        agent.apply(without.clone()).await,
        reports(Status::Ready, &without)
    );
    assert_ended(ann).await;
    agent.assert_refused(ANN).await;
    assert_open(&mut bob).await;
    agent.session(&machine, BOB).await;
    assert_eq!(machine.calls(), [""; 0], "Rex kept running");
}
