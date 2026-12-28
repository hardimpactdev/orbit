use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use orbit_firewall::nft::Ruleset;
use orbit_firewall::ufw_shim::ClusterLanSync;
use orbit_proto::firewall::ClusterLanProtocol;

use super::super::tests::{TestKernel, lan, only, rule, settings, snapshot, test_ports};
use super::super::*;
use super::Hub;
use crate::test_nats::Nats;

fn no_answer(_: Applied) -> Result<(), String> {
    Err("no answer".into())
}

/// A default-drop node that holds revision 1 with one deny, and the `kernel` it runs on.
fn enforced<'a>(
    kernel: &'a TestKernel,
    roles: &'a roles::Settings,
) -> HostFirewall<'a, &'a TestKernel> {
    fs::create_dir_all(roles.role_marks()).unwrap();
    let host = kernel.host(roles);
    host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
    let first = snapshot(1, vec![deny(1, "5432")], Vec::new());
    let (mode, held) = host.configured().unwrap();
    host.hold(&host.rendered(held.with(&first).unwrap(), mode))
        .unwrap();
    host
}

fn deny(id: u64, port: &str) -> FirewallRule {
    rule(id, orbit_proto::firewall::Verdict::Deny, port)
}

fn mark(roles: &roles::Settings, role: &str) -> PathBuf {
    let mark = Path::new(&roles.role_marks()).join(role);
    fs::write(&mark, "installed").unwrap();
    mark
}

fn standing(host: &HostFirewall<'_, &TestKernel>) -> Option<Unconfirmed> {
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    state.unconfirmed
}

fn opens(table: &Ruleset, comment: &str) -> bool {
    table.rules.iter().any(|rule| rule.comment == comment)
}

#[test]
fn a_changed_table_is_kept_only_once_the_hub_confirmed_the_loaded_one() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let next = snapshot(2, vec![deny(2, "25")], Vec::new());
    for confirms in [true, false] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let kernel = TestKernel::confirmed_by(move |applied| {
            seen.lock().unwrap().push(applied);
            if confirms { Ok(()) } else { no_answer(applied) }
        });
        let host = enforced(&kernel, &roles);
        let (before, held) = (kernel.ruleset(), host.held().unwrap());
        let answer = host.apply_snapshot(&only(next.clone()));
        assert_eq!(*asked.lock().unwrap(), [next.applied()]);
        if confirms {
            assert_eq!(answer.unwrap()["revision"], 2);
            assert_ne!(kernel.ruleset(), before);
            assert_eq!(kernel.applied(&roles), Some(next.applied()));
            // The whole policy is saved with the rules, the revision and the digest it was confirmed with.
            let saved: Value =
                serde_json::from_slice(&fs::read(host.stored_path()).unwrap()).unwrap();
            assert_eq!(saved["revision"], 2);
            assert_eq!(saved["rules"][0]["port"], "25");
            assert_eq!(
                saved["rendered"]["digest"],
                next.applied().digest.to_string()
            );
            assert_eq!(saved["rendered"]["policy"]["ssh_ports"], json!([22]));
        } else {
            assert_eq!(answer.unwrap_err().code(), "firewall.unconfirmed");
            assert_eq!((kernel.ruleset(), host.held().unwrap()), (before, held));
        }
        fs::remove_dir_all(dir.path().join("firewall")).unwrap();
        fs::remove_file(dir.path().join("firewall.json")).unwrap();
    }
}

#[test]
fn a_table_equal_to_the_confirmed_one_needs_no_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| panic!("nothing changed"));
    let host = enforced(&kernel, &roles);
    // A higher number for the same content, as the Hub gives out after a refused change.
    let again = snapshot(5, vec![deny(1, "5432")], Vec::new());
    host.apply_snapshot(&only(again.clone())).unwrap();
    assert_eq!(kernel.applied(&roles), Some(again.applied()));
    host.configure(&Sent::Nothing, || Some(PolicyMode::Enforce))
        .unwrap();
    // A table that someone else changed or took away is the confirmed one again, with no Hub.
    let before = kernel.ruleset();
    kernel.reboot();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(kernel.ruleset(), before);
}

