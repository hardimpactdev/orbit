//! Exercise the startup pass with a temporary agent state, scripted VMPal and real inventory bytes.

use tokio_util::sync::CancellationToken;

use super::fake::{FakeHost, FakeOrigin, ok};
use super::lifecycle::CmdOutput;
use super::route::fake::{CLAIM_ATTEMPTS, claim, routes_for};
use super::*;
use instance_inventory::Request;
use serde_json::json;

struct Mac {
    state: tempfile::TempDir,
    host: FakeHost,
    ports: Ports,
    links: Links,
    routes: Routes,
    cancel: CancellationToken,
}

impl Mac {
    fn new() -> Self {
        let state = tempfile::tempdir().unwrap();
        Self {
            ports: Ports::new(state.path()),
            links: Links::in_dir(state.path()),
            routes: routes_for(Ipv4Addr::LOCALHOST),
            state,
            host: FakeHost::with_template("mac-base"),
            cancel: CancellationToken::new(),
        }
    }

    fn task(&self, instance: u64) -> Reservation {
        self.host
            .vms
            .borrow_mut()
            .insert(names::clone_name(instance));
        // On macOS a wildcard bind elsewhere can take the port between the claim and the hold, as `open_claimed_guest`
        // describes. Only this setup repeats.
        let hold = |key: Key| {
            for _ in 0..CLAIM_ATTEMPTS {
                let socket = claim(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
                match self.routes.hold(key, socket.at) {
                    Ok(()) => return socket.at.port(),
                    Err(e) if e.starts_with("conn.listen_conflict") => {}
                    Err(e) => panic!("failed to hold {}: {e}", socket.at),
                }
            }
            panic!("no loopback port stayed free in {CLAIM_ATTEMPTS} attempts")
        };
        let reservation = Reservation {
            port: hold(Key::from(instance)),
            remote_control: Some(hold(Key::remote_control(instance))),
            listen: Ipv4Addr::LOCALHOST,
            environment: format!("env-{instance}"),
        };
        self.ports.reserve(instance, &reservation).unwrap();
        std::fs::create_dir_all(FakeOrigin::mirror_dir(self.state.path(), instance)).unwrap();
        std::fs::write(self.links.socket(instance), b"link").unwrap();
        reservation
    }

    fn resources(&self, instance: u64, expected: Option<&Reservation>) {
        assert_eq!(self.ports.reservation(instance).as_ref(), expected);
        assert_eq!(self.routes.at(instance), expected.map(Reservation::private));
        assert_eq!(
            self.routes.at(Key::remote_control(instance)),
            expected.and_then(Reservation::remote_control)
        );
        assert_eq!(self.links.socket(instance).exists(), expected.is_some());
        assert_eq!(
            FakeOrigin::mirror_dir(self.state.path(), instance).exists(),
            expected.is_some()
        );
    }

    fn sweep(&self) -> TaskSweep<'_> {
        TaskSweep {
            host: &self.host,
            cancel: &self.cancel,
            deadline: Instant::now() + Duration::from_secs(15),
            state_dir: self.state.path(),
            routes: &self.routes,
            links: &self.links,
        }
    }

