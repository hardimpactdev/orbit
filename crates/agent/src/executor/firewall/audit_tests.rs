use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use orbit_firewall::nft::Element;
use orbit_proto::firewall::audit::{FlowPath, MAX_REPLY_BYTES, Protocol};

use super::super::tests::{TestKernel, settings, test_ports};
use super::*;

/// Readers that all answer at once with nothing to report.
fn quiet() -> Readers {
    Readers {
        rules: Box::new(|| Rules {
            mode: Some(PolicyMode::Enforce),
            counters: Section::ok(Vec::new(), false),
            grants: Section::ok(Vec::new(), false),
            wireguard_ports: WireguardPorts::Admitted(Vec::new()),
        }),
        flows: Box::new(|| Flows {
            section: Section::ok(Vec::new(), false),
            observed_since: None,
            full: false,
        }),
        listeners: Box::new(|| Section::ok(Vec::new(), false)),
        docker_ports: Box::new(|| Section::ok(Vec::new(), false)),
        ufw_rules: Box::new(|| Section::ok(Vec::new(), false)),
    }
}

fn code<T>(section: &Section<T>) -> Option<&str> {
    assert_eq!(section.status == Status::Ok, section.items.is_some());
    assert_eq!(
        section.status == Status::Error,
        section.error_code.is_some()
    );
    section.error_code.as_deref()
}

/// The grants are what the kernel holds open, not what the agent once wrote down, and only a hub admits its `WireGuard`
/// port.
#[test]
fn audit_tells_the_live_grants_and_the_admitted_wireguard_ports() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
    let now = Utc::now();
    let read = || rules(&kernel.host(&roles), now);
    assert_eq!(read().grants.items, Some(Vec::new()));
    assert_eq!(
        read().wireguard_ports,
        WireguardPorts::Admitted(Vec::new()),
        "a member admits none"
    );

    let element = |source: u8, expires_ms: Option<u64>| {
        let mut key = b"orbit".to_vec();
        key.resize(16, 0);
        key.extend([10, 44, 0, source, 10, 44, 0, 10]);
        key.extend(4460u16.to_be_bytes());
        key.resize(28, 0);
        let element = Element {
            key,
            packets: None,
            expires_ms,
            comment: None,
        };
        (grants::SET.to_owned(), element)
    };
    let mut table = kernel.ruleset();
    let elements = [
        element(11, Some(60_000)),
        element(12, None),
        element(13, Some(0)),
    ];
    table.elements.extend(elements);
    kernel.table.replace(Some(table));
    let grant = |source: u8, until| Grant {
        interface: "orbit".into(),
        source: [10, 44, 0, source].into(),
        destination: [10, 44, 0, 10].into(),
        port: 4460,
        until,
    };
    let end = (now + TimeDelta::seconds(60)).trunc_subsecs(0);
    let open = vec![grant(11, Some(end)), grant(12, None)];
    assert_eq!(read().grants, Section::ok(open, false));

    // Neither an entry that does not read nor a failed read looks like a node without grants.
    let mut table = kernel.ruleset();
    let mut odd = element(14, None);
    odd.1.key.truncate(20);
    table.elements.push(odd);
    kernel.table.replace(Some(table));
    let unreadable = read();
    assert_eq!(code(&unreadable.grants), Some(READ_FAILED));
    assert_eq!(code(&unreadable.counters), None);
    kernel.fail_read.set(true);
    assert_eq!(code(&read().grants), Some(READ_FAILED));
    kernel.fail_read.set(false);

    TestKernel::install_vpn(&roles);
    kernel.configure(&roles, Some(test_ports())).unwrap();
    let hub = WireguardPorts::Admitted(vec![test_ports().wireguard.unwrap().get()]);
    assert_eq!(read().wireguard_ports, hub);
}

