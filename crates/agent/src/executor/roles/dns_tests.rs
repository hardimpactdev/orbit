//! The install, publication and retirement with fakes for each failure, and with a stand-in `orbit-dns` on loopback
//! that answers the zone file over UDP and TCP. The Technician itself never binds the port.

use std::{
    cell::RefCell,
    collections::VecDeque,
    net::{IpAddr, TcpListener, UdpSocket},
    os::{linux::net::SocketAddrExt, unix::net::UnixDatagram},
    rc::Rc,
};

use orbit_agent_vpn::dns::{
    probe,
    stand_in::{self, Source, StandIn},
    verify_answers,
};

use super::*;

fn pin() -> DnsBinaryPin {
    DnsBinaryPin {
        commit: "a".repeat(40),
        sha256: "b".repeat(64),
        url: "https://gateway.orbit/api/v1/gateway/agent-assets/x/download?binary=orbit-dns".into(),
    }
}

fn published(listen: &str) -> Published {
    serde_json::from_value(json!({
        "listen": listen,
        "zone": {"records": {"gateway.orbit": "10.6.0.2"}, "suffixes": {"test": "10.6.0.7"}}
    }))
    .unwrap()
}

fn dual(listen: &str, lan: &str, gateway: &str) -> Published {
    serde_json::from_value(json!({
        "listen": listen,
        "lan": lan,
        "zone": {"records": {"gateway.orbit": gateway}, "suffixes": {"test": "10.6.0.7"}}
    }))
    .unwrap()
}

/// A state folder and the zone file in it.
fn state() -> (tempfile::TempDir, ZoneFile) {
    let dir = tempfile::tempdir().unwrap();
    let file = ZoneFile::new(&dir.path().to_string_lossy());
    (dir, file)
}

type Log = Rc<RefCell<Vec<&'static str>>>;

/// A service whose every call is logged and whose failures are chosen.
#[derive(Default)]
struct FakeService {
    log: Log,
    staged_changes: bool,
    staged: bool,
    fail_stage: bool,
    fail_start: bool,
    fail_verify: bool,
    serving: bool,
    /// The process outlives its stop (retirement never sees it exit).
    lingers: bool,
}

impl Service for FakeService {
    fn stage(&mut self, _: &DnsBinaryPin) -> Result<bool, String> {
        self.log.borrow_mut().push("stage");
        if self.fail_stage {
            return Err("checksum mismatch".into());
        }
        self.staged = true;
        Ok(self.staged_changes)
    }

    fn staged(&mut self) -> bool {
        self.staged
    }

    fn start(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("start");
        if self.fail_start {
            return Err("unit failed".into());
        }
        self.serving = true;
        Ok(())
    }

    fn revert(&mut self) -> Result<bool, String> {
        self.log.borrow_mut().push("revert");
        self.serving = false;
        Ok(false)
    }

    fn serving(&mut self) -> bool {
        self.serving
    }

    fn verify(&mut self, _: &Published, _: Option<&Zone>) -> Result<(), String> {
        self.log.borrow_mut().push("verify");
        if self.fail_verify {
            return Err("no TCP answer".into());
        }
        Ok(())
    }

    fn retire(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("retire");
        self.serving = false;
        Ok(())
    }

    fn exited(&mut self) -> bool {
        !self.lingers
    }
}

fn changing(log: &Log) -> FakeService {
    FakeService {
        log: log.clone(),
        staged_changes: true,
        ..FakeService::default()
    }
}

/// A file with the zone [`published`] at `10.6.0.1`.
fn with_zone() -> (tempfile::TempDir, ZoneFile) {
    let (dir, file) = state();
    file.apply(published("10.6.0.1")).unwrap();
    (dir, file)
}

#[test]
fn activate_stages_starts_and_verifies_in_that_order() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = changing(&log);
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::Serving, true))
    );
    assert_eq!(*log.borrow(), ["stage", "start", "verify"]);
    assert!(service.serving);
}

