//! The observation table in a real kernel, inside a network namespace of its own: a `peer` behind `wg0` and a
//! `container` behind `docker0`, with Docker's DNAT of host port 15432 to the container's 5432.

use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd as _;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use orbit_proto::firewall::audit::{FlowPath, Protocol};

use super::*;
use crate::policy;
use crate::policy::observe::{self, Flow};
use crate::rules;

const TABLE: &str = "test_firewall_observe";
const MAIN: &str = "test_firewall";

/// Runs `program` in this thread's network namespace.
pub(super) fn run(program: &str, args: &[&str]) {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A namespace that ends with the process holding it.
pub(super) struct Namespace(Child);

impl Namespace {
    pub(super) fn new() -> Self {
        let child = Command::new("unshare")
            .args(["--net", "sleep", "60"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let own = std::fs::read_link("/proc/thread-self/ns/net").unwrap();
        let theirs = format!("/proc/{}/ns/net", child.id());
        let ready = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            std::fs::read_link(&theirs).is_ok_and(|ns| ns != own)
        });
        assert!(ready, "unshare made no namespace");
        Self(child)
    }

    /// Runs `work` on a thread inside the namespace.
    pub(super) fn enter<T: Send>(&self, work: impl FnOnce() -> T + Send) -> T {
        let file = std::fs::File::open(format!("/proc/{}/ns/net", self.0.id())).unwrap();
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    // SAFETY: file is a live network namespace descriptor, and only this thread moves into it.
                    let rc = unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) };
                    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
                    work()
                })
                .join()
                .unwrap()
        })
    }

    /// Joins this namespace to the caller's: `name` with `address` here, `eth0` with `inside` there.
    pub(super) fn link(&self, name: &str, address: &str, inside: &str) {
        let pid = self.0.id().to_string();
        run(
            "ip",
            &[
                "link", "add", name, "type", "veth", "peer", "eth0", "netns", &pid,
            ],
        );
        run("ip", &["address", "add", address, "dev", name]);
        run("ip", &["link", "set", name, "up"]);
        self.enter(|| {
            run("ip", &["address", "add", inside, "dev", "eth0"]);
            run("ip", &["link", "set", "eth0", "up"]);
            let router = address.split_once('/').unwrap().0;
            run("ip", &["route", "add", "default", "via", router]);
        });
    }
}