#[test]
fn audit_reports_floor_counters_by_chain_and_comment() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
    kernel.save_deny(&roles);
    // Every rule counted one packet more than the rule above it.
    let table = kernel.ruleset();
    *kernel.packets.borrow_mut() = (1..=table.rules.len() as u64).collect();
    let sum = |chain: &str, comment: &str| {
        let rules = table.rules.iter().zip(1..);
        rules
            .filter(|(rule, _)| rule.chain == chain && rule.comment == comment)
            .map(|(_, packets)| packets)
            .sum::<u64>()
    };

    let read = rules(&kernel.host(&roles), Utc::now());
    let (mode, section) = (read.mode, read.counters);
    assert_eq!((mode, code(&section)), (Some(PolicyMode::Enforce), None));
    let items = section.items.unwrap();
    for (chain, comment) in [
        ("input", "floor:wireguard-if"),
        // One rule for each Docker bridge, one entry for both.
        ("forward", "floor:wireguard-docker-dnat"),
        ("input", "floor:established"),
        ("forward", "floor:established"),
        ("input", "orbit:rule-1"),
    ] {
        let found: Vec<_> = items
            .iter()
            .filter(|rule| rule.chain == chain && rule.comment == comment)
            .collect();
        assert_eq!(found.len(), 1, "{chain} {comment}");
        assert_eq!(found[0].packets, Some(sum(chain, comment)));
        assert!(found[0].packets > Some(0));
    }
    let floor = items.iter().rposition(|r| r.comment.starts_with("floor:"));
    let operator = items.iter().position(|r| r.comment == "orbit:rule-1");
    assert!(floor < operator, "a cut list loses the floor last");
}

#[test]
fn audit_separates_an_absent_coexist_table_from_a_failed_read() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let read = || rules(&kernel.host(&roles), Utc::now());
    let found = read();
    let (mode, section) = (found.mode, found.counters);
    assert_eq!(mode, None);
    assert_eq!(code(&section), Some("firewall_audit.not_restored"));
    assert_eq!(code(&found.grants), Some("firewall_audit.not_restored"));
    assert_eq!(found.wireguard_ports, WireguardPorts::Unread);

    kernel.restore(&roles, || Ok(PolicyMode::Coexist)).unwrap();
    let coexist = Some(PolicyMode::Coexist);
    let absent = Section::without(Status::Absent);
    let shared = read();
    assert_eq!((shared.mode, shared.counters), (coexist, absent));
    kernel.fail_read.set(true);
    let found = read();
    let (mode, section) = (found.mode, found.counters);
    assert_eq!((mode, code(&section)), (coexist, Some(READ_FAILED)));
    kernel.fail_read.set(false);

    // A rule needs the table, in this mode too.
    kernel.save_deny(&roles);
    assert_eq!(code(&read().counters), None);
    kernel.reboot();
    assert_eq!(code(&read().counters), Some("firewall_audit.table_missing"));
}

#[test]
fn audit_reports_a_missing_enforce_table_as_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
    kernel.reboot();
    let read = rules(&kernel.host(&roles), Utc::now());
    let (mode, section) = (read.mode, read.counters);
    assert_eq!(mode, Some(PolicyMode::Enforce));
    assert_eq!(code(&section), Some("firewall_audit.table_missing"));
}

