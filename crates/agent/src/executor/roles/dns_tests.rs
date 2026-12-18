//! The handover with fakes for each failure, with the real in-process server on loopback, and the startup gate.

use std::{cell::RefCell, net::IpAddr, rc::Rc};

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

type Log = Rc<RefCell<Vec<&'static str>>>;

/// A service whose every call is logged and whose failures are chosen.
#[derive(Default)]
struct FakeService {
    log: Log,
    staged_changes: bool,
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
        Ok(self.staged_changes)
    }

    fn start(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("start");
        if self.fail_start {
            return Err("unit failed".into());
        }
        self.serving = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("stop");
        self.serving = false;
        Ok(())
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

/// The agent's listener as a few flags.
struct FakeDns {
    log: Log,
    zone: RefCell<Option<Published>>,
    handed_over: RefCell<bool>,
    listening: RefCell<bool>,
    fail_release: bool,
}

impl FakeDns {
    fn serving(log: &Log) -> Self {
        Self {
            log: log.clone(),
            zone: RefCell::new(Some(published("10.6.0.1"))),
            handed_over: RefCell::new(false),
            listening: RefCell::new(true),
            fail_release: false,
        }
    }
}

impl InProcess for FakeDns {
    fn handed_over(&self) -> bool {
        *self.handed_over.borrow()
    }

    fn saved(&self) -> Result<Option<Published>, String> {
        Ok(self.zone.borrow().clone())
    }

    fn stop_for_handover(&self) -> Result<(), String> {
        self.log.borrow_mut().push("release");
        *self.handed_over.borrow_mut() = true;
        if self.fail_release {
            return Err("port still held".into());
        }
        *self.listening.borrow_mut() = false;
        Ok(())
    }

    fn resume(&self) -> Result<(), String> {
        self.log.borrow_mut().push("resume");
        *self.handed_over.borrow_mut() = false;
        *self.listening.borrow_mut() = true;
        Ok(())
    }

    fn withdraw(&self) -> Result<bool, String> {
        self.log.borrow_mut().push("withdraw");
        *self.listening.borrow_mut() = false;
        Ok(self.zone.borrow_mut().take().is_some())
    }
}

fn changing(log: &Log) -> FakeService {
    FakeService {
        log: log.clone(),
        staged_changes: true,
        ..FakeService::default()
    }
}

#[test]
fn handover_stages_releases_starts_and_verifies_in_that_order() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    let mut service = changing(&log);
    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::HandedOver)
    );
    assert_eq!(*log.borrow(), ["stage", "release", "start", "verify"]);
    assert!(dns.handed_over());
    assert!(!*dns.listening.borrow());
}

#[test]
fn a_failed_verification_rolls_back_to_in_process_serving() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    let mut service = FakeService {
        fail_verify: true,
        ..changing(&log)
    };
    let err = handover(&mut service, &dns, Some(&pin())).unwrap_err();
    assert!(
        err.starts_with("dns.handover_failed: no TCP answer"),
        "{err}"
    );
    assert!(err.ends_with("the agent serves private DNS again"), "{err}");
    assert_eq!(
        *log.borrow(),
        ["stage", "release", "start", "verify", "stop", "resume"]
    );
    assert!(!dns.handed_over());
    assert!(*dns.listening.borrow());
    assert!(!service.serving);
}

#[test]
fn a_failed_start_or_release_rolls_back_too() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    let mut service = FakeService {
        fail_start: true,
        ..changing(&log)
    };
    assert!(handover(&mut service, &dns, Some(&pin())).is_err());
    assert_eq!(
        *log.borrow(),
        ["stage", "release", "start", "stop", "resume"]
    );
    assert!(*dns.listening.borrow());

    let log = Log::default();
    let dns = FakeDns {
        fail_release: true,
        ..FakeDns::serving(&log)
    };
    let err = handover(&mut changing(&log), &dns, Some(&pin())).unwrap_err();
    assert!(err.contains("port still held"), "{err}");
    // The service never starts while the agent may still hold the port.
    assert_eq!(*log.borrow(), ["stage", "release", "stop", "resume"]);
    assert!(!dns.handed_over());
}