#[test]
fn failed_role_removal_and_changed_ssh_port_stay_reverted_after_a_reboot() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    fs::create_dir_all(roles.role_marks()).unwrap();
    let role = mark(&roles, "ingress");
    let kernel = TestKernel::confirmed_by(no_answer);
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    assert!(opens(&before, "floor:role-https"));

    // The role is gone and sshd listens elsewhere before the firewall follows.
    fs::remove_file(role).unwrap();
    fs::create_dir_all(&host.etc_ssh).unwrap();
    fs::write(host.etc_ssh.join("sshd_config"), "Port 2222\n").unwrap();
    let error = host.configure(&Sent::Nothing, || None).unwrap_err();
    assert!(error.starts_with("firewall.unconfirmed: "), "{error}");
    assert_eq!(kernel.ruleset(), before);

    for _ in 0..2 {
        kernel.reboot();
        host.restore(|| panic!("the mode is known")).unwrap();
        assert_eq!(kernel.ruleset(), before);
        host.repair(|| Some(PolicyMode::Enforce)).unwrap_err();
        assert_eq!(kernel.ruleset(), before);
        assert_eq!(standing(&host), Some(Unconfirmed::Reverted));
    }
}

#[test]
fn restart_while_pending_loads_the_confirmed_policy() {
    for next_start in ["restart", "reboot", "observer"] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        // The agent dies while it waits: nothing after the question runs.
        let kernel = TestKernel::confirmed_by(|_| panic!("the agent is killed"));
        let host = enforced(&kernel, &roles);
        let before = kernel.ruleset();
        let next = snapshot(2, vec![deny(2, "25")], Vec::new());
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.apply_snapshot(&only(next.clone()))
        }));
        assert!(killed.is_err());
        assert_ne!(kernel.ruleset(), before, "the candidate is still loaded");
        assert_eq!(standing(&host), Some(Unconfirmed::Waiting));
        match next_start {
            // A change that failed without a restart is put back by the agent's own upkeep.
            "observer" => host.repair(|| Some(PolicyMode::Enforce)).unwrap(),
            start => {
                if start == "reboot" {
                    kernel.reboot();
                }
                host.restore(|| panic!("the mode is known")).unwrap();
            }
        }
        assert_eq!(kernel.ruleset(), before);
        assert_eq!(standing(&host), None);
        assert_eq!(kernel.applied(&roles).unwrap().revision, 1);
    }
}

#[test]
fn a_candidate_is_recorded_before_the_kernel_changes() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| panic!("it was never loaded"));
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    // Without the record the kernel stays as it is.
    let candidates = dir.path().join("firewall/candidates.json");
    fs::create_dir(&candidates).unwrap();
    let next = only(snapshot(2, vec![deny(2, "25")], Vec::new()));
    let error = host.apply_snapshot(&next).unwrap_err();
    assert_eq!(error.code(), "firewall.store_failed");
    assert_eq!(kernel.ruleset(), before);
}

/// What the node keeps in `ufw`, by the state folder of the test that asks.
static UFW: Mutex<BTreeMap<String, Vec<ClusterLanAllow>>> = Mutex::new(BTreeMap::new());

#[test]
fn a_revert_and_a_restart_on_a_shared_host_restore_the_cluster_lan_rules_in_ufw() {
    fn sync(prefix: &str, allows: &[ClusterLanAllow]) -> Result<ClusterLanSync, String> {
        let before = UFW
            .lock()
            .unwrap()
            .insert(prefix.to_owned(), allows.to_vec());
        Ok(ClusterLanSync {
            changed: before.as_deref() != Some(allows),
            diagnostics: Vec::new(),
        })
    }
    for killed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = format!("lan-{killed}");
        let in_ufw = || UFW.lock().unwrap()[&roles.prefix].clone();
        let (former, newer) = (
            vec![lan(40, ClusterLanProtocol::Udp, 51820)],
            vec![lan(41, ClusterLanProtocol::Udp, 51820)],
        );
        let (answers, waiting) = (Arc::new(AtomicUsize::new(0)), newer.clone());
        let count = Arc::clone(&answers);
        let prefix = roles.prefix.clone();
        let kernel = TestKernel::confirmed_by(move |applied| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(());
            }
            assert_eq!(UFW.lock().unwrap()[&prefix], waiting);
            assert!(!killed, "the agent is killed");
            no_answer(applied)
        });
        let mut host = kernel.host(&roles);
        host.sync_ufw_cluster_lan = sync;
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        host.apply_snapshot(&only(snapshot(1, Vec::new(), former.clone())))
            .unwrap();
        let before = kernel.ruleset();
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.apply_snapshot(&only(snapshot(2, Vec::new(), newer)))
        }));
        if killed {
            assert!(ended.is_err());
            host.restore(|| panic!("the mode is known")).unwrap();
        } else {
            assert_eq!(ended.unwrap().unwrap_err().code(), "firewall.unconfirmed");
        }
        assert_eq!(answers.load(Ordering::SeqCst), 2);
        assert_eq!((kernel.ruleset(), in_ufw()), (before, former));
    }
}