#[test]
fn audit_flows_carry_interface_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.wireguard_interface = Some("wg-shared".into());
    let kernel = TestKernel::default();
    let table = super::super::tables("orbit")[1].clone();
    let now: DateTime<Utc> = "2026-12-28T10:00:00.5Z".parse().unwrap();
    let read = || flows(&&kernel, &table, "wg-shared", now);
    assert_eq!(
        read(),
        unread_flows("firewall_audit.observation_missing"),
        "a table that could not be installed"
    );

    kernel.restore(&roles, || Ok(PolicyMode::Coexist)).unwrap();
    let day = 24 * 60 * 60 * 1000;
    let element = |last: u8, protocol: u8, port: u16, days_left: u64| {
        let [high, low] = port.to_be_bytes();
        Element {
            key: vec![
                10, 44, 0, last, 10, 44, 0, 1, protocol, 0, 0, 0, high, low, 0, 0,
            ],
            packets: Some(u64::from(last)),
            expires_ms: Some(days_left * day),
            comment: None,
        }
    };
    *kernel.elements.borrow_mut() = vec![
        ("host_flows", element(2, 17, 53, 10)),
        ("docker_flows", element(3, 6, 15432, 29)),
    ];
    let read = read();
    let flow = |last, protocol, port, path, last_seen: &str| Flow {
        source: Ipv4Addr::new(10, 44, 0, last),
        destination: Ipv4Addr::new(10, 44, 0, 1),
        port,
        protocol,
        interface: "wg-shared".into(),
        path,
        new_state_packets: last.into(),
        last_seen: last_seen.parse().unwrap(),
    };
    assert_eq!(
        read.section.items.unwrap(),
        [
            flow(
                3,
                Protocol::Tcp,
                15432,
                FlowPath::Docker,
                "2026-12-27T10:00:00Z"
            ),
            flow(2, Protocol::Udp, 53, FlowPath::Host, "2026-12-08T10:00:00Z"),
        ]
    );
    assert!(read.observed_since.is_some() && !read.full);

    kernel.fail_observation.set(true);
    assert_eq!(
        flows(&&kernel, &table, "wg-shared", now),
        unread_flows(READ_FAILED)
    );
}

/// One line of a socket table: a local address, a state and an inode.
fn socket_line(address: IpAddr, port: u16, state: &str, inode: u64) -> String {
    let bytes = match address {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    let words: String = bytes
        .chunks(4)
        .map(|word| format!("{:08X}", u32::from_ne_bytes(word.try_into().unwrap())))
        .collect();
    format!("   0: {words}:{port:04X} 0:0000 {state} 0:0 00:0 0 0 0 {inode} 2 0\n")
}

#[test]
fn audit_lists_non_loopback_tcp_and_udp_listeners_with_comm_only() {
    let proc = tempfile::tempdir().unwrap();
    let write = |name: &str, lines: &[(&str, u16, &str, u64)]| {
        let lines = lines.iter().map(|(address, port, state, inode)| {
            socket_line(address.parse().unwrap(), *port, state, *inode)
        });
        let text = "  sl  local_address rem_address\n".to_owned() + &lines.collect::<String>();
        fs::create_dir_all(proc.path().join("net")).unwrap();
        fs::write(proc.path().join("net").join(name), text).unwrap();
    };
    write(
        "tcp",
        &[
            ("10.44.0.1", 8080, "0A", 11),
            ("127.0.0.53", 53, "0A", 12),
            ("10.44.0.1", 8080, "01", 13),
        ],
    );
    write(
        "tcp6",
        &[
            ("::", 443, "0A", 14),
            ("::1", 631, "0A", 15),
            ("::ffff:127.0.0.1", 9000, "0A", 16),
            ("::ffff:192.0.2.5", 9001, "0A", 17),
        ],
    );
    // An unconnected socket receives from anyone, a connected one does not. WireGuard's belongs to the kernel.
    write(
        "udp",
        &[
            ("0.0.0.0", 51820, "07", 0),
            ("10.44.0.1", 5353, "07", 18),
            ("10.44.0.1", 40000, "01", 19),
        ],
    );
    let process = |pid: &str, comm: &str, sockets: &[u64]| {
        let dir = proc.path().join(pid);
        fs::create_dir_all(dir.join("fd")).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        fs::write(dir.join("cmdline"), "app\0--password=synthetic-secret\0").unwrap();
        fs::write(dir.join("environ"), "TOKEN=synthetic-secret\0").unwrap();
        for (fd, inode) in sockets.iter().enumerate() {
            let link = dir.join("fd").join(fd.to_string());
            std::os::unix::fs::symlink(format!("socket:[{inode}]"), link).unwrap();
        }
    };
    process("1", "systemd", &[14]);
    process("20", "caddy", &[14, 11, 12]);
    process("21", "caddy", &[14]);
    process("30", "resolver\u{7}", &[18, 17]);
    fs::create_dir_all(proc.path().join("sys/fd")).unwrap();

    let soon = || Instant::now() + Duration::from_secs(5);
    let section = listening(proc.path(), soon());
    assert_eq!(code(&section), None);
    assert!(
        !serde_json::to_string(&section)
            .unwrap()
            .contains("synthetic")
    );
    let listener = |protocol, address: &str, port, process: Option<&str>| Listener {
        protocol,
        address: address.parse().unwrap(),
        port,
        process: process.map(str::to_owned),
    };
    let (tcp, udp) = (Protocol::Tcp, Protocol::Udp);
    assert_eq!(
        section.items.unwrap(),
        [
            listener(tcp, "10.44.0.1", 8080, Some("caddy")),
            listener(tcp, "192.0.2.5", 9001, Some("resolver")),
            listener(tcp, "::", 443, Some("caddy")),
            listener(tcp, "::", 443, Some("systemd")),
            listener(udp, "0.0.0.0", 51820, None),
            listener(udp, "10.44.0.1", 5353, Some("resolver")),
        ]
    );

    assert_eq!(
        code(&listening(proc.path(), Instant::now())),
        Some(TIMED_OUT)
    );
    fs::write(proc.path().join("net/udp"), "header\nnonsense\n").unwrap();
    assert_eq!(code(&listening(proc.path(), soon())), Some(READ_FAILED));
    fs::remove_file(proc.path().join("net/udp")).unwrap();
    assert_eq!(code(&listening(proc.path(), soon())), Some(READ_FAILED));
}

fn port(name: &str, address: &str, host_port: u16, protocol: Protocol) -> PublishedPort {
    PublishedPort {
        name: name.into(),
        image: format!("registry.example/{name}@sha256:{}", "a".repeat(64)),
        host_address: address.parse().unwrap(),
        host_port,
        container_port: 5432,
        protocol,
    }
}

#[test]
fn audit_lists_live_docker_bindings() {
    let ports = [
        port("web", "::", 5353, Protocol::Udp),
        port("db", "192.0.2.10", 15432, Protocol::Tcp),
    ];
    let listed = ports.to_vec();
    let section = published(true, || Ok(true), || Ok(listed));
    let [web, db] = ports;
    assert_eq!(section, Section::ok(vec![db, web], false));
    let json = serde_json::to_value(&section.items.unwrap()[0]).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "name": "db", "image": format!("registry.example/db@sha256:{}", "a".repeat(64)),
            "host_address": "192.0.2.10", "host_port": 15432, "container_port": 5432, "protocol": "tcp"
        })
    );
}

