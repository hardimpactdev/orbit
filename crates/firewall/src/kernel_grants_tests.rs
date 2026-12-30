//! Grants and revocation in a real kernel, inside a network namespace of its own: a `peer` behind `wg0`, a machine
//! `outside` behind `eth9`, and a `container` behind `docker0` whose port 5432 Docker publishes as 15432.

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::observe_tests::{Namespace, run};
use super::*;
use crate::conntrack::refused;
use crate::policy::{
    HostPolicy,
    grants::{self, End, Grant},
};
use crate::rules;
use crate::store::Firewall;

const OWN: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 1);
const PEER: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 2);

struct Lab {
    peer: Namespace,
    outside: Namespace,
    container: Namespace,
}

fn lab() -> Lab {
    // SAFETY: unshare takes only flags and changes the calling test thread's namespace.
    let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    run("ip", &["link", "set", "lo", "up"]);
    let [peer, outside, container] = [(); 3].map(|()| Namespace::new());
    peer.link("wg0", "10.44.0.1/24", "10.44.0.2/24");
    outside.link("eth9", "192.0.2.1/24", "192.0.2.2/24");
    container.link("docker0", "172.17.0.1/16", "172.17.0.2/16");
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
    run(
        "nft",
        &[
            "add table ip nat; add chain ip nat pre { type nat hook prerouting priority -100; }; \
           add rule ip nat pre tcp dport 15432 dnat to 172.17.0.2:5432",
        ],
    );
    Lab {
        peer,
        outside,
        container,
    }
}

fn firewall(policy: HostPolicy) -> Firewall<NodeNetfilter> {
    Firewall {
        netfilter: NodeNetfilter,
        table: "test_firewall".into(),
        rules: Vec::new(),
        policy,
        emergency: None,
        grants: Vec::new(),
    }
}

/// The peer's grant that ends in `left`, or stays.
fn grant(port: u16, left: Option<Duration>) -> Grant {
    let since = std::time::UNIX_EPOCH.elapsed().unwrap();
    let end = |left: Duration| End {
        at_ms: i64::try_from((since + left).as_millis()).unwrap(),
        left,
    };
    Grant {
        interface: Some("wg0".into()),
        source: PEER,
        destination: OWN,
        port: port.try_into().unwrap(),
        end: left.map(end),
    }
}

fn reaches(from: &Namespace, to: impl Into<SocketAddr>) -> bool {
    let to = to.into();
    from.enter(|| TcpStream::connect_timeout(&to, Duration::from_millis(300)).is_ok())
}

