use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use orbit_firewall::nft::Element;
use orbit_proto::firewall::audit::{FlowPath, MAX_REPLY_BYTES, Protocol};

use super::super::tests::{TestKernel, settings};
use super::*;

/// Readers that all answer at once with nothing to report.
fn quiet() -> Readers {
    Readers {
        rules: Box::new(|| (Some(PolicyMode::Enforce), Section::ok(Vec::new(), false))),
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

    let (mode, section) = rules(&kernel.host(&roles));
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
    let read = || rules(&kernel.host(&roles));
    let (mode, section) = read();
    assert_eq!(mode, None);
    assert_eq!(code(&section), Some("firewall_audit.not_restored"));

    kernel.restore(&roles, || Ok(PolicyMode::Coexist)).unwrap();
    let coexist = Some(PolicyMode::Coexist);
    assert_eq!(read(), (coexist, Section::without(Status::Absent)));
    kernel.fail_read.set(true);
    let (mode, section) = read();
    assert_eq!((mode, code(&section)), (coexist, Some(READ_FAILED)));
    kernel.fail_read.set(false);

    // A rule needs the table, in this mode too.
    kernel.save_deny(&roles);
    assert_eq!(code(&read().1), None);
    kernel.reboot();
    assert_eq!(code(&read().1), Some("firewall_audit.table_missing"));
}

#[test]
fn audit_reports_a_missing_enforce_table_as_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
    kernel.reboot();
    let (mode, section) = rules(&kernel.host(&roles));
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
            packets: u64::from(last),
            expires_ms: days_left * day,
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
    let section = published(true, || Ok(listed));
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
        published(false, || panic!("nothing to ask")),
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
        let section = published(true, || Err(orbit_docker::Failure::new(failure)));
        assert_eq!(code(&section), Some(expected));
    }
    let section = numbered(Err(io::Error::other("exit status 1")));
    assert_eq!(code(&section), Some("firewall_audit.ufw_failed"));
    let section = numbered(Err(io::ErrorKind::TimedOut.into()));
    assert_eq!(code(&section), Some(TIMED_OUT));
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
    let readers = Readers {
        rules: Box::new(move || {
            let section = Section::ok(vec![rule; full], false);
            (Some(PolicyMode::Enforce), section)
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
    let answer = orbit_proto::rpc::Answer::Ok(&audit);
    let bytes = serde_json::to_vec(&answer).unwrap().len();
    assert!(bytes < MAX_REPLY_BYTES, "{bytes}");
    assert!(audit.flows.full);
    assert!(audit.flows.section.items.as_ref().unwrap().len() > 1024);
    for truncated in [
        audit.rules.truncated,
        audit.flows.section.truncated,
        audit.listeners.truncated,
        audit.docker_ports.truncated,
        audit.ufw_rules.truncated,
    ] {
        assert!(truncated);
    }

    // Short entries end at the count, and a list that fits is whole.
    let mut short = Section::ok(vec![1u8; 600], false);
    fit(&mut short, MAX_LISTENERS);
    assert_eq!((short.items.unwrap().len(), short.truncated), (512, true));
    let mut whole = Section::ok(vec![1u8; 512], false);
    fit(&mut whole, MAX_LISTENERS);
    assert_eq!((whole.items.unwrap().len(), whole.truncated), (512, false));
}