#[test]
fn audit_marks_docker_and_ufw_absent() {
    assert_eq!(
        published(
            false,
            || panic!("nothing to look for"),
            || panic!("nothing to ask")
        ),
        Section::without(Status::Absent)
    );
    for status in [Status::Absent, Status::Inactive] {
        assert_eq!(
            numbered(Ok(Section::without(status))),
            Section::without(status)
        );
    }
}

#[test]
fn audit_marks_a_failed_docker_read_as_error_not_empty() {
    for (failure, expected) in [
        ("docker.engine_failed", "firewall_audit.docker_unavailable"),
        ("docker.timeout", TIMED_OUT),
    ] {
        let section = published(
            true,
            || Ok(true),
            || Err(orbit_docker::Failure::new(failure)),
        );
        assert_eq!(code(&section), Some(expected));
    }
    let section = numbered(Err(io::Error::other("exit status 1")));
    assert_eq!(code(&section), Some("firewall_audit.ufw_failed"));
    let section = numbered(Err(io::ErrorKind::TimedOut.into()));
    assert_eq!(code(&section), Some(TIMED_OUT));
}

#[test]
fn audit_never_connects_to_the_socket_of_a_stopped_docker() {
    let proc = tempfile::tempdir().unwrap();
    let soon = || Instant::now() + Duration::from_secs(5);
    fs::create_dir_all(proc.path().join("net")).unwrap();
    let sockets = |lines: &[&str]| {
        let text = "Num RefCount Protocol Flags Type St Inode Path\n".to_owned() + &lines.concat();
        fs::write(proc.path().join("net/unix"), text).unwrap();
    };
    let hold = |pid: &str, inode: u64| {
        let fd = proc.path().join(pid).join("fd");
        fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink(format!("socket:[{inode}]"), fd.join("3")).unwrap();
    };
    let read = |connects: bool| {
        published(
            true,
            || listeners::served(proc.path(), &DOCKER_SOCKETS, soon()),
            || {
                assert!(connects, "a connection would start Docker");
                Ok(Vec::new())
            },
        )
    };
    // One socket listens, one is a connection to it, and one has another name.
    let listening = "0: 00000002 00000000 00010000 0001 01 70 /run/docker.sock\n";
    let connected = "0: 00000003 00000000 00000000 0001 03 71 /run/docker.sock\n";
    let other = "0: 00000002 00000000 00010000 0001 01 72 /run/other.sock\n";
    let unbound = "0: 00000002 00000000 00010000 0001 01 73\n";
    let inactive = Some("firewall_audit.docker_inactive");

    // Installed, with neither a daemon nor systemd on the socket.
    sockets(&[other, unbound]);
    hold("50", 72);
    assert_eq!(code(&read(false)), inactive);
    // systemd listens for a stopped daemon. A client that still holds its connection is no daemon.
    sockets(&[listening, connected, other, unbound]);
    hold("1", 70);
    hold("51", 71);
    assert_eq!(code(&read(false)), inactive);
    // The daemon that systemd started holds the same socket.
    hold("60", 70);
    assert_eq!(read(true), Section::ok(Vec::new(), false));
    // A daemon that made its own socket names it by the other path.
    sockets(&["0: 00000002 00000000 00010000 0001 01 70 /var/run/docker.sock\n"]);
    fs::remove_dir_all(proc.path().join("1")).unwrap();
    assert_eq!(read(true), Section::ok(Vec::new(), false));
    // Without the table nobody knows, so nobody connects.
    fs::remove_file(proc.path().join("net/unix")).unwrap();
    assert_eq!(code(&read(false)), Some(READ_FAILED));
}

