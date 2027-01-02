//! The install, publication and retirement with fakes for each failure, and with a stand-in `orbit-dns` on loopback
//! that answers the zone file over UDP and TCP. The Orbit Agent itself never binds the port.

use std::{cell::RefCell, net::IpAddr, rc::Rc};

use orbit_agent_vpn::dns::{
    probe,
    stand_in::{self, Source, StandIn},
    verify_answers,
};

use super::super::server::socket_inodes;
use super::*;

fn pin() -> BinaryPin {
    BinaryPin {
        commit: "a".repeat(40),
        sha256: "b".repeat(64),
        url: "https://hub.orbit/api/v1/hub/agent-assets/x/download?binary=orbit-dns".into(),
    }
}

fn published(listen: &str) -> Published {
    serde_json::from_value(json!({
        "listen": listen,
        "zone": {"records": {"hub.orbit": "10.6.0.2"}, "suffixes": {"test": "10.6.0.7"}}
    }))
    .unwrap()
}

fn dual(listen: &str, lan: &str, hub: &str) -> Published {
    serde_json::from_value(json!({
        "listen": listen,
        "lan": lan,
        "zone": {"records": {"hub.orbit": hub}, "suffixes": {"test": "10.6.0.7"}}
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
    fn stage(&mut self, _: &BinaryPin) -> Result<bool, String> {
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
        err.ends_with("the Orbit Agent never serves port 53"),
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
    let bad = BinaryPin {
        url: "http://hub.orbit/secret".into(),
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
fn the_outcomes_the_hub_reads() {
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

/// `orbit-dns.service` played by stand-ins on `port` at every address of the saved zone.
struct Loopback {
    file: ZoneFile,
    port: u16,
    reserved: Option<(std::net::UdpSocket, std::net::TcpListener)>,
    servers: Vec<StandIn>,
    staged: bool,
    fail_start: bool,
    /// Answers this zone whatever the file says: a service that never reloads.
    stale: Option<Zone>,
}

impl Loopback {
    fn new(file: &ZoneFile) -> Self {
        Self {
            file: file.clone(),
            port: 0,
            reserved: None,
            servers: Vec::new(),
            staged: false,
            fail_start: false,
            stale: None,
        }
    }
}

impl Service for Loopback {
    fn stage(&mut self, _: &BinaryPin) -> Result<bool, String> {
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
            let server = match self.reserved.take() {
                Some((udp, tcp)) => StandIn::serve_on(udp, tcp, source),
                None => StandIn::serve(SocketAddr::new(address, self.port), source),
            }
            .map_err(|e| format!("bind {address}: {e}"))?;
            assert_eq!(server.address().ip(), address);
            self.port = server.address().port();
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

/// The local address of every IP socket this process (the Orbit Agent in a test) holds now.
fn agent_addresses() -> Vec<SocketAddr> {
    fs::read_dir("/proc/self/fd")
        .expect("this process lists its own descriptors")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter_map(local_address)
        .collect()
}

/// The local address of descriptor `fd`, or `None` when it is not an IP socket or another test closed it meanwhile.
fn local_address(fd: libc::c_int) -> Option<SocketAddr> {
    // SAFETY: all zeros is a valid `sockaddr_storage`.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut length = libc::socklen_t::try_from(size_of_val(&storage)).unwrap();
    // SAFETY: the kernel writes at most `length` bytes into `storage`, and refuses a closed descriptor or one that is
    // no socket.
    if unsafe { libc::getsockname(fd, (&raw mut storage).cast(), &raw mut length) } != 0 {
        return None;
    }
    match libc::c_int::from(storage.ss_family) {
        libc::AF_INET => {
            // SAFETY: the family says that the kernel wrote a `sockaddr_in`, which `sockaddr_storage` has room for.
            let v4 = unsafe { *(&raw const storage).cast::<libc::sockaddr_in>() };
            let ip = Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr));
            Some(SocketAddr::new(ip.into(), u16::from_be(v4.sin_port)))
        }
        libc::AF_INET6 => {
            // SAFETY: as above, with a `sockaddr_in6`.
            let v6 = unsafe { *(&raw const storage).cast::<libc::sockaddr_in6>() };
            let ip = IpAddr::from(v6.sin6_addr.s6_addr).to_canonical();
            Some(SocketAddr::new(ip, u16::from_be(v6.sin6_port)))
        }
        _ => None,
    }
}

/// Whether this process holds a TCP or UDP socket that covers `target`: bound to its address or to every address, on
/// its port. A socket of another process, or on another address, does not count.
fn agent_binds(target: SocketAddr) -> bool {
    agent_addresses().into_iter().any(|held| {
        held.port() == target.port() && (held.ip() == target.ip() || held.ip().is_unspecified())
    })
}

/// A UDP and a TCP socket by inode. The inode names the socket itself, so a copy that a concurrent fork keeps until
/// exec, or another test that gets the released port, is never taken for one of them.
#[derive(Debug, PartialEq, Eq)]
struct SocketPair {
    udp: u64,
    tcp: u64,
}

impl SocketPair {
    fn of(udp: &std::net::UdpSocket, tcp: &std::net::TcpListener) -> Self {
        Self {
            udp: rustix::fs::fstat(udp).unwrap().st_ino,
            tcp: rustix::fs::fstat(tcp).unwrap().st_ino,
        }
    }

    /// Whether the process with the descriptor folder `fds` holds the UDP and the TCP socket.
    fn held_in(&self, fds: &str) -> (bool, bool) {
        let held = socket_inodes(Path::new(fds));
        (held.contains(&self.udp), held.contains(&self.tcp))
    }

    /// Whether this process still holds the UDP and the TCP socket: `(false, false)` once both are released.
    fn held(&self) -> (bool, bool) {
        self.held_in("/proc/self/fd")
    }
}

/// A saved zone that a stand-in serves on `udp` and `tcp`, with those sockets seen open in this process.
fn serving_on(
    udp: std::net::UdpSocket,
    tcp: std::net::TcpListener,
) -> (tempfile::TempDir, Loopback, SocketPair) {
    let (dir, file) = state();
    file.apply(published("127.0.0.1")).unwrap();
    let address = udp.local_addr().unwrap();
    let sockets = SocketPair::of(&udp, &tcp);
    let mut service = Loopback {
        reserved: Some((udp, tcp)),
        ..Loopback::new(&file)
    };
    activate(&mut service, &file, Some(&pin())).unwrap();
    assert!(service.serving());
    assert_eq!(service.servers[0].address(), address);
    assert_eq!(sockets.held(), (true, true), "the stand-in serves on both");
    (dir, service, sockets)
}

/// Retires `service` and checks that it stopped and that its zone file is gone.
fn retire_stand_in(service: &mut Loopback) {
    let file = service.file.clone();
    assert!(file.path().exists());
    let out = retire(service, &file, || Ok(Vec::new())).unwrap();
    assert_eq!(out["zone_withdrawn"], true);
    assert!(!service.serving());
    assert!(!file.path().exists(), "vpn/dns.json is deleted");
}

fn reserve() -> (std::net::UdpSocket, std::net::TcpListener) {
    stand_in::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap()
}

#[test]
fn cold_dns_install_starts_standalone_service_on_first_zone() {
    // A node that holds `dns` and not `vpn`, with no zone yet: the pinned install stages the build and is deferred
    // (never verified), and the first `dns.converge` starts orbit-dns.service on it; the Orbit Agent never serves.
    let (_dir, file) = state();
    let mut service = Loopback::new(&file);
    assert_eq!(
        activate(&mut service, &file, Some(&pin())),
        Ok((Outcome::NoZone, false))
    );
    assert!(!service.serving(), "a deferred install starts nothing");

    // Prove both transports are free after deferral, then hand the same sockets to the service.
    // A concurrent fork can retain a copy until exec, so closing and rebinding would race.
    let zone = dual("127.0.0.1", "127.0.0.2", "10.6.0.2");
    let (udp, tcp) = stand_in::bind(SocketAddr::new(zone.listen, 0)).unwrap();
    let port = udp.local_addr().unwrap().port();
    let _inherited_udp = udp.try_clone().unwrap();
    service.reserved = Some((udp, tcp));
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
        .insert("hub.orbit".into(), "10.6.0.30".parse().unwrap());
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
fn failed_dns_service_never_binds_port_53_in_agent() {
    // orbit-dns.service fails to start, at the install and at a cold publication: the errors say so, the previous
    // zone stays saved, and afterwards the Orbit Agent holds no socket on the port and nothing answers the zone there.
    // No other test uses this address, and the port is below the range the kernel assigns from, so a socket of this
    // process that covers them can only come from the calls below.
    let (_dir, file) = state();
    let before = published("127.53.0.1");
    let port = 10_053;
    let assert_unserved = |after: &str| {
        for port in [port, PORT] {
            assert!(
                !agent_binds(SocketAddr::new(before.listen, port)),
                "the Orbit Agent holds a socket on port {port} after {after}"
            );
        }
        assert!(
            probe(
                SocketAddr::new(before.listen, port),
                &before.zone,
                Duration::from_millis(300)
            )
            .is_err(),
            "the zone is served in the service's place after {after}"
        );
    };
    file.apply(before.clone()).unwrap();
    let mut service = Loopback {
        fail_start: true,
        port,
        ..Loopback::new(&file)
    };
    let err = activate(&mut service, &file, Some(&pin())).unwrap_err();
    assert!(
        err.starts_with("dns.service_failed: orbit-dns exited at start"),
        "{err}"
    );
    assert!(
        err.ends_with("the Orbit Agent never serves port 53"),
        "{err}"
    );
    assert!(!service.serving());
    assert_unserved("the failed install");

    let mut next = before.clone();
    next.zone
        .records
        .insert("hub.orbit".into(), "10.6.0.40".parse().unwrap());
    let err = publish(&mut service, &file, next).unwrap_err();
    assert!(
        err.starts_with("dns.verify_failed: orbit-dns exited at start"),
        "{err}"
    );
    assert!(err.contains("the previous zone is saved again"), "{err}");
    assert!(
        err.ends_with("the Orbit Agent never serves port 53"),
        "{err}"
    );
    assert_eq!(file.saved().unwrap(), Some(before.clone()));
    assert!(!service.serving());
    assert_unserved("the failed publication");
}

#[test]
fn an_agent_socket_on_the_dns_port_is_found_and_one_on_another_address_is_not() {
    // Each transport alone counts, on the exact address and on every address.
    for ip in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
        let udp = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let tcp = std::net::TcpListener::bind((ip, 0)).unwrap();
        for held in [udp.local_addr().unwrap(), tcp.local_addr().unwrap()] {
            let target = SocketAddr::from((Ipv4Addr::LOCALHOST, held.port()));
            assert!(agent_binds(target), "{held} covers {target}");
        }
    }

    // Both transports are held here, so no other test can take this port on every address meanwhile.
    let (udp, _tcp) = reserve();
    let port = udp.local_addr().unwrap().port();
    assert!(!agent_binds(SocketAddr::from(([127, 53, 0, 2], port))));
}

#[test]
fn a_stale_service_answer_fails_publication_and_restores_the_previous_zone() {
    let (_dir, file) = state();
    let before = published("127.0.0.1");
    file.apply(before.clone()).unwrap();
    // The restart below serves on the same sockets: a concurrent fork can retain a copy until exec, so closing and
    // rebinding would race.
    let (udp, tcp) = stand_in::bind(SocketAddr::new(before.listen, 0)).unwrap();
    let restart = (udp.try_clone().unwrap(), tcp.try_clone().unwrap());
    // A service that serves the zone it started with and never reloads its zone file.
    let mut service = Loopback {
        reserved: Some((udp, tcp)),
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
        .insert("hub.orbit".into(), "10.6.0.20".parse().unwrap());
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
    service.reserved = Some(restart);
    service.start().unwrap();
    let out = publish(&mut service, &file, next.clone()).unwrap();
    assert_eq!(out["served_by"], "orbit-dns");
    assert_eq!(file.saved().unwrap(), Some(next));
}

#[test]
fn retirement_with_the_stand_in_frees_the_port_and_deletes_the_zone() {
    let (udp, tcp) = reserve();
    let (_dir, mut service, sockets) = serving_on(udp, tcp);
    retire_stand_in(&mut service);
    assert_eq!(sockets.held(), (false, false), "both sockets are closed");
}

#[test]
fn a_stand_in_socket_left_open_here_fails_the_release_check() {
    let (udp, tcp) = reserve();
    let left = udp.try_clone().unwrap();
    let (_dir, mut service, sockets) = serving_on(udp, tcp);
    retire_stand_in(&mut service);
    assert_eq!(
        sockets.held(),
        (true, false),
        "the UDP socket is still open"
    );
    drop(left);
    assert_eq!(sockets.held(), (false, false));

    let (udp, tcp) = reserve();
    let left = tcp.try_clone().unwrap();
    let (_dir, mut service, sockets) = serving_on(udp, tcp);
    retire_stand_in(&mut service);
    assert_eq!(
        sockets.held(),
        (false, true),
        "the TCP socket is still open"
    );
    drop(left);
    assert_eq!(sockets.held(), (false, false));
}

#[test]
fn a_stand_in_socket_inherited_by_another_process_passes_the_release_check() {
    use std::{os::fd::OwnedFd, process::Stdio};

    // `cat` holds both sockets until its input closes, as a concurrent fork does until exec.
    let (udp, tcp) = reserve();
    let address = udp.local_addr().unwrap();
    let mut child = std::process::Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(udp.try_clone().unwrap()))
        .stderr(OwnedFd::from(tcp.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let (_dir, mut service, sockets) = serving_on(udp, tcp);
    retire_stand_in(&mut service);
    assert_eq!(
        sockets.held_in(&format!("/proc/{}/fd", child.id())),
        (true, true),
        "the other process holds both"
    );
    assert_eq!(
        std::net::UdpSocket::bind(address).unwrap_err().kind(),
        std::io::ErrorKind::AddrInUse,
        "binding the port again would fail here"
    );
    assert_eq!(sockets.held(), (false, false));
    assert!(!agent_binds(address));
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn another_socket_of_this_process_on_the_port_passes_the_release_check() {
    use rustix::net::{
        AddressFamily, SocketFlags, SocketType, bind, socket_with, sockopt::set_socket_reuseaddr,
    };

    // Another test that gets the same port, made certain: a second UDP socket shares it before the retirement.
    let (udp, tcp) = reserve();
    let address = udp.local_addr().unwrap();
    set_socket_reuseaddr(&udp, true).unwrap();
    let (_dir, mut service, sockets) = serving_on(udp, tcp);
    let other = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    set_socket_reuseaddr(&other, true).unwrap();
    bind(&other, &address).unwrap();
    retire_stand_in(&mut service);
    assert!(agent_binds(address), "the other socket is on the port");
    assert_eq!(sockets.held(), (false, false));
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
    // No socket sharing, and nothing ties it to the agent, NATS or the Hub.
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