#[test]
#[ignore = "requires root, ip and nft, and makes disposable network namespaces"]
fn the_kernel_ends_a_grant_with_no_agent_running() {
    let lab = lab();
    let _listeners = [4460, 4461].map(|port| TcpListener::bind(("0.0.0.0", port)).unwrap());
    let mut firewall = firewall(HostPolicy::enforce());
    assert!(firewall.sync().unwrap());
    run("ip", &["address", "add", "10.44.0.3/24", "dev", "wg0"]);
    assert!(!reaches(&lab.peer, (OWN, 4460)));

    let limit = Duration::from_secs(3);
    let opened = Instant::now();
    let granted = [grant(4460, Some(limit)), grant(4461, None)];
    firewall.grants = granted.to_vec();
    assert!(firewall.sync_grants().unwrap());
    assert!(!firewall.sync_grants().unwrap(), "a repeat changes nothing");
    assert!(reaches(&lab.peer, (OWN, 4460)) && reaches(&lab.peer, (OWN, 4461)));
    assert!(
        !reaches(&lab.peer, ([10, 44, 0, 3], 4460)),
        "another address"
    );
    assert!(
        !reaches(&lab.outside, ([192, 0, 2, 1], 4460)),
        "another peer"
    );
    assert!(!reaches(&lab.outside, (OWN, 4460)), "another interface");
    let listed = std::process::Command::new("nft")
        .args(["list", "table", "inet", "test_firewall"])
        .output()
        .unwrap();
    let listed = String::from_utf8(listed.stdout).unwrap();
    assert!(
        listed.contains("\"wg0\" . 10.44.0.2 . 10.44.0.1 . 4460 timeout"),
        "{listed}"
    );

    // What the audit reads is what the kernel holds.
    let open = |firewall: &Firewall<NodeNetfilter>| {
        let live = firewall.netfilter.read(&firewall.table).unwrap();
        let mut open = grants::open(&live.elements).unwrap();
        open.sort_unstable_by_key(|grant| grant.port);
        for grant in &open {
            let tuple = (&*grant.interface, grant.source, grant.destination);
            assert_eq!(tuple, ("wg0", PEER, OWN));
        }
        let ends = open.into_iter().map(|grant| (grant.port, grant.left_ms));
        ends.collect::<Vec<_>>()
    };
    let held = open(&firewall);
    assert!(held[0].1.is_some_and(|left| left <= 3000), "{held:?}");
    assert_eq!((held[0].0, &held[1..]), (4460, &[(4461, None)][..]));

    // A new table takes along what is left of it, and the one that stays is part of the table.
    let mut less = granted;
    less[0].end.as_mut().unwrap().left -= opened.elapsed();
    firewall.grants = less.to_vec();
    firewall.policy.ssh_ports.push(2222);
    assert!(firewall.sync().unwrap() && reaches(&lab.peer, (OWN, 4460)));
    assert!(firewall.observe().unwrap().in_sync);

    std::thread::sleep((limit + Duration::from_millis(200)).saturating_sub(opened.elapsed()));
    assert!(!reaches(&lab.peer, (OWN, 4460)), "the kernel ended it");
    assert_eq!(open(&firewall), [(4461, None)]);
    assert!(reaches(&lab.peer, (OWN, 4461)) && firewall.observe().unwrap().in_sync);

    // One that the kernel just took out can still be granted anew and taken away, and an end can move.
    for left in [Some(limit), Some(limit * 100), None] {
        firewall.grants = vec![grant(4460, left)];
        assert!(firewall.sync_grants().unwrap(), "{left:?}");
        let live = firewall.netfilter.read(&firewall.table).unwrap().elements;
        assert_eq!(live.len(), 1);
        let held = live[0].1.expires_ms.map(|ms| ms.div_ceil(1000));
        assert_eq!(held, left.map(|left| left.as_secs()));
        assert_eq!(live[0].1.comment.is_some(), left.is_some());
        assert!(!firewall.sync_grants().unwrap(), "the kernel tells its end");
    }
    // A deadline moves by a second, later and back.
    let base = grant(4460, Some(Duration::from_secs(600)));
    for seconds in [0, 1, 0] {
        let mut moved = base.clone();
        let end = moved.end.as_mut().unwrap();
        end.at_ms += seconds * 1000;
        end.left += Duration::from_secs(seconds.unsigned_abs());
        firewall.grants = vec![moved];
        assert!(firewall.sync_grants().unwrap());
        let live = firewall.netfilter.read(&firewall.table).unwrap().elements;
        let left = live[0].1.expires_ms.unwrap();
        assert_eq!(left.div_ceil(1000), 600 + seconds.unsigned_abs());
    }
    firewall.grants = Vec::new();
    assert!(firewall.sync_grants().unwrap() && !reaches(&lab.peer, (OWN, 4460)));
}

/// A connection whose server sends without a pause, as a transfer does.
struct Stream {
    client: TcpStream,
    _server: std::thread::JoinHandle<()>,
}

impl Stream {
    fn open(client: &Namespace, to: impl Into<SocketAddr>, listener: TcpListener) -> Self {
        let to = to.into();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            while stream.write_all(&[7; 1024]).is_ok() {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let client = client.enter(|| TcpStream::connect_timeout(&to, Duration::from_secs(1)));
        let client = client.unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(700)))
            .unwrap();
        let mut stream = Self {
            client,
            _server: server,
        };
        assert!(stream.runs());
        stream
    }

    /// Whether bytes still arrive, once those on their way are read.
    fn runs(&mut self) -> bool {
        let until = Instant::now() + Duration::from_millis(400);
        let mut buf = vec![0; 1 << 16];
        while Instant::now() < until {
            if self.client.read(&mut buf).is_err() {
                return false;
            }
        }
        self.client.read(&mut buf).is_ok()
    }
}