#[test]
fn a_failed_verification_reverts_the_service_and_never_serves_in_process() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = FakeService {
        fail_verify: true,
        ..changing(&log)
    };
    let err = activate(&mut service, &file, Some(&pin())).unwrap_err();
    assert!(
        err.starts_with("dns.service_failed: no TCP answer"),
        "{err}"
    );
    assert!(
        err.ends_with("the Technician never serves port 53"),
        "{err}"
    );
    assert_eq!(*log.borrow(), ["stage", "start", "verify", "revert"]);
    assert!(!service.serving);
    assert!(
        file.saved().unwrap().is_some(),
        "the zone stays for the service"
    );
}

#[test]
fn a_failed_start_reverts_too() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = FakeService {
        fail_start: true,
        ..changing(&log)
    };
    let err = activate(&mut service, &file, Some(&pin())).unwrap_err();
    assert!(err.starts_with("dns.service_failed: unit failed"), "{err}");
    assert_eq!(*log.borrow(), ["stage", "start", "revert"]);
}

#[test]
fn staging_failures_change_nothing() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = FakeService {
        fail_stage: true,
        ..changing(&log)
    };
    let err = activate(&mut service, &file, Some(&pin())).unwrap_err();
    assert!(err.starts_with("dns.stage_failed"), "{err}");
    assert_eq!(*log.borrow(), ["stage"]);

    // An invalid pin is refused before any download; the error never echoes the grant.
    let bad = DnsBinaryPin {
        url: "http://gateway.orbit/secret".into(),
        ..pin()
    };
    let err = activate(&mut changing(&log), &file, Some(&bad)).unwrap_err();
    assert!(err.starts_with("dns.pin_invalid"), "{err}");
    assert!(!err.contains("secret"), "{err}");
    assert_eq!(*log.borrow(), ["stage"]);
}

#[test]
fn without_a_pin_or_a_zone_nothing_starts() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    assert_eq!(
        activate(&mut changing(&log), &file, None),
        Ok((Outcome::NoPin, false))
    );
    assert!(log.borrow().is_empty());

    let (_dir, empty) = state();
    let mut service = changing(&log);
    assert_eq!(
        activate(&mut service, &empty, Some(&pin())),
        Ok((Outcome::NoZone, false))
    );
    assert_eq!(*log.borrow(), ["stage"]);
    assert!(!service.serving, "a deferred install starts nothing");
}

#[test]
fn a_serving_service_on_the_same_build_is_only_checked() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = FakeService {
        log: log.clone(),
        serving: true,
        ..FakeService::default()
    };
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::Serving, false))
    );
    assert_eq!(*log.borrow(), ["stage", "verify"]);
    assert_eq!(
        activate(&mut service, &file, None),
        Ok((Outcome::Serving, false))
    );

    // A wrong answer from the running build fails, and the service is left running: stopping it would leave the node
    // without private DNS.
    log.borrow_mut().clear();
    service.fail_verify = true;
    let err = activate(&mut service, &file, Some(&pin())).unwrap_err();
    assert!(err.starts_with("dns.verify_failed"), "{err}");
    assert_eq!(*log.borrow(), ["stage", "verify"]);
    assert!(service.serving);

    // A new build restarts the service, still behind a verification.
    log.borrow_mut().clear();
    service.fail_verify = false;
    service.staged_changes = true;
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::Serving, true))
    );
    assert_eq!(*log.borrow(), ["stage", "start", "verify"]);
}

#[test]
fn the_outcomes_the_gateway_reads() {
    assert!(Outcome::NoPin.problem().is_some());
    assert!(Outcome::NoZone.problem().is_some());
    assert!(Outcome::Serving.problem().is_none());
    // `serving` is the one success name, which every Hub accepts.
    assert_eq!(
        [Outcome::NoPin, Outcome::NoZone, Outcome::Serving].map(Outcome::name),
        ["no_pin", "no_zone", "serving"]
    );
}

#[test]
fn publication_without_a_staged_build_keeps_the_zone_and_fails() {
    let log = Log::default();
    let (_dir, file) = state();
    let mut service = FakeService {
        log: log.clone(),
        ..FakeService::default()
    };
    let zone = published("10.6.0.1");
    let err = publish(&mut service, &file, zone.clone()).unwrap_err();
    assert!(err.starts_with("dns.service_missing"), "{err}");
    assert!(log.borrow().is_empty(), "nothing is started or asked");
    assert_eq!(file.saved().unwrap(), Some(zone));
}