    fn run(
        &self,
        reply: impl FnOnce(Request) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<u64>, String> {
        reconcile_task_orphans(exclusive(), &self.sweep(), "alt", "mac", |topic, bytes| {
            assert_eq!(topic, "alt.agent.mac.instance_inventory");
            assert!(try_exclusive().is_err());
            reply(serde_json::from_slice(&bytes).unwrap())
        })
    }

    fn calls(&self) -> Vec<String> {
        self.host
            .runs
            .take()
            .iter()
            .map(|command| command.args().join(" "))
            .collect()
    }
}

fn complete(request: Request, ids: Vec<u64>) -> Result<Vec<u8>, String> {
    Ok(serde_json::to_vec(&request.complete("mac", ids)).unwrap())
}

const DELETE: [&str; 3] = [
    "list --json",
    "list --json",
    "delete orbit-task-7 --permanently",
];

#[test]
fn startup_keeps_parked_running_unknown_and_unrelated_vms_and_resources() {
    let mac = Mac::new();
    mac.task(7);
    let known = mac.task(8);
    let running = mac.task(9);
    let unknown = mac.task(10);
    mac.ports.begin_teardown(7).unwrap();
    mac.host.answer(
        "list",
        ok(&json!({"vms":[
            {"name":"orbit-task-7","state":"stopped","id":uuid::Uuid::from_u128(7)},
            {"name":"orbit-task-8","state":"stopped","id":uuid::Uuid::from_u128(8)},
            {"name":"orbit-task-9","state":"running","id":uuid::Uuid::from_u128(9)},
            {"name":"orbit-task-10","id":uuid::Uuid::from_u128(10)},
            {"name":"orbit-task-007","state":"stopped","id":uuid::Uuid::from_u128(11)},
            {"name":"mac-base","state":"stopped","id":uuid::Uuid::from_u128(12)},
            {"name":"orbit-converge-work-a","state":"stopped","id":uuid::Uuid::from_u128(13)},
            {"name":"orbit-converge-verify-b","state":"stopped","id":uuid::Uuid::from_u128(14)},
            {"name":"personal","state":"stopped","id":uuid::Uuid::from_u128(15)}
        ]})
        .to_string()),
    );
    assert_eq!(mac.run(|r| complete(r, vec![8, 42])).unwrap(), [7]);
    assert_eq!(mac.calls(), DELETE);
    assert!(!mac.ports.tearing_down(7));
    mac.resources(7, None);
    for (instance, reservation) in [(8, known), (9, running), (10, unknown)] {
        mac.resources(instance, Some(&reservation));
        assert!(mac.host.has_vm(&names::clone_name(instance)));
    }
}

#[test]
fn startup_complete_empty_retries_failed_delete_and_converges() {
    let mac = Mac::new();
    let reservation = mac.task(7);
    *mac.host.delete_fails.borrow_mut() = true;
    assert!(mac.run(|r| complete(r, vec![])).is_err());
    assert_eq!(mac.calls(), DELETE);
    mac.resources(7, Some(&reservation));
    assert!(mac.host.has_vm("orbit-task-7"));
    *mac.host.delete_fails.borrow_mut() = false;
    assert_eq!(mac.run(|r| complete(r, vec![])).unwrap(), [7]);
    assert_eq!(mac.calls(), DELETE);
    mac.resources(7, None);
    assert!(mac.run(|r| complete(r, vec![])).unwrap().is_empty());
    assert_eq!(mac.calls(), ["list --json"]);
    assert!(mac.host.has_vm("mac-base"));
}

#[test]
fn startup_retries_only_confirmed_local_cleanup_after_a_fresh_read() {
    let mac = Mac::new();
    let reservation = mac.task(7);
    mac.ports.begin_teardown(8).unwrap();
    let mirror = FakeOrigin::mirror_dir(mac.state.path(), 7);
    std::fs::remove_dir(&mirror).unwrap();
    std::fs::write(&mirror, b"cannot remove as a directory").unwrap();
    assert!(mac.run(|r| complete(r, vec![])).is_err());
    assert_eq!(mac.calls(), DELETE);
    assert!(!mac.host.has_vm("orbit-task-7"));
    assert!(mac.ports.tearing_down(7));
    std::fs::remove_file(&mirror).unwrap();
    std::fs::create_dir(&mirror).unwrap();
    assert!(mac.run(|_| Err("offline".into())).is_err());
    assert!(mac.run(|r| complete(r, vec![7])).unwrap().is_empty());
    assert_eq!(mac.ports.reservation(7), Some(reservation));
    assert!(mirror.exists());
    assert!(mac.run(|r| complete(r, vec![])).unwrap().is_empty());
    assert_eq!(mac.calls(), ["list --json"; 3]);
    mac.resources(7, None);
    assert!(!mac.ports.tearing_down(7));
    assert!(mac.ports.tearing_down(8));
}

#[test]
fn startup_never_releases_a_new_reservation_on_a_cleanup_retry() {
    let mac = Mac::new();
    mac.ports.begin_teardown(7).unwrap();
    mac.ports.orphan_deleted(7).unwrap();
    let mut created = None;
    mac.run(|r| {
        let reply = complete(r, vec![]);
        created = Some(mac.task(7));
        reply
    })
    .unwrap();
    assert_eq!(mac.calls(), ["list --json"]);
    mac.resources(7, created.as_ref());
    assert!(mac.host.has_vm("orbit-task-7"));
}

#[test]
fn startup_requires_fresh_complete_evidence_and_honors_cancellation() {
    let mac = Mac::new();
    let reservation = mac.task(7);
    for reply in [
        Err("no responders".into()),
        Err("timeout".into()),
        Ok(b"garbage".to_vec()),
        Ok(br#"{"instances":[]}"#.to_vec()),
        complete(Request::fresh(), vec![]),
    ] {
        assert!(mac.run(|_| reply).is_err());
        assert_eq!(mac.calls(), ["list --json"]);
    }
    for (key, value) in [
        ("node", json!("other")),
        ("complete", json!(false)),
        ("count", json!(1)),
    ] {
        assert!(
            mac.run(|r| {
                let mut reply = serde_json::to_value(r.complete("mac", vec![])).unwrap();
                reply[key] = value;
                Ok(serde_json::to_vec(&reply).unwrap())
            })
            .is_err()
        );
        assert_eq!(mac.calls(), ["list --json"]);
    }
    let mut expired = mac.sweep();
    expired.deadline = Instant::now();
    assert!(
        reconcile_task_orphans(exclusive(), &expired, "alt", "mac", |_, _| panic!(
            "expired"
        ))
        .is_err()
    );
    assert!(mac.calls().is_empty());
    mac.host.answer("list", ok("garbage"));
    assert!(mac.run(|_| panic!("no snapshot")).is_err());
    assert_eq!(mac.calls(), ["list --json"]);
    assert!(
        mac.run(|r| {
            mac.cancel.cancel();
            complete(r, vec![])
        })
        .is_err()
    );
    assert_eq!(mac.calls(), ["list --json"]);
    assert!(mac.run(|_| panic!("already cancelled")).is_err());
    assert!(mac.calls().is_empty());
    mac.resources(7, Some(&reservation));
}

#[test]
fn startup_rechecks_identity_power_and_ownership_without_adding_new_candidates() {
    let mac = Mac::new();
    let reservation = mac.task(7);
    for (id, state) in [(17, "stopped"), (7, "running"), (7, "starting")] {
        assert!(
            mac.run(|r| {
                mac.host.answer(
                    "list",
                    ok(&json!({"vms":[
                        {"name":"orbit-task-7","state":state,"id":uuid::Uuid::from_u128(id)}
                    ]})
                    .to_string()),
                );
                complete(r, vec![])
            })
            .is_err()
        );
        assert_eq!(mac.calls(), ["list --json", "list --json"]);
    }
    for alias in ["orbit-task-7", "ORBIT-TASK-7", "unrelated"] {
        mac.host.answer(
            "list",
            ok(&json!({"vms":[
                {"name":"orbit-task-7","state":"stopped","id":uuid::Uuid::from_u128(7)},
                {"name":alias,"state":"running","id":uuid::Uuid::from_u128(7)}
            ]})
            .to_string()),
        );
        assert!(mac.run(|r| complete(r, vec![])).unwrap().is_empty());
        assert_eq!(mac.calls(), ["list --json"]);
    }
    mac.resources(7, Some(&reservation));
    mac.ports.release(7).unwrap();
    assert!(
        mac.run(|r| {
            mac.ports.reserve(7, &reservation).unwrap();
            complete(r, vec![])
        })
        .unwrap()
        .is_empty()
    );
    assert_eq!(mac.calls(), ["list --json"]);
    let mut later = None;
    assert_eq!(
        mac.run(|r| {
            let reply = complete(r, vec![]);
            later = Some(mac.task(8));
            reply
        })
        .unwrap(),
        [7]
    );
    assert_eq!(mac.calls(), DELETE);
    mac.resources(8, later.as_ref());
    assert!(mac.host.has_vm("orbit-task-8"));
}

#[test]
fn startup_excludes_concurrent_create_through_delete() {
    struct Shared(Mutex<FakeHost>);
    impl Host for Shared {
        fn conn_sha256(&self) -> Result<String, String> {
            self.0.lock().unwrap().conn_sha256()
        }
        fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
            assert!(try_exclusive().is_err(), "unguarded {command:?}");
            self.0.lock().unwrap().run(command)
        }
        fn copy_in(&self, name: &str, path: &str, bytes: &[u8]) -> Result<CmdOutput, String> {
            self.0.lock().unwrap().copy_in(name, path, bytes)
        }
    }
    let mac = Mac::new();
    mac.task(7);
    let host = Shared(Mutex::new(mac.host));
    let sweep = TaskSweep {
        host: &host,
        cancel: &mac.cancel,
        deadline: Instant::now() + Duration::from_secs(15),
        state_dir: mac.state.path(),
        routes: &mac.routes,
        links: &mac.links,
    };
    std::thread::scope(|scope| {
        let (attempt, started) = std::sync::mpsc::channel();
        let removed = reconcile_task_orphans(exclusive(), &sweep, "alt", "mac", |_, bytes| {
            let reply = complete(serde_json::from_slice(&bytes).unwrap(), vec![]);
            let shared = &host;
            scope.spawn(move || {
                assert!(try_exclusive().is_err());
                attempt.send(()).unwrap();
                let _guard = exclusive();
                create_guest(
                    shared,
                    &fake::services(&FakeOrigin::default()),
                    &json!({
                        "instance_id":8, "vm_template":{"name":"mac-base"},
                        "conn":{"port":41000,"title":"new"}
                    }),
                )
                .unwrap();
            });
            started.recv().unwrap();
            reply
        })
        .unwrap();
        assert_eq!(removed, [7]);
    });
    let host = host.0.into_inner().unwrap();
    assert_eq!(
        &host.words()[..5],
        ["list", "list", "delete", "list", "clone"]
    );
    assert!(host.has_vm("orbit-task-8"));
    assert!(!host.has_vm("orbit-task-7"));
}