/// A new `WireGuard` listener inside `vpn.converge`, whose order also carries another rule.
#[test]
fn an_unrelated_change_in_the_same_snapshot_still_needs_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    TestKernel::install_vpn(&roles);
    let kernel = TestKernel::confirmed_by(no_answer);
    let host = enforced(&kernel, &roles);
    let listens = |port: u16| {
        let text = orbit_firewall::format::ruleset(&kernel.ruleset());
        text.contains(&format!("udp dport {port} counter accept"))
    };
    assert!(listens(51821));
    let ports = TransportPorts {
        nats: NonZeroU16::new(4299).unwrap(),
        wireguard: NonZeroU16::new(51900),
        ..test_ports()
    };
    let sent = Sent::Snapshot(Box::new(Snapshot::new(
        2,
        vec![deny(1, "5432"), deny(2, "25")],
        ports,
        Vec::new(),
    )));
    // The node's roles changed too, and are no part of the step either.
    mark(&roles, "ingress");
    host.moving(&sent, |open| {
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51900\n").unwrap();
        open()?;
        assert!(listens(51900), "the step has its listener at once");
        Ok(())
    })
    .unwrap();
    let after = kernel.ruleset();
    assert!(!listens(51821));
    assert!(!opens(&after, "orbit:rule-2") && !opens(&after, "floor:role-https"));
    assert_eq!(kernel.applied(&roles).unwrap().revision, 1);
    assert!(
        host.configure(&sent, || None)
            .unwrap_err()
            .starts_with("firewall.unconfirmed")
    );
    // The listener is confirmed and survives both the revert and a reboot.
    assert_eq!(kernel.ruleset(), after);
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!(kernel.ruleset(), after);
}

#[test]
fn a_transport_step_that_fails_brings_the_confirmed_listener_back() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    TestKernel::install_vpn(&roles);
    let kernel = TestKernel::confirmed_by(|_| panic!("a step asks nobody"));
    let host = enforced(&kernel, &roles);
    let before = (kernel.ruleset(), host.held().unwrap());
    let failed = host.moving(&Sent::Nothing, |open| -> Result<(), String> {
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51900\n").unwrap();
        open()?;
        assert_ne!(kernel.ruleset(), before.0);
        Err("vpn.hub_peer_missing".into())
    });
    assert_eq!(failed.unwrap_err(), "vpn.hub_peer_missing");
    assert_eq!((kernel.ruleset(), host.held().unwrap()), before);
}

#[test]
fn an_observer_tick_while_pending_reports_state_and_does_not_replace_the_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let (ask, asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    let answers = Mutex::new(answers);
    let kernel = TestKernel::confirmed_by(move |_| {
        ask.send(()).unwrap();
        answers.lock().unwrap().recv().unwrap()
    });
    let host = enforced(&kernel, &roles);
    let next = snapshot(2, vec![deny(2, "25")], Vec::new());
    std::thread::scope(|scope| {
        let change = scope.spawn(|| kernel.host(&roles).apply_snapshot(&only(next.clone())));
        asked.recv().unwrap();
        let candidate = kernel.ruleset();
        assert!(opens(&candidate, "orbit:rule-2"));

        // The answer comes only afterwards, so neither of these waits for it.
        let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
        assert_eq!(state.unconfirmed, Some(Unconfirmed::Waiting));
        assert_eq!(state.applied.unwrap().revision, 1, "the confirmed one");
        assert_eq!(host.list().unwrap().rules[0].id, 1);
        assert!(state.repairs_itself());
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(kernel.ruleset(), candidate);

        answer.send(Ok(())).unwrap();
        change.join().unwrap().unwrap();
    });
    assert_eq!(standing(&host), None);
    assert_eq!(kernel.applied(&roles), Some(next.applied()));
}