#[test]
fn a_failed_cold_publication_restores_the_previous_zone_and_reverts_the_start() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let before = file.saved().unwrap();
    let mut service = FakeService {
        log: log.clone(),
        staged: true,
        fail_verify: true,
        ..FakeService::default()
    };
    let err = publish(
        &mut service,
        &file,
        dual("10.6.0.1", "192.168.6.10", "10.6.0.9"),
    )
    .unwrap_err();
    assert!(err.starts_with("dns.verify_failed"), "{err}");
    assert!(err.contains("the previous zone is saved again"), "{err}");
    assert_eq!(*log.borrow(), ["start", "verify", "revert"]);
    assert_eq!(file.saved().unwrap(), before);
}

#[test]
fn retirement_stops_the_service_before_the_zone_and_is_idempotent_across_a_crash() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = FakeService {
        log: log.clone(),
        serving: true,
        ..FakeService::default()
    };
    let removed = RefCell::new(0);
    let remove = || {
        *removed.borrow_mut() += 1;
        log.borrow_mut().push("remove");
        Ok(vec![json!({"step": "remove unit"})])
    };
    let out = retire(&mut service, &file, remove).unwrap();
    assert_eq!(*log.borrow(), ["retire", "remove"]);
    assert_eq!(out["zone_withdrawn"], true);
    assert_eq!(file.saved().unwrap(), None);

    // A crash after the stop and before the file went: the service is already gone, the file is still there.
    file.apply(published("10.6.0.1")).unwrap();
    log.borrow_mut().clear();
    let out = retire(&mut service, &file, || Ok(Vec::new())).unwrap();
    assert_eq!(*log.borrow(), ["retire"]);
    assert_eq!(out["zone_withdrawn"], true);
    // Everything done: again is a no-op that succeeds.
    let out = retire(&mut service, &file, || Ok(Vec::new())).unwrap();
    assert_eq!(out["zone_withdrawn"], false);
    assert_eq!(*removed.borrow(), 1);
}

#[test]
fn retirement_keeps_the_zone_while_the_service_process_lives() {
    let log = Log::default();
    let (_dir, file) = with_zone();
    let mut service = FakeService {
        log: log.clone(),
        lingers: true,
        ..FakeService::default()
    };
    let err = retire(&mut service, &file, || unreachable!()).unwrap_err();
    assert!(err.starts_with("dns.retire_failed"), "{err}");
    assert_eq!(*log.borrow(), ["retire"]);
    assert!(file.saved().unwrap().is_some(), "vpn/dns.json is kept");
}

// With a stand-in `orbit-dns` on loopback: it binds the zone's addresses on one port and answers from the zone file, as
// the service does, or from a fixed stale zone.

fn ephemeral_ports() -> std::ops::RangeInclusive<u16> {
    let range = fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap();
    let mut bounds = range.split_whitespace().map(|n| n.parse().unwrap());
    bounds.next().unwrap()..=bounds.next().unwrap()
}

#[test]
fn dns_stand_ins_get_distinct_ports_outside_the_ephemeral_range() {
    let (first, _first_guard) = reserve_port();
    let (second, _second_guard) = reserve_port();
    assert_ne!(first, second);
    let ephemeral = ephemeral_ports();
    assert!(!ephemeral.contains(&first), "{first} is in {ephemeral:?}");
    assert!(!ephemeral.contains(&second), "{second} is in {ephemeral:?}");
}

/// Stay outside the ports Linux hands to concurrent clients and port-zero listeners.
/// An abstract Unix socket reserves the number across Nextest processes while leaving
/// TCP and UDP free to test before startup and after retirement.
fn reserve_port() -> (u16, UnixDatagram) {
    let ephemeral = ephemeral_ports();
    for port in (1024..=u16::MAX).rev().filter(|p| !ephemeral.contains(p)) {
        let name =
            std::os::unix::net::SocketAddr::from_abstract_name(format!("orbit-dns-test-{port}"))
                .unwrap();
        let guard = match UnixDatagram::bind_addr(&name) {
            Ok(guard) => guard,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(e) => panic!("reserve DNS test port {port}: {e}"),
        };
        if port_is_free(port) {
            return (port, guard);
        }
    }
    panic!("no free DNS test port outside {ephemeral:?}");
}