impl Stream {
    /// Whether nothing arrives any more. What was on its way or waits to be read says nothing about that.
    fn ended(&mut self) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        let mut buf = vec![0; 1 << 16];
        while Instant::now() < until {
            if self.client.read(&mut buf).is_err() {
                return true;
            }
        }
        false
    }
}

#[test]
#[ignore = "requires root, ip and nft, and makes disposable network namespaces"]
fn revoked_connection_is_deleted_on_host_and_docker_paths() {
    let lab = lab();
    let mut firewall = firewall(HostPolicy::enforce());
    let allow = |id, port: &str| rules::FirewallRule {
        id,
        action: rules::Verdict::Allow,
        port: port.into(),
        protocol: rules::Transport::Tcp,
        source: "192.0.2.2".into(),
    };
    firewall.rules = vec![allow(1, "15432"), allow(2, "8000"), allow(3, "8000:8001")];
    firewall.grants = vec![grant(4460, None), grant(4461, None)];
    assert!(firewall.sync().unwrap());
    let here = |port| TcpListener::bind(("0.0.0.0", port)).unwrap();
    let published = lab
        .container
        .enter(|| TcpListener::bind("172.17.0.2:5432").unwrap());
    let own = [192, 0, 2, 1];
    let mut granted = Stream::open(&lab.peer, (OWN, 4460), here(4460));
    let mut other = Stream::open(&lab.peer, (OWN, 4461), here(4461));
    let mut docker = Stream::open(&lab.outside, (own, 15432), published);
    let mut twice = Stream::open(&lab.outside, (own, 8000), here(8000));
    // The node's own connection to its Hub, on the interface where nothing is open any more.
    let hub = lab.peer.enter(|| TcpListener::bind((PEER, 4222)).unwrap());
    let (sender, receiver) = mpsc::channel();
    let answered = std::thread::spawn(move || sender.send(hub.accept().unwrap().0));
    let mut to_hub = TcpStream::connect((PEER, 4222)).unwrap();
    answered.join().unwrap().unwrap();
    let mut at_hub = receiver.recv().unwrap();

    let end = |before: &Live, firewall: &Firewall<NodeNetfilter>| {
        let now = NodeNetfilter.read(&firewall.table).unwrap();
        let flows = NodeNetfilter.flows().unwrap();
        let mut paths = NodeNetfilter.paths().unwrap();
        let host = &firewall.policy;
        let ended = refused(flows, host, Some(before), &now, &mut *paths).unwrap();
        NodeNetfilter.end(&ended).unwrap();
        // They are gone by now, which is no failure.
        NodeNetfilter.end(&ended).unwrap();
        ended
            .iter()
            .map(|flow| flow.addressed.port())
            .collect::<Vec<_>>()
    };
    let before = NodeNetfilter.read(&firewall.table).unwrap();
    firewall.grants = vec![grant(4461, None)];
    assert!(firewall.sync_grants().unwrap());
    assert!(granted.runs(), "a table alone ends no connection");
    assert_eq!(end(&before, &firewall), [4460]);
    assert!(granted.ended(), "granted");
    assert!(other.runs(), "other");
    assert!(docker.runs(), "docker");
    assert!(twice.runs(), "twice");

    let before = NodeNetfilter.read(&firewall.table).unwrap();
    firewall.rules.retain(|rule| rule.id == 3);
    assert!(firewall.sync().unwrap());
    assert_eq!(end(&before, &firewall), [15432]);
    assert!(docker.ended());
    // Another rule still admits this one.
    assert!(twice.runs() && other.runs());
    to_hub.write_all(b"ping").unwrap();
    at_hub.read_exact(&mut [0; 4]).unwrap();
    at_hub.write_all(b"pong").unwrap();
    to_hub.read_exact(&mut [0; 4]).unwrap();
}