#[test]
fn a_grant_requested_while_pending_is_applied_after_it() {
    for confirms in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let (ask, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let answers = Mutex::new(answers);
        let kernel = TestKernel::confirmed_by(move |applied| {
            ask.send(()).unwrap();
            answers.lock().unwrap().recv().unwrap();
            if confirms { Ok(()) } else { no_answer(applied) }
        });
        let host = enforced(&kernel, &roles);
        let next = only(snapshot(2, vec![deny(2, "25")], Vec::new()));
        let peer = LanPeerPort {
            source: "192.168.6.11".parse().unwrap(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        std::thread::scope(|scope| {
            let change = scope.spawn(|| kernel.host(&roles).apply_snapshot(&next));
            asked.recv().unwrap();
            let busy = host.turn(Duration::ZERO).unwrap_err();
            assert!(busy.starts_with("firewall.busy"), "{busy}");
            let (start, started) = mpsc::channel();
            let grant = scope.spawn({
                let (kernel, roles) = (&kernel, &roles);
                move || {
                    start.send(()).unwrap();
                    kernel.set_lan_peer(roles, "bulk:1:a", Some(peer))
                }
            });
            started.recv().unwrap();
            assert!(!opens(&kernel.ruleset(), "floor:lan-peer"));
            assert!(!host.lan_peers_path().exists());
            answer.send(()).unwrap();
            assert_eq!(change.join().unwrap().is_ok(), confirms);
            assert_eq!(grant.join().unwrap().unwrap(), Some(peer));
        });
        let table = kernel.ruleset();
        assert!(opens(&table, "floor:lan-peer"));
        assert_eq!(opens(&table, "orbit:rule-2"), confirms);
        assert_eq!(opens(&table, "orbit:rule-1"), !confirms);
    }
}

#[test]
fn a_rejected_local_candidate_is_not_retried_in_a_loop() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let reachable = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicUsize::new(0));
    let (hub, count) = (Arc::clone(&reachable), Arc::clone(&asked));
    let kernel = TestKernel::confirmed_by(move |applied| {
        count.fetch_add(1, Ordering::SeqCst);
        if hub.load(Ordering::SeqCst) {
            Ok(())
        } else {
            no_answer(applied)
        }
    });
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    let tries = || asked.load(Ordering::SeqCst);
    let tick = || {
        let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
        if state.repairs_itself() {
            let _ = host.repair(|| Some(PolicyMode::Enforce));
        }
    };
    tick();
    assert_eq!(tries(), 0);

    mark(&roles, "ingress");
    assert_eq!(standing(&host), Some(Unconfirmed::Untried));
    (0..5).for_each(|_| tick());
    assert_eq!(tries(), 1, "once");
    assert_eq!(kernel.ruleset(), before);
    assert_eq!(standing(&host), Some(Unconfirmed::Reverted));
    // It stays on record that the node wants something else, and a lost table is still repaired.
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    assert!(state.needs_reconcile() && !state.repairs_itself());
    kernel.reboot();
    tick();
    assert_eq!((kernel.ruleset(), tries()), (before.clone(), 1));
    // Work that only needs the confirmed table goes on with it.
    host.follow().unwrap();
    assert_eq!((kernel.ruleset(), tries()), (before, 1));

    // Another fact is another candidate.
    mark(&roles, "nats");
    (0..5).for_each(|_| tick());
    assert_eq!(tries(), 2);
    // A converge tries the rejected one again.
    reachable.store(true, Ordering::SeqCst);
    host.configure(&Sent::Nothing, || Some(PolicyMode::Enforce))
        .unwrap();
    assert_eq!(tries(), 3);
    assert_eq!(standing(&host), None);
    assert!(opens(&kernel.ruleset(), "floor:role-https"));
}