/// `orbit-dns.service` played by stand-ins on `port` at every address of the saved zone.
struct Loopback {
    file: ZoneFile,
    port: u16,
    reserved: VecDeque<(UdpSocket, TcpListener)>,
    servers: Vec<StandIn>,
    _port_guard: UnixDatagram,
    staged: bool,
    fail_start: bool,
    /// Answers this zone whatever the file says: a service that never reloads.
    stale: Option<Zone>,
}

impl Loopback {
    fn new(file: &ZoneFile) -> Self {
        let (port, guard) = reserve_port();
        Self {
            file: file.clone(),
            port,
            reserved: VecDeque::new(),
            servers: Vec::new(),
            _port_guard: guard,
            staged: false,
            fail_start: false,
            stale: None,
        }
    }
}

impl Service for Loopback {
    fn stage(&mut self, _: &DnsBinaryPin) -> Result<bool, String> {
        let changed = !self.staged;
        self.staged = true;
        Ok(changed)
    }

    fn staged(&mut self) -> bool {
        self.staged
    }

    fn start(&mut self) -> Result<(), String> {
        self.servers.clear();
        if self.fail_start {
            return Err("orbit-dns exited at start".into());
        }
        let listeners = self
            .file
            .saved()?
            .map(|published| published.listeners())
            .unwrap_or_default();
        for address in listeners {
            let source = match &self.stale {
                Some(zone) => Source::Fixed(zone.clone()),
                None => Source::File(self.file.path().to_owned()),
            };
            let server = match self.reserved.pop_front() {
                Some((udp, tcp)) => StandIn::serve_on(udp, tcp, source),
                None => StandIn::serve(SocketAddr::new(address, self.port), source),
            }
            .map_err(|e| format!("bind {address}: {e}"))?;
            assert_eq!(server.address(), SocketAddr::new(address, self.port));
            self.servers.push(server);
        }
        Ok(())
    }

    fn revert(&mut self) -> Result<bool, String> {
        self.servers.clear();
        Ok(false)
    }

    fn serving(&mut self) -> bool {
        !self.servers.is_empty()
    }

    fn verify(&mut self, published: &Published, previous: Option<&Zone>) -> Result<(), String> {
        published.listeners().into_iter().try_for_each(|address| {
            verify_answers(
                SocketAddr::new(address, self.port),
                &published.zone,
                previous,
                Duration::from_secs(2),
            )
        })
    }

    fn retire(&mut self) -> Result<(), String> {
        self.servers.clear();
        Ok(())
    }

    fn exited(&mut self) -> bool {
        self.servers.is_empty()
    }
}

/// Whether this process (the Technician in a test) holds any TCP or UDP socket bound to `port`, read from
/// `/proc/self/net` and its own `fd` folder.
fn technician_holds(port: u16) -> bool {
    let sockets = socket_inodes(Path::new("/proc/self/fd"));
    ["tcp", "tcp6", "udp", "udp6"].iter().any(|name| {
        fs::read_to_string(format!("/proc/self/net/{name}"))
            .unwrap_or_default()
            .lines()
            .skip(1)
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let local = u16::from_str_radix(fields.get(1)?.rsplit_once(':')?.1, 16).ok()?;
                let inode: u64 = fields.get(9)?.parse().ok()?;
                (local == port).then_some(inode)
            })
            .any(|inode| sockets.contains(&inode))
    })
}

/// Check both the WireGuard and LAN loopback addresses used by the stand-ins.
fn port_is_free(port: u16) -> bool {
    ["127.0.0.1", "127.0.0.2"].into_iter().all(|address| {
        UdpSocket::bind((address, port)).is_ok() && TcpListener::bind((address, port)).is_ok()
    })
}