#[test]
fn staging_failures_leave_the_listener_serving() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    let mut service = FakeService {
        fail_stage: true,
        ..changing(&log)
    };
    let err = handover(&mut service, &dns, Some(&pin())).unwrap_err();
    assert!(err.starts_with("dns.stage_failed"), "{err}");
    assert_eq!(*log.borrow(), ["stage"]);
    assert!(*dns.listening.borrow());

    // An invalid pin is refused before any download; the error never echoes the grant.
    let bad = DnsBinaryPin {
        url: "http://gateway.orbit/secret".into(),
        ..pin()
    };
    let err = handover(&mut changing(&log), &dns, Some(&bad)).unwrap_err();
    assert!(err.starts_with("dns.pin_invalid"), "{err}");
    assert!(!err.contains("secret"), "{err}");
    assert_eq!(*log.borrow(), ["stage"]);
}

#[test]
fn without_a_pin_or_a_zone_the_agent_keeps_serving() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    assert_eq!(
        handover(&mut changing(&log), &dns, None),
        Ok(Outcome::NoPin)
    );
    assert!(log.borrow().is_empty());

    let dns = FakeDns {
        zone: RefCell::new(None),
        ..FakeDns::serving(&log)
    };
    assert_eq!(
        handover(&mut changing(&log), &dns, Some(&pin())),
        Ok(Outcome::NoZone)
    );
    assert_eq!(*log.borrow(), ["stage"]);
    assert!(*dns.listening.borrow());
    assert!(Outcome::NoPin.problem().is_some() && Outcome::NoZone.problem().is_some());
    assert!(Outcome::HandedOver.problem().is_none());
}

#[test]
fn a_serving_service_on_the_same_build_is_only_checked() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    *dns.handed_over.borrow_mut() = true;
    *dns.listening.borrow_mut() = false;
    let mut service = FakeService {
        log: log.clone(),
        serving: true,
        ..FakeService::default()
    };
    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::Serving)
    );
    assert_eq!(*log.borrow(), ["stage", "verify"]);
    assert_eq!(handover(&mut service, &dns, None), Ok(Outcome::Serving));

    // A new build restarts the service, still behind a verification.
    log.borrow_mut().clear();
    service.staged_changes = true;
    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::HandedOver)
    );
    assert_eq!(*log.borrow(), ["stage", "release", "start", "verify"]);
}

#[test]
fn a_handed_over_agent_takes_the_port_back_when_the_service_is_gone() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    *dns.handed_over.borrow_mut() = true;
    *dns.listening.borrow_mut() = false;
    let mut service = FakeService {
        log: log.clone(),
        ..FakeService::default()
    };
    assert_eq!(handover(&mut service, &dns, None), Ok(Outcome::NoPin));
    assert_eq!(*log.borrow(), ["resume"]);
    assert!(*dns.listening.borrow());
}

// The handover with the real in-process server, on loopback: the stand-in service is a second server on the same port
// answering from the same `vpn/dns.json`, as `orbit-dns` does.