fn credentials(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("nats.nkey");
    let seed = nkeys::KeyPair::new_user().seed().unwrap();
    fs::write(&path, format!("{seed}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn hub(dir: &tempfile::TempDir, url: String) -> Hub {
    Hub {
        bootstrap: url,
        switch: crate::hub_switch::Store::in_state_dir(dir.path()),
        credentials: credentials(dir),
        node: "n1".into(),
        prefix: "orbit".into(),
    }
}

#[tokio::test(start_paused = true)]
async fn no_answer_restores_the_confirmed_policy() {
    // A broker that takes the connection and never speaks.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let hub = hub(&dir, format!("nats://{}", silent.local_addr().unwrap()));
    let next = snapshot(2, vec![deny(2, "25")], Vec::new());
    let started = tokio::time::Instant::now();
    let error = hub
        .confirmed(next.applied(), super::LIMIT)
        .await
        .unwrap_err();
    assert_eq!(started.elapsed(), Duration::from_secs(20));

    let kernel = TestKernel::confirmed_by(move |_| Err(format!("{error:#}")));
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    let error = host.apply_snapshot(&only(next)).unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed");
    assert!(
        error.to_string().contains("within 20 seconds"),
        "it says how long it waited: {error}"
    );
    assert_eq!(kernel.ruleset(), before);
}

/// Forwards connections to a broker until it is told to take no new one. The open ones stay.
struct Way {
    url: String,
    takes: Arc<AtomicBool>,
}

fn path_to(broker: &str) -> Way {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let takes = Arc::new(AtomicBool::new(true));
    let (open, to) = (
        Arc::clone(&takes),
        broker.trim_start_matches("nats://").to_owned(),
    );
    std::thread::spawn(move || {
        for from in listener.incoming().flatten() {
            if !open.load(Ordering::SeqCst) {
                continue;
            }
            let to = TcpStream::connect(&to).unwrap();
            for (mut a, mut b) in [
                (from.try_clone().unwrap(), to.try_clone().unwrap()),
                (to, from),
            ] {
                std::thread::spawn(move || std::io::copy(&mut a, &mut b));
            }
        }
    });
    Way { url, takes }
}

/// Answers the confirmation requests of `node` with what `change` makes of the right answer.
async fn answers(
    client: &async_nats::Client,
    node: &str,
    change: impl Fn(Value) -> Value + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    use futures::StreamExt as _;
    let mut requests = client
        .subscribe(orbit_proto::firewall::confirm::subject("orbit", node))
        .await
        .unwrap();
    client.flush().await.unwrap();
    let (client, node) = (client.clone(), node.to_owned());
    tokio::spawn(async move {
        while let Some(message) = requests.next().await {
            let asked: super::Request = serde_json::from_slice(&message.payload).unwrap();
            let reply = change(serde_json::to_value(asked.confirm(&node)).unwrap());
            client
                .publish(message.reply.unwrap(), reply.to_string().into())
                .await
                .unwrap();
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_already_open_connection_does_not_confirm() {
    let broker = Nats::start().await;
    let path = path_to(&broker.url);
    let hub_side = async_nats::connect(&broker.url).await.unwrap();
    let _answers = answers(&hub_side, "n1", |reply| reply).await;

    let dir = tempfile::tempdir().unwrap();
    let hub = hub(&dir, path.url.clone());
    let open = crate::nats_options(&hub.credentials, "n1", "orbit-agent n1")
        .unwrap()
        .connect(&path.url)
        .await
        .unwrap();
    let applied = snapshot(1, Vec::new(), Vec::new()).applied();
    let limit = Duration::from_secs(2);
    // A new connection reaches the Hub, and is not named like the agent's own.
    tokio::task::block_in_place(|| hub.ask(applied, Duration::from_secs(10))).unwrap();

    path.takes.store(false, Ordering::SeqCst);
    let refused = tokio::task::block_in_place(|| hub.ask(applied, limit));
    assert!(refused.unwrap_err().contains("within 2 seconds"));
    // The agent's own connection asks the same question and is answered all the while.
    let request = super::Request::fresh(applied);
    let answer = open
        .request(
            orbit_proto::firewall::confirm::subject("orbit", "n1"),
            serde_json::to_vec(&request).unwrap().into(),
        )
        .await
        .unwrap();
    assert!(request.confirmed_by("n1", &answer.payload));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_answer_about_another_nonce_node_revision_or_digest_does_not_confirm() {
    let broker = Nats::start().await;
    let hub_side = async_nats::connect(&broker.url).await.unwrap();
    let applied = snapshot(1, Vec::new(), Vec::new()).applied();
    let wrong: [fn(Value) -> Value; 4] = [
        |mut reply| {
            reply["nonce"] = json!(uuid::Uuid::new_v4());
            reply
        },
        |mut reply| {
            reply["node"] = json!("n2");
            reply
        },
        |mut reply| {
            reply["applied"]["revision"] = json!(2);
            reply
        },
        |mut reply| {
            reply["applied"]["digest"] = json!("0".repeat(64));
            reply
        },
    ];
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(&dir, broker.url.clone());
    for change in wrong {
        let answering = answers(&hub_side, "n1", change).await;
        let refused = tokio::task::block_in_place(|| hub.ask(applied, Duration::from_secs(1)));
        assert!(
            refused.unwrap_err().contains("confirms another firewall"),
            "the last answer is the reason"
        );
        answering.abort();
        let _ = answering.await;
    }
}