impl Drop for Namespace {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn key(flow: &Flow) -> (String, u16, Protocol, FlowPath) {
    let addresses = format!("{} > {}", flow.source, flow.destination);
    (addresses, flow.port, flow.protocol, flow.path)
}

#[test]
#[ignore = "requires root, ip and nft, and makes disposable network namespaces"]
fn the_kernel_records_callers_and_treats_packets_the_same() {
    // SAFETY: unshare takes only flags and changes the calling test thread's namespace.
    let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    let (peer, container) = (Namespace::new(), Namespace::new());
    peer.link("wg0", "10.44.0.1/24", "10.44.0.2/24");
    container.link("docker0", "172.17.0.1/16", "172.17.0.2/16");
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
    run(
        "nft",
        &[
            "add table ip nat; add chain ip nat pre { type nat hook prerouting priority -100; }; \
           add rule ip nat pre iifname wg0 tcp dport 15432 dnat to 172.17.0.2:5432",
        ],
    );
    let _published = container.enter(|| TcpListener::bind("172.17.0.2:5432").unwrap());
    let _open = TcpListener::bind("10.44.0.1:7001").unwrap();
    let _denied = TcpListener::bind("10.44.0.1:7002").unwrap();

    // Orbit's own policy admits the interface whole, and an operator denies one port.
    let mut host = policy::HostPolicy::enforce();
    host.wireguard_interface = Some("wg0".into());
    let (input, forward) = rules::table_rules(&[rules::FirewallRule {
        id: 1,
        action: rules::Verdict::Deny,
        port: "7002".into(),
        protocol: rules::Transport::Tcp,
        source: "any".into(),
    }]);
    let main = policy::render_with_policy(MAIN, &input, &forward, &host).unwrap();
    let kernel = NodeNetfilter;
    kernel.replace(&main).unwrap();

    let reaches = || {
        [7001, 7002, 15432].map(|port| {
            let to = SocketAddr::from(([10, 44, 0, 1], port));
            peer.enter(|| TcpStream::connect_timeout(&to, Duration::from_millis(400)).is_ok())
        })
    };
    let decided = [true, false, true];
    assert_eq!(reaches(), decided, "without the observation table");
    assert_eq!(
        observe::read(&kernel, TABLE, "wg0").unwrap_err().code,
        "firewall.observation_missing"
    );

    assert!(observe::ensure(&kernel, TABLE, "wg0", 1000).unwrap());
    assert_eq!(reaches(), decided, "with the observation table");
    // Nothing answers these two datagrams, so both are in state `new`.
    peer.enter(|| {
        let socket = UdpSocket::bind("10.44.0.2:0").unwrap();
        for _ in 0..2 {
            socket.send_to(b"x", "10.44.0.1:15432").unwrap();
        }
    });
    let recorded = |since| {
        let observation = observe::read(&kernel, TABLE, "wg0").unwrap();
        assert_eq!((observation.since, observation.full), (since, false));
        let mut flows = observation.flows;
        flows.sort_by_key(|flow| (flow.path, flow.port));
        flows
    };
    let flows = recorded(1000);
    let peers = || "10.44.0.2 > 10.44.0.1".to_owned();
    assert_eq!(
        flows.iter().map(key).collect::<Vec<_>>(),
        [
            (peers(), 7001, Protocol::Tcp, FlowPath::Host),
            (peers(), 15432, Protocol::Udp, FlowPath::Host),
            // The port the peer used, and nothing about 7002, which the policy table dropped.
            (peers(), 15432, Protocol::Tcp, FlowPath::Docker),
        ]
    );
    assert_eq!(flows[1].new_state_packets, 2);
    assert!(flows.iter().all(|flow| flow.idle_ms < 30_000), "{flows:?}");

    // The flows outlive a repeat and a replacement of the policy table. Another interface starts over.
    assert!(!observe::ensure(&kernel, TABLE, "wg0", 2000).unwrap());
    kernel.replace(&main).unwrap();
    assert_eq!(
        recorded(1000).iter().map(key).collect::<Vec<_>>(),
        flows.iter().map(key).collect::<Vec<_>>()
    );
    assert_eq!(
        observe::read(&kernel, TABLE, "wg1").unwrap_err().code,
        "firewall.observation_outdated"
    );
    assert!(observe::ensure(&kernel, TABLE, "wg1", 3000).unwrap());
    assert!(observe::ensure(&kernel, TABLE, "wg0", 4000).unwrap());
    assert_eq!(recorded(4000), Vec::<Flow>::new());

    // A full set takes no new flow and stops no packet.
    let mut small = observe::ruleset(TABLE, "wg0", 5000).unwrap();
    for set in &mut small.sets {
        set.size = 1;
    }
    kernel.replace(&small).unwrap();
    let another = TcpListener::bind("10.44.0.1:7004").unwrap();
    assert_eq!(reaches(), decided, "while the sets fill");
    let to = another.local_addr().unwrap();
    assert!(peer.enter(|| TcpStream::connect_timeout(&to, Duration::from_millis(400)).is_ok()));
    assert_eq!(kernel.elements(TABLE, "host_flows").unwrap().len(), 1);
    assert_eq!(reaches(), decided, "with a full set");

    // An element goes once no new packet restarted its timeout.
    let mut brief = observe::ruleset(TABLE, "wg0", 6000).unwrap();
    for set in &mut brief.sets {
        set.timeout_ms = 1500;
    }
    kernel.replace(&brief).unwrap();
    assert_eq!(reaches(), decided);
    let live = kernel.elements(TABLE, "docker_flows").unwrap();
    assert_eq!(live.len(), 1);
    assert!(
        live[0]
            .expires_ms
            .is_some_and(|left| (1..=1500).contains(&left)),
        "{live:?}"
    );
    std::thread::sleep(Duration::from_millis(1800));
    assert_eq!(
        kernel.elements(TABLE, "docker_flows").unwrap(),
        Vec::<Element>::new()
    );
}