fn state() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// A port free for UDP and TCP on loopback right now.
fn free_port() -> u16 {
    loop {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// A service that serves the zone file with a second [`Dns`] on the same port.
struct StandIn {
    runtime: tokio::runtime::Handle,
    state: String,
    port: u16,
    server: Option<Dns>,
    answer: bool,
    /// Serves each zone the agent saves, as `orbit-dns` does.
    reloads: bool,
}

impl Service for StandIn {
    fn stage(&mut self, _: &DnsBinaryPin) -> Result<bool, String> {
        Ok(true)
    }

    fn start(&mut self) -> Result<(), String> {
        let server = Dns::start_with(self.runtime.clone(), &self.state, self.port, false);
        if !server.is_listening() {
            return Err("stand-in could not bind the released port".into());
        }
        self.server = Some(server);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        if let Some(server) = self.server.take() {
            server.stop_for_handover()?;
        }
        Ok(())
    }

    fn serving(&mut self) -> bool {
        self.server.as_ref().is_some_and(Dns::is_listening)
    }

    fn verify(&mut self, published: &Published, previous: Option<&Zone>) -> Result<(), String> {
        if !self.answer {
            return Err("stand-in answers nothing".into());
        }
        // `orbit-dns` reloads the file it watches; a stand-in that does not stays on its stale zone.
        if self.reloads
            && let (Some(server), Some(saved)) =
                (&self.server, Dns::detached(&self.state).saved_zone()?)
        {
            server.resume_after_handover()?;
            server.apply(saved)?;
        }
        published.listeners().into_iter().try_for_each(|address| {
            orbit_agent_vpn::dns::verify_answers(
                SocketAddr::new(address, self.port),
                &published.zone,
                previous,
                Duration::from_secs(5),
            )
        })
    }

    fn retire(&mut self) -> Result<(), String> {
        self.stop()
    }

    fn exited(&mut self) -> bool {
        self.server.is_none()
    }
}

fn serving_agent(runtime: &tokio::runtime::Runtime, dir: &str, port: u16) -> (Dns, Published) {
    let zone = published("127.0.0.1");
    Dns::detached(dir).apply(zone.clone()).unwrap();
    let dns = start_in_process(runtime.handle().clone(), dir, port, || false);
    assert!(dns.is_listening());
    (dns, zone)
}

#[test]
fn the_port_moves_to_the_service_and_the_zone_file_stays() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let port = free_port();
    let (dns, zone) = serving_agent(&runtime, &dir, port);
    let address = SocketAddr::new(zone.listen, port);
    orbit_agent_vpn::dns::probe(address, &zone.zone, Duration::from_secs(5)).unwrap();
    let file = format!("{dir}/vpn/dns.json");
    let saved = fs::read(&file).unwrap();

    let mut service = StandIn {
        runtime: runtime.handle().clone(),
        state: dir.clone(),
        port,
        server: None,
        answer: true,
        reloads: false,
    };
    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::HandedOver)
    );
    assert!(dns.is_handed_over() && !dns.is_listening());
    assert!(service.serving());
    assert_eq!(
        fs::read(&file).unwrap(),
        saved,
        "vpn/dns.json is never withdrawn"
    );
    orbit_agent_vpn::dns::probe(address, &zone.zone, Duration::from_secs(5)).unwrap();
}

#[test]
fn a_failed_handover_restores_in_process_serving_on_the_port() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let port = free_port();
    let (dns, zone) = serving_agent(&runtime, &dir, port);
    let mut service = StandIn {
        runtime: runtime.handle().clone(),
        state: dir.clone(),
        port,
        server: None,
        answer: false,
        reloads: false,
    };
    let err = handover(&mut service, &dns, Some(&pin())).unwrap_err();
    assert!(err.ends_with("the agent serves private DNS again"), "{err}");
    assert!(!dns.is_handed_over() && dns.is_listening());
    assert!(!service.serving());
    assert!(fs::metadata(format!("{dir}/vpn/dns.json")).is_ok());
    orbit_agent_vpn::dns::probe(
        SocketAddr::new(zone.listen, port),
        &zone.zone,
        Duration::from_secs(5),
    )
    .unwrap();
}

#[test]
fn startup_skips_the_listener_when_the_service_owns_port_53() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    Dns::detached(&dir).apply(published("127.0.0.1")).unwrap();
    let port = free_port();
    let skipped = start_in_process(runtime.handle().clone(), &dir, port, || true);
    assert!(skipped.is_handed_over());
    assert!(!skipped.is_listening());
    // The port stays free for the service.
    std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();

    let served = start_in_process(runtime.handle().clone(), &dir, port, || false);
    assert!(!served.is_handed_over());
    assert!(served.is_listening());
}