/// systemd's own socket activation, with a stand-in for the daemon.
#[test]
#[ignore = "requires root, systemd and python3, and makes two transient units"]
fn a_real_activation_socket_stays_untouched_until_its_daemon_runs() {
    use std::process::Command;

    struct Units(String);
    impl Units {
        fn is(&self, kind: &str) -> String {
            let unit = format!("{}.{kind}", self.0);
            let out = Command::new("systemctl")
                .args(["is-active", &unit])
                .output();
            String::from_utf8(out.unwrap().stdout)
                .unwrap()
                .trim()
                .into()
        }
    }
    impl Drop for Units {
        fn drop(&mut self) {
            for kind in ["socket", "service"] {
                let unit = format!("{}.{kind}", self.0);
                let _ = Command::new("systemctl").args(["stop", &unit]).output();
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("docker.sock");
    let socket = socket.to_str().unwrap();
    let daemon = dir.path().join("daemon.py");
    fs::write(
        &daemon,
        r#"import json, socket
s = socket.socket(fileno=3)
body = json.dumps([{"Names": ["/db"], "Image": "postgres:18", "Ports": [
    {"IP": "192.0.2.10", "PrivatePort": 5432, "PublicPort": 15432, "Type": "tcp"}]}]).encode()
while True:
    c, _ = s.accept()
    if c.recv(65536):
        c.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
    c.close()
"#,
    )
    .unwrap();
    let units = Units(format!("orbit-audit-test-{}", std::process::id()));
    let made = Command::new("systemd-run")
        .args(["--quiet", "--unit", &units.0])
        .arg(format!("--socket-property=ListenStream={socket}"))
        .args(["/usr/bin/python3", daemon.to_str().unwrap()])
        .status();
    assert!(made.unwrap().success());
    let read = || {
        published(
            true,
            || {
                let until = Instant::now() + READER_LIMIT;
                listeners::served(Path::new("/proc"), &[socket], until)
            },
            || {
                orbit_caddy::block_on(async {
                    let client = orbit_docker::Client::new(socket, READER_LIMIT)?;
                    client.published().await
                })
                .unwrap()
            },
        )
    };
    let states = || (units.is("socket"), units.is("service"));
    let stopped = ("active".to_owned(), "inactive".to_owned());
    assert_eq!(states(), stopped);
    for _ in 0..3 {
        assert_eq!(code(&read()), Some("firewall_audit.docker_inactive"));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(states(), stopped, "an audit starts nothing");

    // The same connection that the audit withheld does start it, and then the audit reads it.
    std::os::unix::net::UnixStream::connect(socket).unwrap();
    let running = (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        units.is("service") == "active" && read().status == Status::Ok
    });
    assert!(running, "{:?}", states());
    let ports = read().items.unwrap();
    assert_eq!((ports.len(), ports[0].host_port), (1, 15432));

    // Stopped again under the listening socket.
    let service = format!("{}.service", units.0);
    let stop = Command::new("systemctl").args(["stop", &service]).output();
    assert!(stop.unwrap().status.success());
    assert_eq!(states(), stopped);
    assert_eq!(code(&read()), Some("firewall_audit.docker_inactive"));
    assert_eq!(states(), stopped);
}

#[test]
fn audit_lists_numbered_ufw_rules() {
    let plain = "[ 1] 22/tcp                     ALLOW IN    Anywhere                   # ssh";
    let lines = [
        plain.to_owned(),
        "[ 2] 80/tcp  ALLOW IN  Anywhere  # password=synthetic-one".into(),
        // A bell in the middle of the name must not hide the value.
        "[ 3] 81/tcp  ALLOW IN  Anywhere  # pass\u{7}word=synthetic-two\u{1b}[31m".into(),
        format!("[ 4] 82/tcp  ALLOW IN  Anywhere  # {}", "é".repeat(400)),
    ];
    let section = numbered(Ok(Section::ok(lines.to_vec(), false)));
    let items = section.items.unwrap();
    assert_eq!(items[0], plain, "verbatim");
    assert_eq!(
        items[1],
        "[ 2] 80/tcp  ALLOW IN  Anywhere  # password=[REDACTED]"
    );
    assert_eq!(
        items[2],
        "[ 3] 81/tcp  ALLOW IN  Anywhere  # password=[REDACTED]"
    );
    assert!(items[3].len() <= MAX_TEXT && items[3].ends_with('é'));
}

#[test]
fn audit_returns_other_sections_when_one_reader_stalls() {
    let (release, stalled) = mpsc::channel::<()>();
    let readers = Readers {
        docker_ports: Box::new(move || {
            let _ = stalled.recv();
            Section::ok(Vec::new(), false)
        }),
        listeners: Box::new(|| panic!("a reader that ends without an answer")),
        ..quiet()
    };
    let start = Instant::now();
    let audit = collect(readers, Duration::from_millis(200));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(code(&audit.docker_ports), Some(TIMED_OUT));
    assert_eq!(code(&audit.listeners), Some(READ_FAILED));
    assert_eq!(audit.mode, Some(PolicyMode::Enforce));
    assert_eq!(audit.rules.status, Status::Ok);
    assert_eq!(audit.flows.section.status, Status::Ok);
    assert_eq!(audit.ufw_rules.status, Status::Ok);
    drop(release);
    // Every reader starts at once, so one limit covers them all.
    assert!(READER_LIMIT < SECTION_LIMIT && SECTION_LIMIT < Duration::from_secs(20));
}

/// An agent that could not read its policy says so. Leaving the ports out is what an agent does that does not know them.
#[test]
fn audit_tells_unread_wireguard_ports_from_none() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let ports = |read: Reader<Rules>, limit| {
        let readers = Readers {
            rules: read,
            ..quiet()
        };
        let audit = collect(readers, limit);
        serde_json::to_value(audit)
            .unwrap()
            .get("wireguard_ports")
            .cloned()
    };
    let soon = Duration::from_millis(100);
    let whole = Duration::from_secs(10);
    let null = Some(serde_json::Value::Null);
    let (release, stalled) = mpsc::channel::<()>();
    let late = Box::new(move || {
        let _ = stalled.recv();
        Rules::unread(None, READ_FAILED)
    });
    assert_eq!(ports(late, soon), null, "the reader is not back in time");
    drop(release);
    let early = rules(&kernel.host(&roles), Utc::now());
    assert_eq!(
        ports(Box::new(|| early), whole),
        null,
        "nothing is restored yet"
    );
    kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
    let member = rules(&kernel.host(&roles), Utc::now());
    let none = Some(serde_json::json!([]));
    assert_eq!(ports(Box::new(|| member), whole), none);
}

#[test]
fn audit_caps_every_list_and_stays_under_the_reply_limit() {
    // As long as each entry can get, with characters that JSON escapes.
    let long = text(&"\"".repeat(1000));
    let (wide4, wide6) = (
        Ipv4Addr::BROADCAST,
        IpAddr::from(Ipv6Addr::from([0xff; 16])),
    );
    let flow = Flow {
        source: wide4,
        destination: wide4,
        port: u16::MAX,
        protocol: Protocol::Tcp,
        interface: "wireguard-iface".into(),
        path: FlowPath::Docker,
        new_state_packets: u64::MAX,
        last_seen: "2026-12-28T10:00:00Z".parse().unwrap(),
    };
    let rule = RuleCounter {
        chain: long.clone(),
        comment: long.clone(),
        packets: Some(u64::MAX),
    };
    let listener = Listener {
        protocol: Protocol::Tcp,
        address: wide6,
        port: u16::MAX,
        process: Some(long.clone()),
    };
    let published = PublishedPort {
        name: long.clone(),
        image: long.clone(),
        host_address: wide6,
        host_port: u16::MAX,
        container_port: u16::MAX,
        protocol: Protocol::Tcp,
    };
    let full = 4096;
    let grant = Grant {
        interface: "i".repeat(15),
        source: [255; 4].into(),
        destination: [255; 4].into(),
        port: u16::MAX,
        until: Some("2026-12-28T10:00:00Z".parse().unwrap()),
    };
    let readers = Readers {
        rules: Box::new(move || Rules {
            mode: Some(PolicyMode::Enforce),
            counters: Section::ok(vec![rule; full], false),
            grants: Section::ok(vec![grant; full], false),
            wireguard_ports: WireguardPorts::Admitted(vec![u16::MAX; 2]),
        }),
        flows: Box::new(move || Flows {
            section: Section::ok(vec![flow; full], false),
            observed_since: Some("2026-12-28T10:00:00Z".parse().unwrap()),
            full: true,
        }),
        listeners: Box::new(move || Section::ok(vec![listener; full], false)),
        docker_ports: Box::new(move || Section::ok(vec![published; full], false)),
        ufw_rules: Box::new(move || Section::ok(vec![long; full], false)),
    };
    let audit = collect(readers, Duration::from_secs(10));
    // `orbit-hub` measures the HTTP body and the MCP reply around it.
    let answer = serde_json::to_string(&orbit_proto::rpc::Answer::Ok(&audit)).unwrap();
    let nested = serde_json::to_string(&answer).unwrap().len();
    assert!(
        answer.len() < nested && nested < MAX_REPLY_BYTES,
        "{nested}"
    );
    assert!(audit.flows.full);
    assert!(audit.flows.section.items.as_ref().unwrap().len() > 1024);
    let grants = audit.grants.unwrap();
    assert!(grants.items.unwrap().len() > 64);
    for truncated in [
        grants.truncated,
        audit.rules.truncated,
        audit.flows.section.truncated,
        audit.listeners.truncated,
        audit.docker_ports.truncated,
        audit.ufw_rules.truncated,
    ] {
        assert!(truncated);
    }
}