#[test]
fn cold_dns_install_starts_standalone_service_on_first_zone() {
    // A node that holds `dns` and not `vpn`, with no zone yet: the pinned install stages the build and is deferred
    // (never verified), and the first `dns.converge` starts orbit-dns.service on it; the Technician never serves.
    let (_dir, file) = state();
    let mut service = Loopback::new(&file);
    let port = service.port;
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::NoZone, false))
    );
    assert!(!service.serving(), "a deferred install starts nothing");

    // Prove both transports are free after deferral, then hand the same sockets to the service.
    // A concurrent fork can retain a copy until exec, so closing and rebinding would race.
    let zone = dual("127.0.0.1", "127.0.0.2", "10.6.0.2");
    for address in zone.listeners() {
        let sockets = stand_in::bind(SocketAddr::new(address, port)).unwrap();
        service.reserved.push_back(sockets);
    }
    let _inherited_udp = service.reserved[0].0.try_clone().unwrap();
    let out = publish(&mut service, &file, zone.clone()).unwrap();
    assert_eq!(service.port, port);
    assert_eq!(out["served_by"], "orbit-dns");
    assert_eq!(out["started"], true);
    assert_eq!(out["digest"], zone.digest());
    assert_eq!(
        service.servers.len(),
        2,
        "the WireGuard and the LAN address"
    );
    for address in zone.listeners() {
        probe(
            SocketAddr::new(address, port),
            &zone.zone,
            Duration::from_secs(5),
        )
        .unwrap();
    }

    // The next zone is published to the running service, verified with the changed names first.
    let mut next = zone.clone();
    next.zone
        .records
        .insert("gateway.orbit".into(), "10.6.0.30".parse().unwrap());
    let out = publish(&mut service, &file, next.clone()).unwrap();
    assert_eq!(out["started"], false);
    assert_eq!(file.saved().unwrap(), Some(next.clone()));
    probe(
        SocketAddr::new(next.listen, port),
        &next.zone,
        Duration::from_secs(5),
    )
    .unwrap();

    // The next install finds the service serving the saved zone and only checks it.
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::Serving, false))
    );
}

#[test]
fn failed_dns_service_never_binds_port_53_in_technician() {
    // orbit-dns.service fails to start, at the install and at a cold publication: the errors say so, the previous
    // zone stays saved, and neither the Technician nor anything else holds the port afterwards.
    let (_dir, file) = state();
    let before = published("127.0.0.1");
    file.apply(before.clone()).unwrap();
    let mut service = Loopback {
        fail_start: true,
        ..Loopback::new(&file)
    };
    let port = service.port;
    let err = activate(&mut service, &file, Some(&pin())).unwrap_err();
    assert!(
        err.starts_with("dns.service_failed: orbit-dns exited at start"),
        "{err}"
    );
    assert!(
        err.ends_with("the Technician never serves port 53"),
        "{err}"
    );
    assert!(!service.serving());
    assert!(
        !technician_holds(port),
        "the Technician holds no socket on the port"
    );
    assert!(
        port_is_free(port),
        "nothing serves the port in the Technician's place"
    );

    let mut next = before.clone();
    next.zone
        .records
        .insert("gateway.orbit".into(), "10.6.0.40".parse().unwrap());
    let err = publish(&mut service, &file, next).unwrap_err();
    assert!(
        err.starts_with("dns.verify_failed: orbit-dns exited at start"),
        "{err}"
    );
    assert!(err.contains("the previous zone is saved again"), "{err}");
    assert!(
        err.ends_with("the Technician never serves port 53"),
        "{err}"
    );
    assert_eq!(file.saved().unwrap(), Some(before.clone()));
    assert!(!technician_holds(port));
    assert!(port_is_free(port));
    assert!(
        probe(
            SocketAddr::new(before.listen, port),
            &before.zone,
            Duration::from_millis(300)
        )
        .is_err()
    );
}

#[test]
fn a_stale_service_answer_fails_publication_and_restores_the_previous_zone() {
    let (_dir, file) = state();
    let before = published("127.0.0.1");
    file.apply(before.clone()).unwrap();
    // A service that serves the zone it started with and never reloads its zone file.
    let mut service = Loopback {
        stale: Some(before.zone.clone()),
        ..Loopback::new(&file)
    };
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::Serving, true))
    );
    let mut next = before.clone();
    next.zone
        .records
        .insert("gateway.orbit".into(), "10.6.0.20".parse().unwrap());
    let err = publish(&mut service, &file, next.clone()).unwrap_err();
    assert!(err.starts_with("dns.verify_failed"), "{err}");
    assert!(err.ends_with("the previous zone is saved again"), "{err}");
    assert_eq!(file.saved().unwrap(), Some(before), "the last working zone");
    assert!(
        service.serving(),
        "a running service is never stopped for a stale answer"
    );

    // The same zone verifies once the service serves what was saved.
    service.stale = None;
    service.start().unwrap();
    let out = publish(&mut service, &file, next.clone()).unwrap();
    assert_eq!(out["served_by"], "orbit-dns");
    assert_eq!(file.saved().unwrap(), Some(next));
}