#[test]
fn a_node_without_the_unit_never_waits_at_startup() {
    let started = Instant::now();
    assert!(!service_owns_port("orbit-test-nonexistent"));
    assert!(started.elapsed() < STARTUP_WAIT);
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

    // The plan is the unit and the running service; the handover, not the runner, carries it out.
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

// `dns.converge`, verification and retirement.

fn dual(listen: &str, lan: &str, gateway: &str) -> Published {
    serde_json::from_value(json!({
        "listen": listen,
        "lan": lan,
        "zone": {"records": {"gateway.orbit": gateway}, "suffixes": {"test": "10.6.0.7"}}
    }))
    .unwrap()
}

#[test]
fn an_upgraded_node_without_orbit_dns_answers_every_address_through_the_fallback() {
    // A node on this agent whose orbit-dns.service does not own port 53 (no pin yet): `dns.converge` is served
    // in-process, on the WireGuard and the LAN address, over UDP and TCP, and verified there.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let dns = start_in_process(runtime.handle().clone(), &dir, 0, || false);
    let log = Log::default();
    let mut service = FakeService {
        log: log.clone(),
        ..FakeService::default()
    };
    let zone = dual("127.0.0.1", "127.0.0.2", "10.6.0.2");
    let out = publish(&mut service, &dns, zone.clone()).unwrap();
    assert_eq!(out["served_by"], "agent");
    assert_eq!(out["digest"], zone.digest());
    assert!(
        log.borrow().is_empty(),
        "the absent service is never asked to verify"
    );
    for address in zone.listeners() {
        let port = dns.port_of(address).expect("listening");
        orbit_agent_vpn::dns::probe(
            SocketAddr::new(address, port),
            &zone.zone,
            Duration::from_secs(5),
        )
        .unwrap();
    }
    // LAN removal: the next zone has no `lan`, its listener goes and the WireGuard one keeps answering.
    let wireguard_only = published("127.0.0.1");
    publish(&mut service, &dns, wireguard_only.clone()).unwrap();
    assert_eq!(dns.port_of("127.0.0.2".parse().unwrap()), None);
    assert_eq!(dns.saved_zone().unwrap().unwrap().lan, None);
}

#[test]
fn a_stale_service_answer_fails_publication_and_restores_the_previous_zone() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let port = free_port();
    let (dns, before) = serving_agent(&runtime, &dir, port);
    // A service that took the port and never reloads its zone file.
    let mut service = StandIn {
        runtime: runtime.handle().clone(),
        state: dir.clone(),
        port,
        server: None,
        answer: true,
        reloads: false,
    };
    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::HandedOver)
    );
    let mut next = before.clone();
    next.zone
        .records
        .insert("gateway.orbit".into(), "10.6.0.20".parse().unwrap());
    let err = publish(&mut service, &dns, next.clone()).unwrap_err();
    assert!(err.starts_with("dns.verify_failed"), "{err}");
    assert!(err.ends_with("the previous zone is served again"), "{err}");
    assert_eq!(
        dns.saved_zone().unwrap(),
        Some(before.clone()),
        "the last working zone"
    );

    // The same zone verifies once the service serves what was saved.
    service.reloads = true;
    let out = publish(&mut service, &dns, next.clone()).unwrap();
    assert_eq!(out["served_by"], "orbit-dns");
    assert_eq!(dns.saved_zone().unwrap(), Some(next));
}

#[test]
fn a_service_that_stopped_serving_gives_publication_back_to_the_fallback() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let dns = Dns::start_with(runtime.handle().clone(), &dir, 0, true);
    assert!(dns.is_handed_over());
    let mut gone = FakeService::default();
    let out = publish(&mut gone, &dns, published("127.0.0.1")).unwrap();
    assert_eq!(out["served_by"], "agent");
    assert!(!dns.is_handed_over() && dns.is_listening());
}

#[test]
fn deferred_outcomes_record_the_role_installed_but_never_applied() {
    assert!(Outcome::NoPin.problem().is_some());
    assert!(Outcome::NoZone.problem().is_some());
    assert!(Outcome::Serving.problem().is_none());
    assert!(Outcome::HandedOver.problem().is_none());
}

