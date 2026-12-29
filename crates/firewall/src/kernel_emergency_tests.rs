//! The emergency opening in a real kernel, inside a network namespace of its own: a `peer` behind `wg0`, a machine
//! `outside` behind `eth9` and a `container` behind `docker0` whose port 5432 Docker publishes as 15432.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use super::observe_tests::{Namespace, run};
use super::*;
use crate::policy::{self, emergency::Opening};
use crate::rules;
use crate::store::Firewall;

#[test]
#[ignore = "requires root, ip and nft, and makes disposable network namespaces"]
fn the_kernel_closes_an_emergency_opening_with_no_agent_running() {
    // SAFETY: unshare takes only flags and changes the calling test thread's namespace.
    let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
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
    let _published = container.enter(|| TcpListener::bind("172.17.0.2:5432").unwrap());
    let _listeners = [22, 2222, 7001].map(|port| TcpListener::bind(("0.0.0.0", port)).unwrap());

    // An operator denies everything the opening admits, and the policy knows only port 22 for SSH.
    let deny = |id, port: &str| rules::FirewallRule {
        id,
        action: rules::Verdict::Deny,
        port: port.into(),
        protocol: rules::Transport::Tcp,
        source: "any".into(),
    };
    let mut policy = policy::HostPolicy::enforce();
    policy.wireguard_interface = Some("wg0".into());
    let mut firewall = Firewall {
        netfilter: NodeNetfilter,
        table: "test_firewall".into(),
        rules: vec![deny(1, "2222"), deny(2, "7001"), deny(3, "15432")],
        policy,
        emergency: None,
        grants: Ok(Vec::new()),
    };
    assert!(firewall.sync().unwrap());

    let reaches = |from: &Namespace, host: [u8; 4], port| {
        let to = SocketAddr::from((host, port));
        from.enter(|| TcpStream::connect_timeout(&to, Duration::from_millis(300)).is_ok())
    };
    let from_peer = || [7001, 15432].map(|port| reaches(&peer, [10, 44, 0, 1], port));
    let from_outside = || [2222, 7001, 15432].map(|port| reaches(&outside, [192, 0, 2, 1], port));
    assert_eq!(
        (from_peer(), from_outside()),
        ([false; 2], [false; 3]),
        "closed"
    );

    let opening = |left| Opening {
        ssh_ports: vec![22, 2222],
        interface: Some("wg0".into()),
        left,
    };
    let limit = Duration::from_secs(4);
    let opened = Instant::now();
    firewall.emergency = Some(opening(limit));
    firewall.reload().unwrap();
    assert_eq!(
        (from_peer(), from_outside()),
        ([true; 2], [true, false, false]),
        "open"
    );
    // The table is the confirmed one throughout, and a changed one takes along what is left.
    firewall.emergency = None;
    assert!(!firewall.sync().unwrap());
    firewall.rules.push(deny(4, "9000"));
    let left = limit.saturating_sub(opened.elapsed());
    firewall.emergency = Some(opening(left));
    assert!(firewall.sync().unwrap());
    let live = firewall.netfilter.read(&firewall.table).unwrap().elements;
    assert_eq!(live.len(), 3);
    let left = u64::try_from(left.as_millis()).unwrap();
    assert!(
        live.iter()
            .all(|(_, element)| element.expires_ms.is_some_and(|ms| ms > 0 && ms <= left)),
        "{live:?}"
    );
    assert!(firewall.observe().unwrap().emergency);

    // An operator reads the interface by its name.
    let listed = || {
        let nft = std::process::Command::new("nft")
            .args(["list", "table", "inet", "test_firewall"])
            .output()
            .unwrap();
        String::from_utf8(nft.stdout).unwrap()
    };
    assert!(
        listed().contains("elements = { \"wg0\" timeout"),
        "{}",
        listed()
    );

    // Nothing runs from here on. The kernel alone closes it.
    std::thread::sleep((limit + Duration::from_millis(200)).saturating_sub(opened.elapsed()));
    assert_eq!(
        (from_peer(), from_outside()),
        ([false; 2], [false; 3]),
        "closed again"
    );
    let observed = firewall.observe().unwrap();
    assert!(observed.in_sync && !observed.emergency, "{observed:?}");
    let listed = listed();
    assert!(listed.contains("tcp dport @emergency_ssh"), "{listed}");
    assert!(listed.contains("iifname @emergency_wireguard"), "{listed}");
}