#[test]
fn retirement_with_the_stand_in_frees_the_port_and_deletes_the_zone() {
    let (_dir, file) = state();
    file.apply(published("127.0.0.1")).unwrap();
    let mut service = Loopback::new(&file);
    let port = service.port;
    activate(&mut service, &file, Some(&pin())).unwrap();
    assert!(service.serving());
    retire(&mut service, &file, || Ok(Vec::new())).unwrap();
    assert!(!service.serving());
    assert_eq!(file.saved().unwrap(), None);
    assert!(port_is_free(port));
}

#[test]
fn port_ownership_reads_the_processes_sockets_in_proc_net() {
    let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode";
    let tcp = [format!(
        "{header}\n   0: 0100007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 111 1\n   1: 0100007F:0035 0200007F:C001 06 00000000:00000000 00:00000000 00000000     0        0 112 1\n"
    )];
    let udp = [format!(
        "{header}\n 100: 0100007F:0035 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 222 2\n"
    )];
    let both: BTreeSet<u64> = [111, 222].into();
    assert!(owns_port(&both, &tcp, &udp, 53));
    assert!(!owns_port(&both, &tcp, &udp, 5353));
    // A TIME_WAIT connection is no listener, and a process without the UDP socket does not own the port.
    assert!(!owns_port(&[112, 222].into(), &tcp, &udp, 53));
    assert!(!owns_port(&[111].into(), &tcp, &udp, 53));
    assert!(!owns_port(&both, &[String::new()], &[String::new()], 53));

    let fds = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("socket:[111]", fds.path().join("3")).unwrap();
    std::os::unix::fs::symlink("/dev/null", fds.path().join("4")).unwrap();
    std::os::unix::fs::symlink("socket:[222]", fds.path().join("5")).unwrap();
    assert_eq!(socket_inodes(fds.path()), both);
}

#[test]
fn the_unit_runs_on_its_own_with_only_the_bind_capability() {
    let s = super::super::tests::settings("orbit");
    let unit = render_unit(&s);
    assert!(!unit.contains("{{"), "{unit}");
    assert_eq!(super::unit(&s), "orbit-dns.service");
    assert!(unit.contains(&format!(
        "ExecStart=/opt/orbit/dns/current/orbit-dns --zone {}/vpn/dns.json\n",
        s.state
    )));
    assert!(unit.contains("\nAmbientCapabilities=CAP_NET_BIND_SERVICE\n"));
    assert!(unit.contains("\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE\n"));
    assert!(unit.contains("\nRestart=always\n"));
    assert!(unit.contains("\nWantedBy=multi-user.target\n"));
    // No socket sharing, and nothing ties it to the agent, NATS or the Gateway.
    let directives: Vec<&str> = unit.lines().filter(|l| !l.starts_with('#')).collect();
    for line in &directives {
        assert!(!line.starts_with("ReusePort"), "{line}");
        for tie in ["Requires=", "BindsTo=", "PartOf=", "Requisite="] {
            assert!(!line.starts_with(tie), "{line}");
        }
        if line.starts_with("After=") || line.starts_with("Wants=") {
            assert!(!line.contains("agent") && !line.contains("nats"), "{line}");
        }
    }

    // The plan is the unit and the running service; `activate`, not the runner, carries it out.
    let steps = install(&s);
    assert!(matches!(&steps[0], Step::File { owned, content, .. }
        if owned.path == "/etc/systemd/system/orbit-dns.service" && *content == unit));
    assert!(matches!(&steps[1], Step::Service { unit, restart_when, .. }
        if unit == "orbit-dns.service" && restart_when == &["/opt/orbit/dns/current".to_owned()]));
    assert_eq!(
        uninstall(&s),
        [
            Step::RemoveUnit {
                unit: "orbit-dns.service".into()
            },
            Step::Remove {
                path: "/opt/orbit/dns".into()
            },
        ]
    );
    assert!(super::super::packages("dns", &s).is_empty());
    let addr: IpAddr = "10.6.0.1".parse().unwrap();
    assert_eq!(published("10.6.0.1").listen, addr);
}