#[test]
fn retirement_stops_the_service_before_the_zone_and_is_idempotent_across_a_crash() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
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
    let out = retire(&mut service, &dns, remove).unwrap();
    assert_eq!(*log.borrow(), ["retire", "withdraw", "remove"]);
    assert_eq!(out["zone_withdrawn"], true);

    // A crash after the stop and before the file went: the service is already gone, the file is still there.
    *dns.zone.borrow_mut() = Some(published("10.6.0.1"));
    log.borrow_mut().clear();
    let out = retire(&mut service, &dns, || Ok(Vec::new())).unwrap();
    assert_eq!(*log.borrow(), ["retire", "withdraw"]);
    assert_eq!(out["zone_withdrawn"], true);
    // Everything done: again is a no-op that succeeds.
    let out = retire(&mut service, &dns, || Ok(Vec::new())).unwrap();
    assert_eq!(out["zone_withdrawn"], false);
    assert_eq!(*removed.borrow(), 1);
}

#[test]
fn retirement_keeps_the_zone_while_the_service_process_lives() {
    let log = Log::default();
    let dns = FakeDns::serving(&log);
    let mut service = FakeService {
        log: log.clone(),
        lingers: true,
        ..FakeService::default()
    };
    let err = retire(&mut service, &dns, || unreachable!()).unwrap_err();
    assert!(err.starts_with("dns.retire_failed"), "{err}");
    assert_eq!(*log.borrow(), ["retire"]);
    assert!(dns.zone.borrow().is_some(), "vpn/dns.json is kept");
}

#[test]
fn retirement_with_the_real_server_frees_the_port_and_deletes_the_zone() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let port = free_port();
    let (dns, _) = serving_agent(&runtime, &dir, port);
    let mut service = StandIn {
        runtime: runtime.handle().clone(),
        state: dir.clone(),
        port,
        server: None,
        answer: true,
        reloads: false,
    };
    handover(&mut service, &dns, Some(&pin())).unwrap();
    retire(&mut service, &dns, || Ok(Vec::new())).unwrap();
    assert!(!service.serving() && !dns.is_listening());
    assert!(fs::metadata(format!("{dir}/vpn/dns.json")).is_err());
    std::net::TcpListener::bind(("127.0.0.1", port)).expect("port 53 stand-in is free");
}

#[test]
fn a_cold_dns_only_install_defers_then_serves_the_first_zone_and_hands_it_over() {
    // A node that holds `dns` and not `vpn`, with no zone yet: the pinned install is deferred (never verified), the
    // first `dns.converge` is served by the fallback, and the next install moves port 53 to the service.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dir = dir.path().to_string_lossy().into_owned();
    let port = free_port();
    let dns = start_in_process(runtime.handle().clone(), &dir, port, || false);
    assert!(
        !dns.is_listening(),
        "nothing to serve before the first zone"
    );
    let mut service = StandIn {
        runtime: runtime.handle().clone(),
        state: dir.clone(),
        port,
        server: None,
        answer: true,
        reloads: true,
    };
    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::NoZone)
    );
    assert!(!service.serving(), "a deferred install starts nothing");

    let zone = published("127.0.0.1");
    let out = publish(&mut service, &dns, zone.clone()).unwrap();
    assert_eq!(out["served_by"], "agent");
    orbit_agent_vpn::dns::probe(
        SocketAddr::new(zone.listen, port),
        &zone.zone,
        Duration::from_secs(5),
    )
    .unwrap();

    assert_eq!(
        handover(&mut service, &dns, Some(&pin())),
        Ok(Outcome::HandedOver)
    );
    let mut next = zone.clone();
    next.zone
        .records
        .insert("gateway.orbit".into(), "10.6.0.30".parse().unwrap());
    let out = publish(&mut service, &dns, next.clone()).unwrap();
    assert_eq!(out["served_by"], "orbit-dns");
    orbit_agent_vpn::dns::probe(
        SocketAddr::new(next.listen, port),
        &next.zone,
        Duration::from_secs(5),
    )
    .unwrap();
}
