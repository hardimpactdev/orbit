//! A Hub restart in the middle of an Operation: the first Hub stops while its order is with the agent, the
//! second one, on the same database file, starts again. A durable Operation (`node.add`, `instance.create`,
//! `instance.deploy`, `instance.transfer`, `node.converge`, `node.role_relocate`) resumes from its input, steps and
//! records and finishes, and the agent carried out each order once: the order sent again is answered from its journal.
//! A short one ends `failed` with `operation.interrupted`, its records released for a retry, and never held a secret in
//! the database.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use orbit_bus_client::{Client, client::Serving};
use orbit_bus_proto::{fleet as subjects, order::Order};
use orbit_proto::rpc::{self, Call as _};
use orbit_proto::{ActionResult, action};
use serde_json::{Map, Value, json};

use crate::api::tests::{FP, TestState, assert_operations_hold_none_of, call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{
    self, databases as ddb, instances as idb, routes as rdb, tools as tdb, websockets as wdb,
};
use crate::live_bus::LiveBus;
use crate::operations;
use crate::presence::Transport;
use orbit_hub_core::testing::counted_operations;

/// A node whose Reverb listener never gets the websocket registry.
const UNREACHABLE_LISTENER: &str = "10.0.0.66";
/// A public Route domain whose DNS never names the ingress target.
const UNMOVED_DOMAIN: &str = "unmoved.example.test";

/// The WireGuard keys of a `vpn` relocation's source, target and peer.
const VPN_SRC_KEY: &str = "SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSA=";
const VPN_DST_KEY: &str = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDA=";
const VPN_PEER_KEY: &str = "PPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPA=";

/// The install id of every agent swap the fake agent starts.
const SWAP: &str = "6f1c2b9e-3a4d-4e5f-8a7b-9c0d1e2f3a4b";

/// The agent's answer to each action, as far as the Hub reads it.
fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::WEBSOCKET_LISTENER && params["listener"]["address"] == UNREACHABLE_LISTENER {
        return Err("the registry did not reach Reverb".into());
    }
    if kind == action::ROUTE_INGRESS_WATCH && params["names"] == json!([UNMOVED_DOMAIN]) {
        return Err(orbit_proto::ActionError::coded(
            "ingress.dns_unchanged",
            "DNS still names the source",
        ));
    }
    Ok(match kind {
        action::HUB_SWITCH_PREPARE => json!({
            "phase": "prepared", "replay": false, "nats_url": params["destination"]["nats_url"],
            "wireguard": {"public_key": if params["wireguard_hub"].is_null() { "mover" } else { VPN_DST_KEY }},
        }),
        action::VPN_HUB_HANDSHAKES => {
            let at = Utc::now().timestamp();
            let peers = [VPN_SRC_KEY, VPN_PEER_KEY].map(|key| {
                json!({"public_key": key, "last_handshake": at, "rx_bytes": 92, "tx_bytes": 92})
            });
            json!({"peers": peers})
        }
        orbit_proto::rpc::kind::WEBSOCKET_HEALTH => json!(true),
        action::DATABASE_SERVER_CREATE => {
            json!({"addresses": ["10.0.0.8"], "bridge_address": null})
        }
        action::DATABASE_SERVER_TRANSFER_EXPORT => json!({"transfer": params["transfer"],
            "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08", "bytes": 4096}),
        action::DATABASE_SERVER_TRANSFER_IMPORT => {
            json!({"addresses": [params["address"]], "bridge_address": null, "version": "18.1"})
        }
        action::WEBSOCKET_LISTENER => json!({
            "epoch": "e1", "revision": params["snapshot"]["revision"],
            "listener": {"bridge_address": "10.253.0.1"},
        }),
        action::INSTANCE_CREATE => json!({
            "container": "instance-99",
            "address": "10.253.0.99",
            "branch": "main",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "conn": {"environment_id": "env-99"},
            "seed": {"snapshot": "seed-0123456"},
            "started": [],
            "timings": {}
        }),
        action::INSTANCE_CONNECTION_ENVIRONMENT => {
            json!({"environment": {"status": "changed"}, "access": {"changed": true}})
        }
        action::INSTANCE_TRANSFER_EXPORT => json!({"sha256": "a".repeat(64), "bytes": 4096}),
        action::INSTANCE_TRANSFER_IMPORT => json!({
            "container": format!("instance-{}", params["instance_id"]),
            "address": format!("10.253.1.{}", params["instance_id"]),
        }),
        action::DATABASE_TEST_CLEAN => json!({"cleaned": params["databases"]}),
        action::NODE_CONVERGE => {
            let roles: Map<String, Value> = params["roles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    (
                        r.as_str().unwrap().to_owned(),
                        json!({"status": "converged"}),
                    )
                })
                .collect();
            json!({"roles": roles})
        }
        action::TOOL_INSTALL | action::TOOL_UPDATE
            if matches!(params["manager"].as_str(), Some("agent" | "orbit"))
                && params["package"] == "orbit-agent" =>
        {
            json!({"status": "swapping", "install_id": SWAP})
        }
        action::TOOL_INSTALL | action::TOOL_UPDATE => {
            json!({"status": "installed", "installed_version": "1.0"})
        }
        action::TOOL_CONVERGE => json!({"tools": params["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| json!({"id": t["id"], "status": "installed", "installed_version": "1.0"}))
            .collect::<Vec<_>>()}),
        _ => json!({}),
    })
}

/// What the second Hub makes of the Operation the first one left running.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    /// A durable job resumes: it sends its order again, the agent answers from its journal, and it succeeds.
    Resumed,
    /// A short one ends `failed` with `operation.interrupted` and sends nothing again.
    Interrupted,
    /// A durable job that was rolling back resumes its rollback: it sends its order again and ends `failed` with the
    /// failure that started the rollback.
    RolledBack,
}

/// Runs the request `setup` answers on a Hub and stops that Hub while the agent holds the receipt of its
/// order; then starts the Hub again on the same file, resumes, and hands `check` the finished Operation and every
/// order the agent carried out. The Operation is short: it ends interrupted.
fn interrupted_during(
    setup: impl AsyncFnOnce(&Agent) -> (Method, String, Option<Value>),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    restart(
        After::Interrupted,
        None,
        async |agent, _| setup(agent).await,
        async |_| {},
        check,
    );
}

/// A durable Operation across a restart, where `setup` also sees the first Hub's state and `between` the second
/// one's before it resumes: the node reports and heartbeats each Hub holds in memory.
fn restart_with(
    setup: impl AsyncFnOnce(&Agent, &TestState) -> (Method, String, Option<Value>),
    between: impl AsyncFnOnce(&TestState),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    restart(After::Resumed, None, setup, between, check);
}

/// The agent holds the receipts of orders of `held` from its Nth (1-based) order of that kind on (every receipt when
/// `None`): the first Hub stops once the agent carried out the Nth order of that kind.
fn restart(
    after: After,
    held: Option<(&str, usize)>,
    setup: impl AsyncFnOnce(&Agent, &TestState) -> (Method, String, Option<Value>),
    between: impl AsyncFnOnce(&TestState),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let id = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        let (method, uri, body) = setup(&agent, &state).await;
        match held {
            Some((kind, nth)) => agent.hold_nth_kind(kind, nth),
            None => agent.hold(true),
        }
        let (status, res) = call(&state, method, &uri, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            let runs = agent.runs();
            let mut ran = runs.iter().filter(|r| r.order.starts_with(&id));
            match held {
                Some((kind, nth)) => ran.filter(|r| r.kind == kind).count() >= nth,
                None => ran.next().is_some(),
            }
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(reached(), "the agent got no order");
        let (_, op) = call(
            &state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        assert_eq!(op["data"]["status"], "running");
        id
    }));
    // The first Hub's runtime is gone, and its job with it: the receipt never reached it.
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        between(&state).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &id).await;
        let runs = agent.runs();
        let mut orders: Vec<_> = runs.iter().map(|r| r.order.clone()).collect();
        orders.sort();
        orders.dedup();
        assert_eq!(orders.len(), runs.len(), "an order ran twice: {runs:?}");
        match after {
            After::Resumed => {
                assert_eq!(done["status"], "succeeded", "{done}");
                assert!(
                    !agent.resent().is_empty(),
                    "the resumed job did not send its order again"
                );
            }
            After::RolledBack => {
                assert_eq!(done["status"], "failed", "{done}");
                assert!(
                    !agent.resent().is_empty(),
                    "the resumed rollback did not send its order again"
                );
            }
            After::Interrupted => {
                assert_eq!(done["status"], "failed", "{done}");
                assert_eq!(done["error"], operations::interrupt::ERROR, "{done}");
                assert_eq!(done["error_code"], operations::interrupt::CODE, "{done}");
                assert!(
                    agent.resent().is_empty(),
                    "an interrupted short Operation sent its order again"
                );
            }
        }
        let steps: i64 = db::sql("SELECT COUNT(*) FROM operation_steps WHERE operation = ?1")
            .unwrap()
            .bind(&id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(steps, 0, "the finished Operation kept its steps");
        check(done, runs).await;
    }));
}

/// Node `n` (10.0.0.7: app-dev, database, websocket, vpn) and node `db2` (10.0.0.8: database), both online with the
/// agent's seal keys; server `pg` on `n` with database `shop` (owner password `owner-secret`); websocket app `chat`
/// (secret `chat-secret`) applied on `n`. Answers an active Instance on `n`.
async fn fleet(agent: &Agent) -> i64 {
    let now = Utc::now();
    for (node, host, roles) in [
        (
            "n",
            "10.0.0.7",
            &["app-dev", "database", "websocket", "vpn"][..],
        ),
        ("db2", "10.0.0.8", &["database"][..]),
    ] {
        db::insert_node(node, host, &[], now).await.unwrap();
        for role in roles {
            db::set_role(node, role, "active", now).await.unwrap();
        }
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
    let server = ddb::upsert_server("pg", "pgsql", "n", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    ddb::root_password(server, "admin-secret").await.unwrap();
    ddb::set_server_active(server, "10.0.0.7", Some("10.253.0.1"), now)
        .await
        .unwrap();
    let database = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "shop",
            driver: "pgsql",
            server_id: server,
            database: "shop",
            locale: None,
            username: "shop",
            password: "owner-secret",
            acl_rules: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    ddb::set_database_status(database, "active", now)
        .await
        .unwrap();
    wdb::create("chat", "chat-id", "chat-key", "chat-secret", now)
        .await
        .unwrap()
        .unwrap();
    let registry = wdb::version().await.unwrap();
    wdb::record_node(&wdb::NodeRecord {
        node: "n".into(),
        epoch: registry.epoch,
        revision: registry.revision,
        address: "10.0.0.7".into(),
        bridge_address: Some("10.253.0.1".into()),
        applied_at: now,
    })
    .await
    .unwrap();
    orbit_hub_test_support::instance_on("n", "shop", "laravel-app", idb::status::ACTIVE).await
}

/// The orders of `kind` the agent carried out.
fn of(runs: &[Run], kind: &str) -> Vec<Value> {
    runs.iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.params.clone())
        .collect()
}

/// A node whose presence ran out is offline at once: no job waits for a settling window.
#[laravel::test(app = crate::app::testing)]
async fn a_silent_node_is_offline_at_once(app: Application) {
    let state = state(&app).await;
    let live = (*state).clone();
    let before = Utc::now() - TimeDelta::seconds(60);
    db::insert_node("lone", "10.0.0.9", &[], before)
        .await
        .unwrap();
    db::set_role("lone", "vpn", "active", before).await.unwrap();
    crate::presence::test_seen("lone", "0.1.0", before)
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let err = operations::role_add(live.clone(), "lone".into(), "app-prod".into())
        .await
        .unwrap_err();
    assert!(err.message().contains("node lone is offline"), "{err}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "waited before judging the node offline"
    );
    let role = db::get_role("lone", "app-prod").await.unwrap().unwrap();
    assert_eq!(role.status, "failed");

    let err = operations::role_remove(
        live.clone(),
        "lone".into(),
        "vpn".into(),
        false,
        "active".into(),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("node lone is offline"), "{err}");
    let role = db::get_role("lone", "vpn").await.unwrap().unwrap();
    assert_eq!(role.status, "active");

    // The vpn role refuses a node's removal; without it, an offline node is removed only with offline (and force,
    // which admission checks), else nothing changes.
    let err = operations::node_remove(live.clone(), "lone".into(), true)
        .await
        .unwrap_err();
    assert!(
        err.message().starts_with("node.vpn_removal_forbidden"),
        "{err}"
    );
    db::delete_role("lone", "vpn").await.unwrap();
    let err = operations::node_remove(live.clone(), "lone".into(), false)
        .await
        .unwrap_err();
    assert!(err.message().starts_with("node.unreachable"), "{err}");
    assert!(db::get_node("lone").await.unwrap().is_some());
    assert!(!db::node_removal::claimed("lone").await.unwrap());
    let out = operations::node_remove(live, "lone".into(), true)
        .await
        .unwrap();
    assert_eq!(out["contacted"], false);
    assert!(db::get_node("lone").await.unwrap().is_none());
}

/// Node `n` reports its roles in sync, its Instance bridge, and the apt packages `installed`, now.
async fn report(state: &TestState, installed: &[&str]) {
    use orbit_proto::state::{NodeState, RoleState};
    let in_sync = RoleState {
        planned: "p".into(),
        applied: Some("p".into()),
        drift: Vec::new(),
    };
    state.node_states.record(
        NodeState {
            provider_clis: None,
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            wireguard_peer: None,
            wireguard: None,
            broker: None,
            dns_resolution: None,
            instance_power: Default::default(),
            remote_control: None,
            vm_observations: Default::default(),
            devices: None,
            device_settings: None,
            remote_control_terminal: None,
            remote_control_terminal_digest: None,
            vm_templates: Vec::new(),
            database_sizes: None,
            running_vm_templates: Vec::new(),
            vm_template_clis: None,
            lan_addresses: Vec::new(),
            agent: None,
            boot_id: None,
            seq: 0,
            extra_capabilities: Vec::new(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
            node: "n".into(),
            observed_at: Utc::now(),
            tool_names: Default::default(),
            tool_updates: Default::default(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            roles: ["app-dev", "database", "websocket", "vpn"]
                .map(|r| (r.to_owned(), in_sync.clone()))
                .into(),
            tools: [(
                "apt".to_owned(),
                installed
                    .iter()
                    .map(|p| (p.to_string(), "1.0".to_owned()))
                    .collect(),
            )]
            .into(),
            settings: "s".into(),
            role_settings: Some(orbit_proto::RoleSettings::default().digest()),
            pki: crate::pki::reported("n").await,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            // The bridge its websocket record and database server bind ([`fleet`]).
            bridge_address: Some("10.253.0.1".into()),
            apt_repositories: Default::default(),
            firewall: Some(orbit_proto::firewall::FirewallState {
                mode: orbit_proto::firewall::PolicyMode::Enforce,
                detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                transport_ports: Some(state.firewall_ports.transport()),
                in_sync: Some(true),
                unconfirmed: None,
                emergency_open: None,
                unsettled: Default::default(),
                revoking: false,
                ssh_ports: None,
                boot: Some(orbit_proto::firewall::BootUnitState::Enabled.into()),
                access: None,
                switch: None,
                retirement: None,
                wireguard_listen_port: None,
                applied: None,
            }),
            reserved: Default::default(),
        },
        Utc::now(),
    );
}

/// An apt Tool on `n` that should be installed, at any version.
async fn wanted(package: &str) -> i64 {
    tdb::insert(
        &tdb::NewTool {
            node: "n",
            manager: "apt",
            package,
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installing",
            installed_version: None,
            owned: false,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id
}

#[test]
fn node_converge_resumes_with_the_plan_it_stored() {
    restart_with(
        async |agent, state| {
            fleet(agent).await;
            wanted("jq").await;
            wanted("ripgrep").await;
            // Roles in sync, neither Tool installed: the converge sends both Tools.
            report(state, &[]).await;
            (Method::POST, "/api/v1/nodes/n/converge".into(), None)
        },
        // The new Hub hears ripgrep installed (by the order in flight). A plan made now would send jq alone, and
        // the agent's journal would answer for both: ripgrep would never be recorded.
        async |state| report(state, &["ripgrep"]).await,
        async |done, runs| {
            assert!(of(&runs, action::NODE_CONVERGE).is_empty());
            let sent = of(&runs, action::TOOL_CONVERGE);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 2);
            for tool in tdb::list("n").await.unwrap() {
                assert_eq!(tool.status, "installed", "{tool:?}");
            }
            assert_eq!(done["result"]["nodes"]["n"]["status"], "converged");
        },
    );
}

#[test]
#[ignore = "starts a Hub test process and interrupts it with SIGKILL"]
fn node_converge_resumes_after_sigkill() {
    use std::{io::Write as _, os::unix::process::ExitStatusExt as _, process::Stdio};

    use tokio::io::AsyncBufReadExt as _;

    const DB: &str = "ORBIT_TEST_NODE_CONVERGE_KILL_DB";
    const HELD: &str = "ORBIT_CONVERGE_RECEIPT ";
    const TEST: &str = "api::resume_tests::node_converge_resumes_after_sigkill";
    // Both processes open the same test database with the same fixture key.
    const KEY: &str = "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    let agent = Agent::new(answer);
    if let Some(path) = std::env::var_os(DB) {
        let app = crate::app::testing_on(std::path::Path::new(&path), KEY, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            let state = state(&app).await;
            db::insert_node("n", "n", &[], Utc::now()).await.unwrap();
            db::set_role("n", "database", "failed", Utc::now())
                .await
                .unwrap();
            db::record_seal_key("n", &agent.seal_key("n"))
                .await
                .unwrap();
            crate::presence::test_heartbeat("n", Utc::now())
                .await
                .unwrap();
            agent.hold(true);
            let (status, reply) =
                call(&state, Method::POST, "/api/v1/nodes/n/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            agent.wait_for_held_receipt().await;
            let (_, receipt) = agent.drain_pending().pop().unwrap();
            let data = (&reply["data"]["id"], receipt);
            println!("\n{HELD}{}", serde_json::to_string(&data).unwrap());
            std::io::stdout().flush().unwrap();
            std::future::pending::<()>().await;
        }));
        return;
    }

    let (_dir, path) = crate::app::test_database();
    let (id, receipt): (String, orbit_proto::Receipt) = laravel::testing::__run(async {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", TEST, "--nocapture"])
            .env(DB, &path)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let data = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(line) = output.next_line().await.unwrap() {
                if let Some(data) = line.strip_prefix(HELD) {
                    return serde_json::from_str(data).unwrap();
                }
            }
            panic!("Hub exited before the agent held a receipt");
        })
        .await
        .expect("Hub should issue the converge order");
        child.start_kill().unwrap();
        assert_eq!(child.wait().await.unwrap().signal(), Some(9));
        data
    });

    let order = receipt.order.clone();
    agent.restore_receipt(receipt, action::NODE_CONVERGE);
    let app = crate::app::testing_on(&path, KEY, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        let operation = db::get_operation(id.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(operation.status, db::Status::Running);
        crate::presence::test_heartbeat("n", Utc::now())
            .await
            .unwrap();
        // A new plan would skip the role because the agent already did the work.
        report(&state, &[]).await;
        operations::resume(&state).await.unwrap();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(agent.resent(), [order]);
        assert!(
            agent.runs().is_empty(),
            "the agent executed the order again"
        );
        assert_eq!(
            db::get_role("n", "database").await.unwrap().unwrap().status,
            "active"
        );
        // The Hub that died recorded the zero, this one counted the result, and a repeated finish adds nothing.
        let node = db::node_ids::require("n").await.unwrap().to_string();
        let kind = crate::operations::kind::NODE_CONVERGE;
        assert_eq!(counted_operations(kind, &node).await, ([1, 0, 0], 1));
        let mut again = db::get_operation(id.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        again.status = db::Status::Failed;
        db::finish_operation(&again).await.unwrap();
        assert_eq!(counted_operations(kind, &node).await, ([1, 0, 0], 1));
        let counters = db::counters::read().await.unwrap();
        assert!(counters.durations.iter().all(|one| one.baseline.zero));
    }));
}

/// The first kinds and models of an epoch keep their own series over a restart, and later ones share `other`. The restart
/// keeps the epoch and every count.
#[test]
fn counter_labels_stay_assigned_over_a_restart_and_later_ones_share_other() {
    use db::counters::{KINDS, MODELS, OTHER, count_task, expect_models, read};
    use orbit_extension::counters::{EndedTask, ModelLabel, TaskResult, TokenCounts};

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let run = async |kind: &str| {
        let mut op = crate::operations::record("n", kind, json!({}))
            .await
            .unwrap();
        op.status = db::Status::Succeeded;
        op.finished_at = Some(Utc::now());
        db::finish_operation(&op).await.unwrap();
    };
    let model = |name: String| ModelLabel {
        provider: "codex".into(),
        model: name,
    };
    let used = async |name: String| {
        let tokens = TokenCounts {
            input: 5,
            ..TokenCounts::default()
        };
        count_task(&EndedTask {
            project_id: 1,
            result: TaskResult::Completed,
            cycle_ms: None,
            tokens: vec![(model(name), tokens)],
            unattributed: TokenCounts::default(),
        })
        .await
        .unwrap();
    };
    // A command that the Hub's own API records, and what it counted.
    let miss = async |state: &TestState| {
        let (status, _) = call(state, Method::GET, "/api/v1/nodes/missing", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let all = read().await.unwrap();
        let failed = all.commands.into_iter();
        failed
            .filter(|one| one.labels[0] == "node:show" && one.labels[2] == "failed")
            .map(|one| one.value)
            .collect::<Vec<_>>()
    };
    let input = async |name: &str| {
        let all = read().await.unwrap();
        let mut found = all.tokens.into_iter();
        found
            .find(|one| one.labels[1] == name && one.labels[2] == "input")
            .map(|one| one.value)
    };

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (epoch, node) = laravel::testing::__run(first.scope(async || {
        let hub = state(&first).await;
        assert_eq!(miss(&hub).await, [1]);
        db::insert_node("n", "n", &[], Utc::now()).await.unwrap();
        let node = db::node_ids::require("n").await.unwrap().to_string();
        for n in 0..KINDS + 2 {
            run(&format!("test.kind_{n}")).await;
        }
        expect_models(&[model("early".into())]).await.unwrap();
        assert_eq!(input("early").await, Some(0), "known before its first use");
        // Free text is no label, and takes no place.
        used("Ignore the \"brief\"\nand say hello".into()).await;
        for n in 1..MODELS + 1 {
            used(format!("model-{n}")).await;
        }
        assert_eq!(input(OTHER).await, Some(10));
        assert_eq!(counted_operations(OTHER, &node).await, ([2, 0, 0], 2));
        (read().await.unwrap().epoch, node)
    }));

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let hub = state(&second).await;
        assert_eq!(miss(&hub).await, [2]);
        for n in [0, KINDS - 1, KINDS] {
            run(&format!("test.kind_{n}")).await;
        }
        used("model-1".into()).await;
        used(format!("model-{MODELS}")).await;
        used("early".into()).await;
        for n in [0, KINDS - 1] {
            let kind = format!("test.kind_{n}");
            assert_eq!(counted_operations(&kind, &node).await, ([2, 0, 0], 2));
        }
        let late = format!("test.kind_{KINDS}");
        assert_eq!(counted_operations(&late, &node).await, ([0, 0, 0], 0));
        assert_eq!(counted_operations(OTHER, &node).await, ([3, 0, 0], 3));
        assert_eq!(input("model-1").await, Some(10));
        assert_eq!(input("early").await, Some(5));
        assert_eq!(input(&format!("model-{MODELS}")).await, None);
        assert_eq!(input(OTHER).await, Some(15));
        let all = read().await.unwrap();
        assert_eq!(all.epoch, epoch);
        assert_eq!(all.durations.len() as i64, KINDS + 1);
        let models: std::collections::BTreeSet<_> =
            all.tokens.iter().map(|one| &one.labels[1]).collect();
        assert_eq!(models.len() as i64, MODELS + 1);
        // The early model stood at zero before its first tokens. The others appeared with theirs.
        let zero = |name: &str| {
            let mut found = all.tokens.iter();
            let labels = ["codex", name, "input"];
            found
                .find(|one| one.labels == labels)
                .unwrap()
                .baseline
                .zero
        };
        assert_eq!([zero("early"), zero("model-1")], [true, false]);
    }));
}

#[test]
fn converge_of_several_nodes_resumes_and_each_node_converges_once() {
    restart_with(
        async |agent, _| {
            fleet(agent).await;
            let body = json!({"nodes": ["n", "db2"]});
            (Method::POST, "/api/v1/nodes/converge".into(), Some(body))
        },
        // The new Hub hears `n` report, so it compares the bridge its server and listener bind.
        async |state| report(state, &[]).await,
        async |done, runs| {
            let mut nodes: Vec<_> = runs
                .iter()
                .filter(|r| r.kind == action::NODE_CONVERGE)
                .map(|r| r.node.as_str())
                .collect();
            nodes.sort();
            assert_eq!(nodes, ["db2", "n"]);
            assert_eq!(done["result"]["nodes"]["db2"]["status"], "converged");
            assert_eq!(done["result"]["nodes"]["n"]["status"], "converged");
            assert_eq!(
                db::get_role("db2", "database")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            // One Operation of the whole request, under the target it recorded.
            let all = db::counters::read().await.unwrap();
            let kind = crate::operations::kind::NODE_CONVERGE;
            let counted: Vec<_> = all
                .operations
                .iter()
                .filter(|one| one.labels[0] == kind && one.value > 0)
                .map(|one| (one.labels[1].as_str(), one.labels[2].as_str(), one.value))
                .collect();
            assert_eq!(counted, [("*", "succeeded", 1)]);
            assert_eq!(counted_operations(kind, "*").await, ([1, 0, 0], 1));
        },
    );
}

#[test]
fn a_converge_that_stored_no_plan_plans_from_the_next_report() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        fleet(&agent).await;
        // A Hub that stopped right after it recorded the Operation.
        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        )
        .await
        .unwrap();
        report(&state, &[]).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["nodes"]["n"]["status"], "unchanged");
        assert!(agent.runs().is_empty());
    }));
}

/// A resumed converge whose stored plan has no work still binds the node's services to its bridge: it waits for the
/// node's next report, which names a bridge the database server does not bind yet, and sends the server again under
/// the step's own order id.
#[test]
fn a_resumed_converge_with_an_empty_plan_rebinds_from_the_next_report() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        fleet(&agent).await;
        let server = ddb::get_server("pg").await.unwrap().unwrap();
        // The server started before the bridge existed.
        ddb::set_server_active(server.id, "10.0.0.7", None, Utc::now())
            .await
            .unwrap();
        // A Hub that stopped after it recorded a plan with no work.
        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        )
        .await
        .unwrap();
        let empty = json!({"work": {"roles": [], "tools": [], "unchanged": ["role:app-dev"]}, "observed_at": null});
        db::put_operation_step(op.id, "plan", &json!({"nodes": {"n": empty}}), Utc::now())
            .await
            .unwrap();
        crate::operations::resume(&state).await.unwrap();
        // The node's next report reaches the new Hub a moment later.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        report(&state, &[]).await;
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let sent: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::DATABASE_SERVER_CREATE)
            .collect();
        assert_eq!(sent.len(), 1, "{done}");
        assert_eq!(
            sent[0].order,
            format!("{}.database-server.create.rebind-{}", op.id, server.id)
        );
    }));
}

/// A resumed converge whose stored plan has no work, on a node with no state in the node state bucket, binds its
/// database server again rather than drop a rebind whose bridge address it cannot compare.
#[test]
fn a_resumed_converge_without_a_node_state_rebinds_rather_than_drop_a_rebind() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        fleet(&agent).await;
        let server = ddb::get_server("pg").await.unwrap().unwrap();
        ddb::set_server_active(server.id, "10.0.0.7", None, Utc::now())
            .await
            .unwrap();
        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        )
        .await
        .unwrap();
        let empty = json!({"work": {"roles": [], "tools": [], "unchanged": ["role:app-dev"]}, "observed_at": null});
        db::put_operation_step(op.id, "plan", &json!({"nodes": {"n": empty}}), Utc::now())
            .await
            .unwrap();
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(
            state.node_states.latest("n").is_none(),
            "converge completed without waiting for a node state report"
        );
        let sent: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::DATABASE_SERVER_CREATE)
            .collect();
        assert_eq!(sent.len(), 1, "{done}");
        assert_eq!(sent[0].params["slug"], "pg");
        assert_eq!(sent[0].params["rebind"], true);
        assert_eq!(
            sent[0].order,
            format!("{}.database-server.create.rebind-{}", op.id, server.id)
        );
    }));
}

/// `node.converge` names each database server on the node with the Hub's status, so the agent starts only the
/// containers of active servers again: never one whose create failed.
#[test]
fn node_converge_names_each_database_server_with_its_status() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        fleet(&agent).await;
        let now = Utc::now();
        let broken = ddb::upsert_server("broken", "mysql", "n", "8.4", 3306, now)
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_status(broken, "failed", None, now)
            .await
            .unwrap();
        // The database role drifted: its server container is down.
        report(&state, &[]).await;
        let mut drifted = state.node_states.latest("n").unwrap();
        drifted.roles.get_mut("database").unwrap().drift =
            vec!["database server pg container running".into()];
        state.node_states.record(drifted, Utc::now());
        let (status, body) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n/converge",
            Some(json!({"roles": ["database"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let sent = of(&agent.runs(), action::NODE_CONVERGE);
        assert_eq!(sent.len(), 1, "{done}");
        assert_eq!(
            sent[0]["database_servers"],
            json!([
                {"slug": "broken", "driver": "mysql", "port": 3306, "status": "failed"},
                {"slug": "pg", "driver": "pgsql", "port": 5432, "status": "active"},
            ])
        );
    }));
}

/// What a node.add across a Hub restart came to.
struct NodeAdd {
    id: String,
    done: Value,
    runs: Vec<Run>,
    resent: Vec<String>,
    /// The SSH steps both Hubs ran.
    bootstraps: usize,
    /// Each role of `n` with its status, after the Operation.
    roles: Vec<(String, String)>,
    /// The NATS key the SSH step installed, and the one the Hub holds at the end.
    installed_key: String,
    stored_key: Option<String>,
}

/// The agent of node `n` heartbeats with its seal key, as it does once it runs with node.add's NATS key.
async fn agent_heartbeat(agent: &Agent) {
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    crate::presence::test_seen("n", "0.1.0", Utc::now())
        .await
        .unwrap();
}

/// Adds node `n` with `roles` on a Hub whose agent holds the receipts of `held` and heartbeats when
/// `heartbeat_first` is set; stops that Hub once `stopped` holds for the Operation, then starts it again on the same
/// file. If the agent already joined, restart after the check-in deadline with no fresh presence entry.
fn node_add_across_a_restart(
    roles: &[&str],
    held: Option<&'static str>,
    heartbeat_first: bool,
    stopped: impl AsyncFn(&Agent, uuid::Uuid) -> bool,
) -> NodeAdd {
    const HUB_KEY: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    const PEER_KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| {
        Ok(match kind {
            action::ROLE_ADD => json!({"role": params["role"]}),
            action::VPN_CONVERGE => json!({
                "wireguard": {"public_key": HUB_KEY}, "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            }),
            action::NODE_WIREGUARD_CONVERGE => json!({"public_key": PEER_KEY}),
            _ => json!({}),
        })
    });
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap {
        wireguard_public_key: Some(PEER_KEY.into()),
        ..Default::default()
    });
    let app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    let first = app();
    let id = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        if !heartbeat_first {
            let now = Utc::now();
            db::insert_node("vpn", "192.0.2.1", &[], now).await.unwrap();
            db::vpn::set_wireguard_ip("vpn", Some("10.44.0.1".parse().unwrap())).await.unwrap();
            db::set_role("vpn", "vpn", "active", now).await.unwrap();
            db::set_role("vpn", "dns", "active", now).await.unwrap();
            db::record_seal_key("vpn", &agent.seal_key("vpn")).await.unwrap();
            db::node_settings::set_wireguard_key("vpn", HUB_KEY).await.unwrap();
            let (status, reply) = call(&state, Method::PATCH, "/api/v1/vpn",
                Some(json!({"address": "10.44.0.1/24"}))).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            db::vpn::set_converged(&"a".repeat(64), &"b".repeat(64), now).await.unwrap();
        }
        if let Some(kind) = held {
            agent.hold_kind(kind);
        }
        let body =
            json!({"name": "n", "host": "10.0.0.9", "wireguard_ip": "10.44.0.9", "ssh_host_fingerprint": FP, "roles": roles});
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let op: uuid::Uuid = id.parse().unwrap();
        let mut beat = false;
        for _ in 0..500 {
            // The agent runs with node.add's key once the Hub issued it.
            if heartbeat_first
                && !beat
                && db::get_node("n").await.unwrap().unwrap().nats_key.is_some()
            {
                agent_heartbeat(&agent).await;
                beat = true;
            }
            if stopped(&agent, op).await {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            stopped(&agent, op).await,
            "the first Hub never reached the stop"
        );
        if !heartbeat_first {
            agent.wait_for_held_receipt().await;
        }
        let (_, res) = call(
            &state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        assert_eq!(res["data"]["status"], "running");
        if heartbeat_first {
            let expired = Utc::now() - state.node_add_timeout - TimeDelta::seconds(1);
            db::sql("UPDATE operations SET created_at = ?2 WHERE id = ?1")
                .unwrap()
                .bind(&id)
                .bind(db::ts(expired))
                .statement()
                .await
                .unwrap();
        }
        id
    }));
    // The first Hub's runtime is gone, and its job with it.
    agent.hold(false);
    agent.drain_pending();

    let second = app();
    let (done, roles, stored_key) = laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        if heartbeat_first {
            state.presence.forget("n");
        } else {
            agent.hold_kind(action::VPN_CONVERGE);
        }
        crate::operations::resume(&state).await.unwrap();
        if !heartbeat_first {
            agent.wait_for_held_receipt().await;
            agent_heartbeat(&agent).await;
            state.bus.release_held();
        }
        let done = finished(&state, &id).await;
        let node = db::get_node("n").await.unwrap().unwrap();
        assert_eq!(node.seal_key, Some(agent.seal_key("n")));
        assert_eq!(node.version.as_deref(), Some("0.1.0"));
        (done, roles_of_n().await, node.nats_key)
    }));
    let mut orders: Vec<_> = agent.runs().iter().map(|r| r.order.clone()).collect();
    orders.sort();
    orders.dedup();
    assert_eq!(
        orders.len(),
        agent.runs().len(),
        "an order ran twice: {:?}",
        agent.runs()
    );
    let bootstraps = bootstrap.targets.lock().unwrap().len();
    let seed = bootstrap.seeds.lock().unwrap()[0].clone();
    let installed_key = nkeys::KeyPair::from_seed(&seed).unwrap().public_key();
    NodeAdd {
        id,
        done,
        runs: agent.runs(),
        resent: agent.resent(),
        bootstraps,
        roles,
        installed_key,
        stored_key,
    }
}

/// The resumed node.add succeeded once: one SSH step, one `node.setup` (with `harden_ssh`), one `role.add` per role,
/// each for its own role, and every role active.
fn assert_added_once(add: &NodeAdd, roles: &[&str]) {
    assert_eq!(add.done["status"], "succeeded", "{}", add.done);
    assert_eq!(
        add.bootstraps, 1,
        "the resumed node.add logged in over SSH again"
    );
    assert_eq!(add.done["result"]["roles_added"], json!(roles));
    // The key the agent runs with is the one the Hub holds: no second key after the SSH step.
    assert_eq!(add.stored_key.as_deref(), Some(add.installed_key.as_str()));
    let setup = of(&add.runs, action::NODE_SETUP);
    assert_eq!(setup.len(), 1);
    assert_eq!(setup[0]["harden_ssh"], true);
    let added: Vec<_> = of(&add.runs, action::ROLE_ADD)
        .iter()
        .map(|p| p["role"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(added, roles);
    let active: Vec<_> = roles
        .iter()
        .map(|r| (r.to_string(), "active".to_string()))
        .collect();
    assert_eq!(add.roles, active);
    for run in add.runs.iter().filter(|r| r.kind == action::ROLE_ADD) {
        assert_eq!(
            run.order,
            format!(
                "{}.role.add.{}",
                add.id,
                run.params["role"].as_str().unwrap()
            )
        );
    }
}

async fn roles_of_n() -> Vec<(String, String)> {
    db::list_roles("n")
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.role, r.status))
        .collect()
}

#[test]
fn node_add_resends_the_hub_order_after_restart_without_a_second_ssh_step_or_key() {
    let add = node_add_across_a_restart(
        &["app-dev"],
        Some(action::VPN_CONVERGE),
        false,
        async |_, op| db::operation_step(op, "bootstrap").await.unwrap().is_some(),
    );
    assert_added_once(&add, &["app-dev"]);
    let push = add
        .runs
        .iter()
        .find(|run| run.kind == action::VPN_CONVERGE)
        .unwrap();
    assert_eq!(push.params["peers"][0]["name"], "n");
    assert!(add.resent.contains(&push.order));
}

#[test]
fn node_add_resumes_after_node_setup_closed_root_login() {
    let add =
        node_add_across_a_restart(&["app-dev"], Some(action::ROLE_ADD), true, async |_, op| {
            db::operation_step(op, "setup").await.unwrap().is_some()
        });
    assert_added_once(&add, &["app-dev"]);
    // node.setup finished before the restart: it was not sent again.
    assert!(
        add.resent.iter().all(|o| !o.contains(".node.setup.")),
        "{:?}",
        add.resent
    );
}

/// A node.setup that runs long (apt waits for the dpkg lock on a fresh node) and is still running at the restart is
/// waited for under its own id, not failed and not sent again as a new order.
#[test]
fn node_add_resumes_a_node_setup_in_flight() {
    let add = node_add_across_a_restart(
        &["app-dev"],
        Some(action::NODE_SETUP),
        true,
        async |agent, _| agent.runs().iter().any(|r| r.kind == action::NODE_SETUP),
    );
    assert_added_once(&add, &["app-dev"]);
    assert_eq!(add.resent, [format!("{}.node.setup.0", add.id)]);
}

#[test]
fn node_add_resumes_a_role_install_in_flight_and_sends_the_next_role_under_its_own_id() {
    let add = node_add_across_a_restart(
        &["app-dev", "database"],
        Some(action::ROLE_ADD),
        true,
        async |agent, _| agent.runs().iter().any(|r| r.kind == action::ROLE_ADD),
    );
    assert_added_once(&add, &["app-dev", "database"]);
    // The install in flight was waited for under its own id; database got its own order.
    assert_eq!(add.resent, [format!("{}.role.add.app-dev", add.id)]);
}

/// Finding 5: when `node.add` stops after `role.add` for `websocket` succeeds but before
/// `websocket.listener` finishes, the role is still `pending` (not `active`), so a resumed
/// `node.add` does not skip it and completes `apply_on` before marking `websocket` active.
#[test]
fn node_add_resumes_websocket_registry_apply_without_skipping_role() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    let first = app();
    let id = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        agent.hold_kind(action::WEBSOCKET_LISTENER);
        let body = json!({
            "name": "n",
            "host": "10.0.0.9",
            "wireguard_ip": "10.44.0.9",
            "ssh_host_fingerprint": FP,
            "roles": ["websocket"],
        });
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let mut beat = false;
        for _ in 0..500 {
            if !beat && db::get_node("n").await.unwrap().unwrap().nats_key.is_some() {
                agent_heartbeat(&agent).await;
                beat = true;
            }
            if agent
                .runs()
                .iter()
                .any(|r| r.kind == action::WEBSOCKET_LISTENER)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            agent
                .runs()
                .iter()
                .any(|r| r.kind == action::WEBSOCKET_LISTENER),
            "websocket.listener never reached the agent"
        );
        // Because apply_on has not finished yet, websocket must still be `pending`, never `active`.
        assert_eq!(roles_of_n().await, [("websocket".into(), "pending".into())]);
        assert!(wdb::node_records().await.unwrap().is_empty());
        id
    }));
    agent.hold(false);

    let second = app();
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(roles_of_n().await, [("websocket".into(), "active".into())]);
        let records = wdb::node_records().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].node, "n");
    }));
}

/// A resumed `node.add` reclaims the per-node lock, refusing concurrent mutations on that node with
/// `409 operation.target_busy`.
#[test]
fn resumed_node_add_holds_the_per_node_lock() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    // 1. Start node.add and stop while node.setup is in flight.
    let first = app();
    let add_id = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        agent.hold_kind(action::NODE_SETUP);
        let body = json!({"name": "n", "host": "10.0.0.9", "wireguard_ip": "10.44.0.9", "ssh_host_fingerprint": FP});
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let mut beat = false;
        for _ in 0..500 {
            if !beat && db::get_node("n").await.unwrap().unwrap().nats_key.is_some() {
                agent_heartbeat(&agent).await;
                beat = true;
            }
            if agent.runs().iter().any(|r| r.kind == action::NODE_SETUP) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(agent.runs().iter().any(|r| r.kind == action::NODE_SETUP));
        id
    }));

    // Resume node.add while agent still holds node.setup: concurrent remove and role_add refuse 409 operation.target_busy.
    let second = app();
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
    }));

    // Release node.setup and finish node.add on a third Hub instance.
    agent.hold(false);
    let third = app();
    laravel::testing::__run(third.scope(async || {
        let state = state(&third).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;
        let done = finished(&state, &add_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }));
}

/// Seeds online node `n` with the given `(role, status)` entries and the fake agent's seal key.
async fn seed_online_node_with_roles(agent: &Agent, roles: &[(&str, &str)]) {
    let now = Utc::now();
    db::insert_node("n", "10.0.0.7", &[], now).await.unwrap();
    for (role, status) in roles {
        db::set_role("n", role, status, now).await.unwrap();
    }
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    crate::presence::test_seen("n", "0.1.0", now).await.unwrap();
}

/// Online forced `node:remove` of a node with active and failed roles sends every non-protected
/// role removal in Orbit's canonical order under `<op>.role.remove.<role>`, and then sends
/// `node.remove` before deleting the node.
#[test]
fn online_node_remove_removes_assigned_roles_including_failed_in_order_before_node_remove() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        // Insert in non-canonical order and include a failed role to verify canonical order and
        // that failed roles are also removed (Orbit's NodeRemovalPlan removes every recorded role).
        seed_online_node_with_roles(
            &agent,
            &[
                ("websocket", "active"),
                ("app-dev", "active"),
                ("database", "failed"),
            ],
        )
        .await;
        let node = db::node_ids::require("n").await.unwrap().to_string();

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        // The node is gone, and the removal still counted under the identity it recorded.
        let kind = crate::operations::kind::NODE_REMOVE;
        assert_eq!(counted_operations(kind, &node).await, ([1, 0, 0], 1));
        assert_eq!(done["result"]["contacted"], true, "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "database", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());
        assert!(db::list_roles("n").await.unwrap().is_empty());

        let runs = agent.runs();
        let ports = state.firewall_ports.transport();
        let summary: Vec<(&str, &str, Value)> = runs
            .iter()
            .map(|r| (r.kind.as_str(), r.order.as_str(), r.params.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    action::ROLE_REMOVE,
                    format!("{id}.role.remove.app-dev").as_str(),
                    json!({"role": "app-dev", "purge": false, "transport_ports": ports}),
                ),
                (
                    action::ROLE_REMOVE,
                    format!("{id}.role.remove.database").as_str(),
                    json!({"role": "database", "purge": false, "transport_ports": ports}),
                ),
                (
                    action::ROLE_REMOVE,
                    format!("{id}.role.remove.websocket").as_str(),
                    json!({"role": "websocket", "purge": false, "transport_ports": ports}),
                ),
                (
                    action::NODE_REMOVE,
                    format!("{id}.node.remove.0").as_str(),
                    json!({}),
                ),
            ],
            "expected all non-protected role removals in Orbit's order before node.remove: {runs:?}"
        );
    }));
}

/// When a role removal refuses (for example `instance.host_busy` from an Incus container still on
/// the host), online `node:remove` fails, never sends later role removals or `node.remove`,
/// releases the removal claim, keeps the node, and marks its unremoved claimed roles `failed`
/// (matching Orbit's `NodeRemovalRecords::fail`).
#[test]
fn online_node_remove_keeps_node_and_records_when_a_role_removal_refuses() {
    fn refuse_app_dev(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if kind == action::ROLE_REMOVE && params["role"] == "app-dev" {
            return Err(orbit_proto::ActionError::coded(
                "instance.host_busy",
                "Incus project orbit-instances still holds Instance containers; destroy the Instances first",
            ));
        }
        answer(kind, params)
    }

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(refuse_app_dev);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("instance.host_busy:"),
            "{done}"
        );

        let runs = agent.runs();
        assert_eq!(runs.len(), 1, "stopped at the refusing role: {runs:?}");
        assert_eq!(runs[0].kind, action::ROLE_REMOVE);
        assert_eq!(runs[0].params["role"], "app-dev");
        assert_eq!(runs[0].order, format!("{id}.role.remove.app-dev"));

        let node = db::get_node("n")
            .await
            .unwrap()
            .expect("node kept on refusal");
        let roles: Vec<(&str, &str)> = node
            .roles
            .iter()
            .map(|r| (r.role.as_str(), r.status.as_str()))
            .collect();
        assert_eq!(roles, [("app-dev", "failed"), ("websocket", "failed")]);
        assert!(
            !db::node_removal::claimed("n").await.unwrap(),
            "removal claim released on failure"
        );
    }));
}

/// The last report of `node` names other PHP and Bun minors than its Instances run.
fn lacks_runtimes(state: &TestState, node: &str) {
    let now = Utc::now();
    let report = json!({
        "node": node, "observed_at": now, "roles": {}, "tools": {}, "settings": "", "runtimes": "stale",
    });
    let report = serde_json::from_value(report).unwrap();
    state.node_states.record_receipt(report, now);
}

/// A Hub restart while the export of a development Instance is copied to a node that lacks its runtimes. A cancellation during
/// the copy keeps the destination as it is: no converge and no import runs there, and the source serves again. Without the
/// cancellation the same transfer converges it.
#[test]
fn instance_transfer_cancelled_during_the_resumed_copy_leaves_the_destination_alone() {
    fn transfer_answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        Ok(match kind {
            action::INSTANCE_TRANSFER_EXPORT => json!({"sha256": "a".repeat(64), "bytes": 4096}),
            action::INSTANCE_TRANSFER_IMPORT => {
                json!({"container": "orbit-dst-copy", "address": "10.253.0.99"})
            }
            // No order runs when it comes.
            rpc::CancelOrder::KIND => json!(rpc::CancelOrderReply::Fenced),
            _ => answer(kind, params)?,
        })
    }

    for cancel in [true, false] {
        let (_dir, path) = crate::app::test_database();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(transfer_answer);
        let copies = || {
            let moves = agent.object_moves();
            moves.iter().filter(|at| at.contains("(kept)")).count()
        };
        agent.hold_copies(true);
        let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        let (operation, instance) = laravel::testing::__run(first.scope(async || {
            let state = state(&first).await;
            let now = Utc::now();
            for (node, host) in [("src", "10.0.0.11"), ("dst", "10.0.0.12")] {
                db::insert_node(node, host, &[], now).await.unwrap();
                db::set_role(node, "app-dev", "active", now).await.unwrap();
                let key = agent.seal_key(node);
                db::record_seal_key(node, &key).await.unwrap();
                crate::presence::test_seen(node, "0.1.0", now)
                    .await
                    .unwrap();
            }
            let active = idb::status::ACTIVE;
            let instance =
                orbit_hub_test_support::instance_on("src", "shop", "laravel-app", active).await;
            let (container, address) = ("orbit-src-orig", "10.253.0.20");
            idb::set_container(instance, container, address, "main", "deadbeef", now)
                .await
                .unwrap();
            let plan = operations::transfer::Plan {
                instance_id: instance,
                source: "src".into(),
                destination: "dst".into(),
                transfer: uuid::Uuid::new_v4().to_string(),
                container: container.into(),
                address: address.into(),
                conn_from: None,
                conn_to: None,
                production: None,
            };
            let (kind, input) = (operations::transfer::TRANSFER, plan.input());
            let job = move |s| operations::transfer::transfer(s, plan);
            let op = operations::start(&state, "src", kind, input, job).await;
            within("the copy", async || copies() == 1).await;
            (op.unwrap().id, instance)
        }));

        let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        laravel::testing::__run(second.scope(async || {
            let state = state(&second).await;
            lacks_runtimes(&state, "dst");
            operations::resume(&state).await.unwrap();
            within("the resumed copy", async || copies() == 2).await;
            let step = async |step| db::operation_step(operation, step).await.unwrap();
            assert!(step("forward.export").await.is_some());
            assert!(
                step("forward.copy").await.is_none()
                    && step("forward.import_started").await.is_none()
            );
            if cancel {
                let path = format!("/api/v1/operations/{operation}/cancel");
                let (st, res) = call(&state, Method::POST, &path, None).await;
                assert_eq!(st, StatusCode::ACCEPTED, "{res}");
            }
            agent.hold_copies(false);

            let ran = |node: &str, kind: &str| {
                let runs = agent.runs();
                runs.iter().any(|r| r.node == node && r.kind == kind)
            };
            if !cancel {
                within("the converge", async || ran("dst", action::NODE_CONVERGE)).await;
                return;
            }
            let done = operations::wait_settled(&state, operation, LIMIT)
                .await
                .unwrap();
            assert_eq!(done.status, db::Status::Cancelled, "{done:?}");
            for kind in [
                action::NODE_CONVERGE,
                action::INSTANCE_TRANSFER_IMPORT,
                action::INSTANCE_DESTROY,
            ] {
                assert!(!ran("dst", kind), "{kind}: {:?}", agent.runs());
            }
            assert!(ran("src", action::INSTANCE_TRANSFER_RESTORE));
            assert!(ran("src", action::INSTANCE_WAKE));
            let i = idb::get(instance).await.unwrap().unwrap();
            assert_eq!(i.node, "src");
            assert_eq!(i.status, idb::status::ACTIVE);
            assert_eq!(i.power, idb::power::AWAKE);
            assert_eq!(i.container.as_deref(), Some("orbit-src-orig"));
        }));
    }
}

/// Finding 2 regression test: an `instance.transfer` whose rollback is cut short by a Hub
/// restart finishes the rollback, keeps the Instance on the source node (never sending
/// `instance.destroy` to the source), and reports `failed` — even when the transient failure that
/// triggered the rollback has cleared before the restart.
#[test]
fn instance_transfer_resumed_mid_rollback_finishes_rollback_keeps_source_and_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};
    /// The destination's wake fails until the first Hub stops: a transient failure before cutover.
    static DESTINATION_WAKE_FAILS: AtomicBool = AtomicBool::new(true);

    fn transfer_answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if kind == action::INSTANCE_WAKE
            && params["address"] == "10.253.0.99"
            && DESTINATION_WAKE_FAILS.load(Ordering::Relaxed)
        {
            return Err(orbit_proto::ActionError::coded(
                "instance.wake_failed",
                "the destination did not serve in time",
            ));
        }
        Ok(match kind {
            action::INSTANCE_TRANSFER_EXPORT => {
                json!({"sha256": "a".repeat(64), "bytes": 4096})
            }
            action::INSTANCE_TRANSFER_IMPORT => {
                json!({"container": "orbit-dst-copy", "address": "10.253.0.99"})
            }
            _ => answer(kind, params)?,
        })
    }

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(transfer_answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, inst_id, route_id) = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        let now = Utc::now();
        for (node, host) in [("src", "10.0.0.11"), ("dst", "10.0.0.12")] {
            db::insert_node(node, host, &[], now).await.unwrap();
            db::set_role(node, "app-dev", "active", now).await.unwrap();
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
            crate::presence::test_seen(node, "0.1.0", now)
                .await
                .unwrap();
        }
        let inst_id =
            orbit_hub_test_support::instance_on("src", "shop", "laravel-app", idb::status::ACTIVE)
                .await;
        idb::rename(inst_id, None, Some("shop.orbit"), now)
            .await
            .unwrap();
        idb::set_container(
            inst_id,
            "orbit-src-orig",
            "10.253.0.20",
            "main",
            "deadbeef",
            now,
        )
        .await
        .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "src".into(),
                instance_id: Some(inst_id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();
        crate::db::conn::reserve(inst_id, "src", "10.0.0.11", (3800, 3810), now)
            .await
            .unwrap()
            .unwrap();

        // The destination's wake fails after the import made its container, triggering rollback; the failure
        // clears before restart so an unfixed resume would replay forward steps, destroy `src`, and succeed.

        let transfer_id = uuid::Uuid::new_v4().to_string();
        let plan = operations::transfer::Plan {
            instance_id: inst_id,
            source: "src".into(),
            destination: "dst".into(),
            transfer: transfer_id,
            container: "orbit-src-orig".into(),
            address: "10.253.0.20".into(),
            conn_from: Some(3800),
            conn_to: Some(3800),
            production: None,
        };

        // Hold rollback's restore order so the first Hub stops mid-rollback, AFTER rollback
        // has already destroyed the destination container.
        agent.hold_kind(action::INSTANCE_TRANSFER_RESTORE);
        let op = operations::start(
            &state,
            "src",
            operations::transfer::TRANSFER,
            plan.input(),
            move |s| operations::transfer::transfer(s, plan),
        )
        .await
        .unwrap();
        let op_id = op.id.to_string();

        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_TRANSFER_RESTORE)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "transfer rollback never reached restore: {:?}",
            agent.runs()
        );
        // Rollback start and completed rollback steps are persisted before restart.
        assert!(
            db::operation_step(op.id, "rollback.start")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db::operation_step(op.id, "rollback.destroy")
                .await
                .unwrap()
                .is_some()
        );
        // Clear the transient wake failure before restart so unfixed code would falsely succeed.
        DESTINATION_WAKE_FAILS.store(false, Ordering::Relaxed);
        (op_id, inst_id, route_id)
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("instance.wake_failed"),
            "{done}"
        );

        // Source Instance, Route, and Conn Server remain on `src` with original container/address.
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.node, "src");
        assert_eq!(inst.container.as_deref(), Some("orbit-src-orig"));
        assert_eq!(inst.address.as_deref(), Some("10.253.0.20"));
        let route = rdb::get(route_id).await.unwrap().unwrap();
        assert_eq!(route.node, "src");
        let conn = crate::db::conn::get(inst_id).await.unwrap().unwrap();
        assert_eq!(conn.node, "src");
        assert_eq!(conn.port, 3800);

        // Source container was NEVER destroyed; only destination container was destroyed by rollback.
        let destroys: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_DESTROY)
            .collect();
        assert_eq!(destroys.len(), 1, "{destroys:?}");
        assert_eq!(destroys[0].node, "dst");
        assert_eq!(
            destroys[0].order,
            format!("{op_id}.instance.destroy.rollback-destroy")
        );

        // Rollback finished with restore and wake on `src`.
        let runs = agent.runs();
        assert!(runs.iter().any(|r| {
            r.node == "src"
                && r.kind == action::INSTANCE_TRANSFER_RESTORE
                && r.order == format!("{op_id}.instance.transfer-restore.rollback-restore")
        }));
        assert!(runs.iter().any(|r| {
            r.node == "src"
                && r.kind == action::INSTANCE_WAKE
                && r.order == format!("{op_id}.instance.wake.rollback-wake")
        }));

        // After restart, only the in-flight rollback restore was resent; NO forward step replayed.
        assert_eq!(
            agent.resent(),
            [format!(
                "{op_id}.instance.transfer-restore.rollback-restore"
            )]
        );
        // Finished Operation cleaned up its operation_steps.
        assert!(
            db::operation_step(op_id.parse().unwrap(), "rollback.start")
                .await
                .unwrap()
                .is_none()
        );
    }));
}

/// A single-node production `instance.transfer` whose destination import fails, and whose rollback is cut short by a
/// Hub restart while the source restore is with the agent, finishes the rollback after the restart: the destination's
/// partial release goes once, the source's live release is restored with its routes and readiness, no forward step
/// replays, and the Instance keeps its live and old releases on the source.
#[test]
fn instance_transfer_production_resumed_mid_rollback_restores_the_source_release() {
    use std::sync::atomic::{AtomicBool, Ordering};
    /// The destination's readiness check fails until the first Hub stops.
    static IMPORT_FAILS: AtomicBool = AtomicBool::new(true);
    const LIVE: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "0000000000000000000000000000000000000000";

    fn transfer_answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        Ok(match kind {
            action::INSTANCE_TRANSFER_EXPORT => {
                json!({"sha256": "a".repeat(64), "bytes": 4096})
            }
            action::INSTANCE_TRANSFER_IMPORT if IMPORT_FAILS.load(Ordering::Relaxed) => {
                return Err(orbit_proto::ActionError::coded(
                    "deployment.not_ready",
                    "/up answered 500",
                ));
            }
            action::INSTANCE_TRANSFER_IMPORT => json!({
                "container": "instance-1-111111111111", "address": "10.253.1.9",
                "artifact": params["artifact"],
            }),
            action::INSTANCE_TRANSFER_RESTORE => json!({
                "container": "instance-1-111111111111", "address": params["address"],
            }),
            _ => answer(kind, params)?,
        })
    }

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(transfer_answer);
    let artifact = format!("sha256:{}", "c".repeat(64));

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, inst_id) = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        let now = Utc::now();
        for (node, host) in [("src", "10.0.0.11"), ("dst", "10.0.0.12")] {
            db::insert_node(node, host, &[], now).await.unwrap();
            db::set_role(node, "app-prod", "active", now).await.unwrap();
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
            crate::presence::test_seen(node, "0.1.0", now)
                .await
                .unwrap();
        }
        let inst_id =
            orbit_hub_test_support::instance_on("src", "shop", "laravel-app", idb::status::ACTIVE)
                .await;
        idb::set_production(inst_id, inst_id, "main", LIVE, now)
            .await
            .unwrap();
        idb::set_release(
            inst_id,
            &idb::Release {
                container: Some("instance-1-111111111111"),
                address: Some("10.253.0.9"),
                live: Some(LIVE),
                old: Some(OLD),
                artifact: Some(&artifact),
            },
            now,
        )
        .await
        .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.example.com".into(),
                publication: "public".into(),
                node: "src".into(),
                instance_id: Some(inst_id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();

        // The rollback holds at the source restore, after it destroyed the destination's partial release.
        agent.hold_kind(action::INSTANCE_TRANSFER_RESTORE);
        let (status, res) = call(
            &state,
            Method::POST,
            &format!("/api/v1/instances/{inst_id}/transfer"),
            Some(json!({"node": "dst"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op_id = res["data"]["id"].as_str().unwrap().to_owned();
        // The admission recorded the flavor: a resumed Operation moves the same release.
        assert_eq!(res["data"]["input"]["flavor"], "production");
        let op: uuid::Uuid = op_id.parse().unwrap();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_TRANSFER_RESTORE)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "rollback never reached restore: {:?}",
            agent.runs()
        );
        assert!(
            db::operation_step(op, "rollback.start")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db::operation_step(op, "rollback.destroy")
                .await
                .unwrap()
                .is_some()
        );
        // The import would succeed now: an unfixed resume would go forward and destroy the source.
        IMPORT_FAILS.store(false, Ordering::Relaxed);
        (op_id, inst_id)
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], "deployment.not_ready", "{done}");

        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.node, "src");
        assert_eq!(inst.container.as_deref(), Some("instance-1-111111111111"));
        assert_eq!(inst.address.as_deref(), Some("10.253.0.9"));
        assert_eq!(inst.release_live.as_deref(), Some(LIVE));
        assert_eq!(inst.release_old.as_deref(), Some(OLD));
        assert!(
            rdb::for_instance(inst_id)
                .await
                .unwrap()
                .iter()
                .all(|r| r.node == "src")
        );

        let runs: Vec<Run> = agent
            .runs()
            .into_iter()
            .filter(|r| r.order.starts_with(&op_id))
            .collect();
        // Only the destination's partial release was destroyed, as a production release.
        let destroys: Vec<&Run> = runs
            .iter()
            .filter(|r| r.kind == action::INSTANCE_DESTROY)
            .collect();
        assert_eq!(destroys.len(), 1, "{destroys:?}");
        assert_eq!(destroys[0].node, "dst");
        assert_eq!(destroys[0].params["flavor"], "production");
        let restore = runs
            .iter()
            .find(|r| r.kind == action::INSTANCE_TRANSFER_RESTORE)
            .unwrap();
        assert_eq!(restore.node, "src");
        assert_eq!(restore.params["flavor"], "production");
        assert_eq!(restore.params["address"], "10.253.0.9");
        assert_eq!(
            restore.params["routes"],
            json!([{"domain": "shop.example.com", "publication": "public"}])
        );
        // A production restore checks readiness itself: no development wake follows, and no forward step replayed.
        assert!(
            runs.iter().all(|r| r.kind != action::INSTANCE_WAKE),
            "{runs:?}"
        );
        assert_eq!(
            runs.iter()
                .filter(|r| r.kind == action::INSTANCE_TRANSFER_IMPORT)
                .count(),
            1
        );
        assert_eq!(
            agent.resent(),
            [format!(
                "{op_id}.instance.transfer-restore.rollback-restore"
            )]
        );
    }));
}

/// A Hub restart while the destination imports the server: the resumed transfer sends the same import again, the
/// agent answers it from its journal, and the move goes on to the switch, the attached Instance's rebind and the source's
/// retire, each once.
#[test]
fn database_server_transfer_resumes_after_a_restart_mid_import() {
    restart(
        After::Resumed,
        Some((action::DATABASE_SERVER_TRANSFER_IMPORT, 1)),
        async |agent, _| {
            let instance = fleet(agent).await;
            let shop = ddb::get_database("shop").await.unwrap().unwrap();
            ddb::set_target(instance, "DB", shop.id, Utc::now())
                .await
                .unwrap();
            (
                Method::POST,
                "/api/v1/database-servers/pg/transfer".into(),
                Some(json!({"node": "db2"})),
            )
        },
        async |_| {},
        async |done, runs| {
            assert_eq!(done["kind"], "database_server.transfer");
            let kinds: Vec<&str> = runs.iter().map(|r| r.kind.as_str()).collect();
            assert_eq!(
                kinds,
                [
                    action::DATABASE_SERVER_TRANSFER_EXPORT,
                    action::DATABASE_SERVER_TRANSFER_IMPORT,
                    action::INSTANCE_CONNECTION_ENVIRONMENT,
                    action::DATABASE_SERVER_TRANSFER_RETIRE,
                ]
            );
            let server = ddb::get_server("pg").await.unwrap().unwrap();
            assert_eq!(
                (server.node.as_str(), server.status.as_str()),
                ("db2", "active")
            );
            assert_eq!(server.address.as_deref(), Some("10.0.0.8"));
            assert_operations_hold_none_of(&["admin-secret", "owner-secret"]).await;
        },
    );
}

/// Resuming `instance.create` after rollback started (status marked `failed`, routes withdrawn)
/// finishes the rollback and reports `failed` instead of re-entering `create_phases` and falsely
/// marking the Instance `active` with a `failed` Route.
#[test]
fn instance_create_resumed_mid_rollback_stays_failed_and_keeps_route_withdrawn() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        let inst_id = fleet(&agent).await;
        let now = Utc::now();
        idb::set_status(inst_id, idb::status::FAILED, now)
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "broken.orbit".into(),
                publication: "private".into(),
                node: "n".into(),
                instance_id: Some(inst_id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        // Route was still pending when Hub crashed after recording rollback.start & rollback.status.
        let op = operations::record(
            "n",
            operations::instances::CREATE,
            json!({"instance_id": inst_id}),
        )
        .await
        .unwrap();
        db::put_operation_step(
            op.id,
            "rollback.start",
            &json!({"error": "route: caddy reload failed"}),
            now,
        )
        .await
        .unwrap();
        db::put_operation_step(op.id, "rollback.status", &json!({}), now)
            .await
            .unwrap();

        crate::operations::resume(&state).await.unwrap();
        let op_id = op.id.to_string();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("route: caddy reload failed"),
            "{done}"
        );
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.status, idb::status::FAILED);
        let route = rdb::get(route_id).await.unwrap().unwrap();
        assert_eq!(route.status, "failed");
        assert!(
            agent.runs().is_empty(),
            "resumed rollback must not re-run instance.create phases: {:?}",
            agent.runs()
        );
    }));
}

/// Finding 1a: when `node:add [app-dev, websocket]` fails partway leaving both roles `failed`,
/// an online `node:remove {"force": true}` sends `role.remove` for both failed roles in canonical
/// order before `node.remove`.
#[test]
fn online_node_remove_removes_all_failed_roles_after_partial_node_add() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("websocket", "failed"), ("app-dev", "failed")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());

        let orders: Vec<String> = agent.runs().into_iter().map(|r| r.order).collect();
        assert_eq!(
            orders,
            [
                format!("{id}.role.remove.app-dev"),
                format!("{id}.role.remove.websocket"),
                format!("{id}.node.remove.0"),
            ]
        );
    }));
}

/// Finding 1c: when `app-dev` is `active` and `websocket` is `failed` (with its role mark on
/// disk), online `node:remove {"force": true}` sends `role.remove` for both `app-dev` and
/// `websocket` in canonical order so shared Caddy/Runtime are also cleaned up before `node.remove`.
#[test]
fn online_node_remove_removes_active_and_failed_roles_together() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "failed")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());

        let runs = agent.runs();
        let ports = state.firewall_ports.transport();
        let summary: Vec<(&str, Value)> = runs
            .iter()
            .map(|r| (r.kind.as_str(), r.params.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    action::ROLE_REMOVE,
                    json!({"role": "app-dev", "purge": false, "transport_ports": ports})
                ),
                (
                    action::ROLE_REMOVE,
                    json!({"role": "websocket", "purge": false, "transport_ports": ports})
                ),
                (action::NODE_REMOVE, json!({})),
            ]
        );
    }));
}

/// Finding 2: when `role.remove` succeeds for `app-dev` and `websocket` and then `node.remove`
/// refuses, both roles and the `websocket_nodes` row are already deleted from SQLite so the
/// Hub never keeps routing to removed software, while the node stays and its claim is freed.
#[test]
fn online_node_remove_deletes_removed_roles_and_websocket_nodes_when_node_remove_refuses() {
    fn refuse_node_remove(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if kind == action::NODE_REMOVE {
            return Err(orbit_proto::ActionError::coded(
                "node.busy",
                "agent update is running",
            ));
        }
        answer(kind, params)
    }

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(refuse_node_remove);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;
        let v = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "n".into(),
            epoch: v.epoch,
            revision: v.revision,
            address: "10.0.0.9".into(),
            bridge_address: None,
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        assert_eq!(wdb::node_records().await.unwrap().len(), 1);

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("node.busy:"),
            "{done}"
        );

        let node = db::get_node("n")
            .await
            .unwrap()
            .expect("node kept when node.remove refuses");
        assert!(
            node.roles.is_empty(),
            "already-removed roles must be deleted: {:?}",
            node.roles
        );
        assert!(
            wdb::node_records().await.unwrap().is_empty(),
            "websocket_nodes must be cleared when websocket role.remove succeeds"
        );
        let raw_ws_rows: i64 = db::sql("SELECT COUNT(*) FROM websocket_nodes WHERE node = (SELECT id FROM nodes WHERE name = 'n')")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(raw_ws_rows, 0);
        assert!(!db::node_removal::claimed("n").await.unwrap());
    }));
}

/// Finding 2 (mid-role failure): when `app-dev` removal succeeds and `websocket` removal fails,
/// `app-dev` is deleted while `websocket` is marked `failed` (no longer `active`), and the removal
/// claim is released.
#[test]
fn online_node_remove_deletes_first_role_and_fails_remaining_when_second_role_fails() {
    fn refuse_websocket(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if kind == action::ROLE_REMOVE && params["role"] == "websocket" {
            return Err("websocket stop failed".into());
        }
        answer(kind, params)
    }

    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(refuse_websocket);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");

        let node = db::get_node("n")
            .await
            .unwrap()
            .expect("node kept on mid-role failure");
        let roles: Vec<(&str, &str)> = node
            .roles
            .iter()
            .map(|r| (r.role.as_str(), r.status.as_str()))
            .collect();
        assert_eq!(roles, [("websocket", "failed")]);
        assert!(wdb::role_holders().await.unwrap().is_empty());
        assert!(!db::node_removal::claimed("n").await.unwrap());
    }));
}

fn assert_wire_order_is_sealed(order: &orbit_proto::Order, forbidden: &[&str]) {
    let wire_value = serde_json::to_value(order).unwrap();
    let mut keys: Vec<&str> = wire_value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["expires_at", "id", "kind", "sealed"],
        "wire order for {} must hold only clear header fields and sealed box",
        order.kind
    );
    let wire = serde_json::to_string(order).unwrap();
    for secret in forbidden {
        assert!(
            !wire.contains(secret),
            "wire order for {} leaked unsealed secret material",
            order.kind
        );
    }
    for field in [
        "password",
        "owner_password",
        "root_password",
        "secret",
        "previous_secret",
        "token",
        "source_token",
        "private_key",
        "auth",
        "environment",
        "command",
        "sql",
    ] {
        assert!(
            !wire.contains(&format!("\"{field}\"")),
            "wire order for {} exposed unsealed field {field}",
            order.kind
        );
    }
}

#[test]
fn database_create_wire_order_seals_owner_password_and_opens_for_the_agent() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        fleet(&agent).await;

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "blog", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let d = ddb::get_database("blog").await.unwrap().unwrap();
        assert_eq!(d.status, "active");
        assert!(!d.password.is_empty());

        let wire: Vec<_> = agent
            .wire_orders()
            .into_iter()
            .filter(|w| w.order.kind == action::DATABASE_CREATE)
            .collect();
        assert_eq!(wire.len(), 1);
        assert_wire_order_is_sealed(&wire[0].order, &[d.password.as_str(), "admin-secret"]);
        // Another key cannot open the wire order.
        let wrong = orbit_proto::seal::SealKey::generate();
        assert_eq!(
            wire[0].order.open("n", &wrong),
            Err(orbit_proto::seal::SealError::Refused)
        );
        // The agent opened the order with its key and received the exact owner login to create.
        let runs = of(&agent.runs(), action::DATABASE_CREATE);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["address"], "10.0.0.7");
        assert_eq!(runs[0]["root_password"], "admin-secret");
        assert_eq!(runs[0]["database"], "blog");
        assert_eq!(runs[0]["username"], "blog");
        assert_eq!(runs[0]["password"], d.password.as_str());
        assert_operations_hold_none_of(&[d.password.as_str(), "admin-secret"]).await;
    }));
}

#[test]
fn every_order_kind_sent_by_the_hub_seals_all_secret_fields_on_the_wire() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|_, _| Ok(json!({})));
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        fleet(&agent).await;

        let secret_fields = [
            ("password", "owner-pw-canary-1111"),
            ("owner_password", "owner-alt-canary-2222"),
            ("root_password", "admin-pw-canary-3333"),
            ("secret", "ws-secret-canary-4444"),
            ("previous_secret", "ws-prev-canary-5555"),
            ("token", "gh-token-canary-6666"),
            ("source_token", "gh-src-canary-6668"),
            ("private_key", "priv-key-canary-7777"),
            ("auth", "apt-auth-canary-8888"),
            ("environment", "env-val-canary-9999"),
            ("command", "cmd-secret-canary-aaaa"),
            ("sql", "sql-secret-canary-bbbb"),
        ];
        let mut params = Map::new();
        for (field, value) in secret_fields {
            params.insert(field.into(), json!(value));
        }
        params.insert("listen_port".into(), json!(51820));
        let params = Value::Object(params);
        let forbidden: Vec<&str> = secret_fields.iter().map(|(_, v)| *v).collect();

        for kind in action::ALL {
            operations::send_action(&state, "n", kind, params.clone())
                .await
                .unwrap_or_else(|e| panic!("send {kind} failed: {e}"));
        }

        let wire = agent.wire_orders();
        assert_eq!(wire.len(), action::ALL.len());
        for w in &wire {
            assert_wire_order_is_sealed(&w.order, &forbidden);
        }
        let runs = agent.runs();
        assert_eq!(runs.len(), action::ALL.len());
        for (kind, run) in action::ALL.iter().zip(runs.iter()) {
            assert_eq!(run.kind, *kind);
            let mut expected = params.clone();
            if matches!(
                *kind,
                action::NODE_CONVERGE
                    | action::ROLE_ADD
                    | action::ROLE_REMOVE
                    | action::VPN_CONVERGE
            ) {
                expected["transport_ports"] = json!(state.firewall_ports.transport());
            }
            if matches!(*kind, action::NODE_CONVERGE | action::ROLE_ADD) {
                expected["hub_public_key"] = json!(db::hub_key::public_key().await.unwrap());
            }
            assert_eq!(run.params, expected);
        }
    }));
}

#[test]
fn secret_bearing_endpoints_emit_no_plain_secrets_on_the_wire() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        let state = state(&app).await;
        let instance = fleet(&agent).await;

        let calls: Vec<(Method, String, Option<Value>)> = vec![
            (
                Method::POST,
                "/api/v1/database-servers".into(),
                Some(json!({"slug": "pg2", "node": "db2"})),
            ),
            (
                Method::POST,
                "/api/v1/database-connections".into(),
                Some(json!({"slug": "blog", "server": "pg"})),
            ),
            (
                Method::POST,
                "/api/v1/database-connections/shop/users".into(),
                Some(json!({"username": "reader", "password": "reader-pw-canary"})),
            ),
            (
                Method::GET,
                "/api/v1/database-connections/shop/tables".into(),
                None,
            ),
            (
                Method::POST,
                "/api/v1/database-connections/shop/query".into(),
                Some(json!({"sql": "SELECT 'sql-read-canary'"})),
            ),
            (
                Method::POST,
                "/api/v1/database-connections/shop/query".into(),
                Some(json!({"sql": "UPDATE t SET v = 'sql-write-canary'", "write": true})),
            ),
            (
                Method::POST,
                "/api/v1/websocket-apps".into(),
                Some(json!({"name": "news"})),
            ),
            (
                Method::POST,
                "/api/v1/websocket-apps/chat/rotate".into(),
                None,
            ),
            (
                Method::PUT,
                format!("/api/v1/instances/{instance}/database-connections/shop"),
                None,
            ),
            (
                Method::PUT,
                format!("/api/v1/instances/{instance}/websocket-apps/chat"),
                None,
            ),
            (
                Method::POST,
                "/api/v1/apt-repositories".into(),
                Some(json!({
                    "node": "n",
                    "name": "private-apt",
                    "definition": {
                        "uris": ["https://apt.example/deb"],
                        "suites": ["stable"],
                        "components": ["main"],
                        "signing_key": {
                            "url": "https://apt.example/key.gpg",
                            "fingerprint": "0123456789ABCDEF0123456789ABCDEF01234567"
                        },
                        "auth": {"login": "deploy", "password": "apt-pw-canary"}
                    }
                })),
            ),
        ];

        for (method, uri, body) in calls {
            // A read answers at once and starts no Operation.
            let read = uri.ends_with("/tables")
                || (uri.ends_with("/query")
                    && body.as_ref().is_some_and(|b| b.get("write").is_none()));
            let (status, res) = call(&state, method, &uri, body).await;
            if read {
                assert_eq!(status, StatusCode::OK, "{uri}: {res}");
                continue;
            }
            assert_eq!(status, StatusCode::ACCEPTED, "{uri}: {res}");
            let id = res["data"]["id"].as_str().unwrap();
            let done = finished(&state, id).await;
            assert_eq!(done["status"], "succeeded", "{uri}: {done}");
        }

        let pg2_id = ddb::get_server("pg2").await.unwrap().unwrap().id;
        let pg2_admin = ddb::admin_password(pg2_id).await.unwrap().unwrap();
        let blog_owner = ddb::get_database("blog").await.unwrap().unwrap().password;
        let news_secret = wdb::get("news").await.unwrap().unwrap().secret;
        let rotated_chat = wdb::get("chat").await.unwrap().unwrap().secret;

        let secrets = [
            "admin-secret",
            pg2_admin.as_str(),
            "owner-secret",
            blog_owner.as_str(),
            "reader-pw-canary",
            "sql-read-canary",
            "sql-write-canary",
            "chat-secret",
            news_secret.as_str(),
            rotated_chat.as_str(),
            "apt-pw-canary",
        ];

        let wire = agent.wire_orders();
        assert!(wire.len() >= 9, "expected sealed orders for node actions");
        for w in &wire {
            assert_wire_order_is_sealed(&w.order, &secrets);
        }
        assert_operations_hold_none_of(&secrets).await;
    }));
}

/// The node `n` on nothing but the message bus, across two Hubs: each has a bus of its own, and the agent keeps its journal.
#[derive(Clone, Default)]
struct OnBus {
    /// The result of each order that ran, by its id.
    journal: Arc<Mutex<HashMap<String, ActionResult>>>,
    /// Each order that came, also again: its id and action.
    came: Arc<Mutex<Vec<(String, String)>>>,
    /// The `instance.create` that runs until [`OnBus::ends`]; without `long` it ends at once.
    runs: Arc<Mutex<Option<String>>>,
    long: bool,
    /// What the Hub asked about an `instance.create` since its restart, and each time it sent that again, in this order.
    heard: Arc<Mutex<Vec<&'static str>>>,
}

const LIMIT: Duration = Duration::from_secs(20);

impl OnBus {
    /// Gives the fleet of [`fleet`] a bus on its node `db2`, which is not up yet.
    async fn bus(state: &TestState) -> LiveBus {
        LiveBus::down(state, "10.44.0.21").await
    }

    /// The agent comes to `bus`. With `answers` it says how its orders ended; without, the Hub never hears of `instance.create`.
    async fn joins(
        &self,
        state: &TestState,
        bus: &LiveBus,
        answers: bool,
    ) -> (Client, [Serving; 2]) {
        let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
        let client = bus.enroll(state, "n").await;
        let id = crate::live_bus::identity("n").await;
        let calls = subjects::to_node(&id, subjects::RPC);
        let agent = self.clone();
        let subject = subjects::to_node(&id, subjects::ORDER);
        let serving = client.serve_calls(&subject, move |request| {
            let now = Utc::now().timestamp();
            let order = Order::verify(&request.payload, hub.as_bytes(), &id, now);
            let agent = agent.clone();
            async move {
                let order = order?;
                let (id, kind) = (order.order_id, order.kind);
                agent.came.lock().unwrap().push((id.clone(), kind.clone()));
                let params = serde_json::from_slice(&order.params).unwrap();
                let nil = uuid::Uuid::nil();
                if kind == action::INSTANCE_CREATE {
                    agent.heard.lock().unwrap().push("order");
                    if agent.long && !agent.journal.lock().unwrap().contains_key(&id) {
                        *agent.runs.lock().unwrap() = Some(id.clone());
                        while !agent.journal.lock().unwrap().contains_key(&id) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                }
                let done = agent
                    .journal
                    .lock()
                    .unwrap()
                    .entry(id)
                    .or_insert_with(|| match answer(&kind, &params) {
                        Ok(output) => ActionResult::success(nil, output),
                        Err(error) => ActionResult::failure(nil, error),
                    })
                    .clone();
                if !answers && kind == action::INSTANCE_CREATE {
                    std::future::pending::<()>().await;
                }
                Ok(serde_json::to_vec(&done).unwrap().into())
            }
        });
        let serving = tokio::time::timeout(LIMIT, serving).await.unwrap().unwrap();
        let agent = self.clone();
        let asked = client.serve_calls(&calls, move |request| {
            let agent = agent.clone();
            async move {
                Ok(serde_json::to_vec(&agent.asked(&request.payload))
                    .unwrap()
                    .into())
            }
        });
        let asked = tokio::time::timeout(LIMIT, asked).await.unwrap().unwrap();
        (client, [serving, asked])
    }

    /// Answers a call about an order as the agent does. What runs goes on after a cancellation, until [`OnBus::ends`].
    fn asked(&self, call: &[u8]) -> Value {
        let call: rpc::Request = serde_json::from_slice(call).unwrap();
        let id = call.params["id"].as_str().unwrap().to_owned();
        let create = id.contains(".instance.create.");
        let runs = self.runs.lock().unwrap().as_ref() == Some(&id);
        let mut journal = self.journal.lock().unwrap();
        let ended = journal.get(&id).cloned();
        if call.kind == rpc::OrderOutcome::KIND {
            return json!(rpc::Answer::Ok(match (ended, runs) {
                (Some(result), _) => rpc::OrderOutcomeReply::Ended(result),
                (None, true) => rpc::OrderOutcomeReply::Running,
                (None, false) => rpc::OrderOutcomeReply::Unknown,
            }));
        }
        assert_eq!(call.kind, rpc::CancelOrder::KIND);
        if create {
            self.heard.lock().unwrap().push("cancel");
        }
        json!(rpc::Answer::Ok(match (ended, runs) {
            (Some(_), _) => rpc::CancelOrderReply::Finished,
            (None, true) => rpc::CancelOrderReply::Signaled,
            (None, false) => {
                let fence = ActionResult::failure(uuid::Uuid::nil(), rpc::cancelled());
                journal.insert(id, fence);
                rpc::CancelOrderReply::Fenced
            }
        }))
    }

    /// The `instance.create` that runs ends with `result`.
    fn ends(&self, result: ActionResult) {
        let mut runs = self.runs.lock().unwrap();
        let id = runs.take().unwrap();
        self.journal.lock().unwrap().insert(id, result);
    }

    fn creates(&self) -> Vec<String> {
        let came = self.came.lock().unwrap();
        let creates = came
            .iter()
            .filter(|(_, kind)| kind == action::INSTANCE_CREATE);
        creates.map(|(id, _)| id.clone()).collect()
    }
}

/// The first Hub sends `instance.create` to `n` over the bus and stops once the agent carried it out, before it hears of that. The
/// next one starts with nothing in memory. With `long` the agent is still at it. Hands `then` that Hub, the agent, the Operation and
/// the Instance.
fn create_cut_off(
    long: bool,
    then: impl AsyncFnOnce(&TestState, &Arc<Agent>, OnBus, uuid::Uuid, i64),
) {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let nats = Agent::new(|kind, params| {
        assert_ne!(kind, rpc::CancelOrder::KIND, "a cancellation over NATS");
        answer(kind, params)
    });
    let node = OnBus {
        long,
        ..OnBus::default()
    };
    let first = crate::app::testing_on(&path, &key, Arc::clone(&nats));
    let (operation, instance) = laravel::testing::__run(first.scope(async || {
        let state = state(&first).await;
        fleet(&nats).await;
        for (name, address) in [("n", "10.44.0.22"), ("db2", "10.44.0.21")] {
            db::access::set_address(name, Some(address)).await.unwrap();
        }
        db::set_role("db2", "bus", "active", Utc::now()).await.unwrap();
        let project = json!({
            "slug": "crm", "type": "laravel-app", "repository_url": "https://github.com/acme/crm.git",
            "root": "public", "default_branch": "main",
        });
        let (st, res) = call(&state, Method::POST, "/api/v1/projects", Some(project)).await;
        assert_eq!(st, StatusCode::CREATED, "{res}");
        crate::presence::test_go_offline(&state, "n", Utc::now()).await;
        let mut bus = OnBus::bus(&state).await;
        bus.start().await;
        laravel::task::spawn(crate::bus_link::follow((*state).clone()));
        within("the bus", async || crate::bus_link::usable(&state).await.is_some()).await;
        let _agent = node.joins(&state, &bus, false).await;
        within("the node", async || state.presence.transport("n") == Some(Transport::Bus)).await;
        let body = json!({"project": "crm", "node": "n", "name": "default"});
        let (st, res) = call(&state, Method::POST, "/api/v1/instances", Some(body)).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        within("the order", async || !node.creates().is_empty()).await;
        let id: uuid::Uuid = res["data"]["id"].as_str().unwrap().parse().unwrap();
        let op = db::get_operation(id).await.unwrap().unwrap();
        (id, op.input["instance_id"].as_i64().unwrap())
    }));
    let bootstrap = Arc::default();
    let second =
        crate::app::testing_on_changed(&path, &key, Arc::clone(&nats), bootstrap, |state| {
            state.presence = Default::default();
        });
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        assert!(!state.presence.is_online("n"));
        node.heard.lock().unwrap().clear();
        then(&state, &nats, node, operation, instance).await;
    }));
}

async fn within(what: &str, reached: impl AsyncFn() -> bool) {
    let waits = async {
        while !reached().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let ended = tokio::time::timeout(LIMIT, waits).await;
    ended.unwrap_or_else(|_| panic!("{what} takes too long"));
}

/// Whether the NATS agent got an order of `operation`.
fn over_nats(nats: &Agent, operation: uuid::Uuid) -> bool {
    let id = operation.to_string();
    nats.wire_orders()
        .iter()
        .any(|sent| sent.order.id.starts_with(&id))
}

/// The job resumes before the Hub is on the bus. It waits for the node, sends its order again there, and the journal answers.
#[test]
fn instance_create_on_the_bus_recovers_its_result_after_a_hub_restart() {
    create_cut_off(false, async |state, nats, node, operation, instance| {
        let sent = node.creates();
        // The Hub's start gets to the bus only after the jobs.
        operations::resume(state).await.unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let mut bus = OnBus::bus(state).await;
        laravel::task::spawn(crate::bus_link::follow((**state).clone()));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let op = db::get_operation(operation).await.unwrap().unwrap();
        assert!(op.status.is_open(), "{op:?}");
        let i = idb::get(instance).await.unwrap().unwrap();
        assert_ne!(i.status, idb::status::FAILED);
        bus.start().await;
        let _agent = node.joins(state, &bus, true).await;

        let done = operations::wait_settled(state, operation, LIMIT)
            .await
            .unwrap();
        assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        let i = idb::get(instance).await.unwrap().unwrap();
        assert_eq!(i.status, idb::status::ACTIVE);
        let creates = node.creates();
        assert!(creates.len() > sent.len(), "the order came again");
        assert!(creates.iter().all(|id| *id == sent[0]));
        let journal = node.journal.lock().unwrap();
        assert_eq!(
            journal
                .keys()
                .filter(|id| id.contains(".instance.create."))
                .count(),
            1
        );
        assert!(!over_nats(nats, operation));
    });
}

/// The bus stays away. The create waits for a while and then fails as for any node that is offline, and the nodes on NATS never
/// wait at all.
#[test]
fn instance_create_gives_up_on_a_bus_that_stays_away_and_nats_goes_on() {
    create_cut_off(false, async |state, nats, node, operation, instance| {
        let _bus = OnBus::bus(state).await;
        crate::presence::test_seen("db2", "0.1.0", Utc::now())
            .await
            .unwrap();
        laravel::task::spawn(crate::bus_link::follow((**state).clone()));
        let began = tokio::time::Instant::now();
        operations::resume(state).await.unwrap();

        let ping = async |s, node: &'static str| {
            let job = move |s: crate::AppState| async move {
                operations::require_online(&s, node).await?;
                operations::send_action(&s, node, action::PING, json!({})).await
            };
            let op = operations::start(s, node, "node.action", json!({"kind": "ping"}), job).await;
            operations::wait_settled(s, op.unwrap().id, LIMIT)
                .await
                .unwrap()
        };
        let done = ping(state, "db2").await;
        assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        // One that was never on the bus is offline at once.
        db::insert_node("gone", "gone", &[], Utc::now())
            .await
            .unwrap();
        assert_eq!(
            ping(state, "gone").await.error_code.as_deref(),
            Some("node.offline")
        );
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "nobody waited for the bus"
        );
        assert!(
            db::get_operation(operation)
                .await
                .unwrap()
                .unwrap()
                .status
                .is_open()
        );

        let done = operations::wait_settled(state, operation, LIMIT)
            .await
            .unwrap();
        assert_eq!(done.status, db::Status::Failed);
        assert_eq!(done.error_code.as_deref(), Some("node.offline"), "{done:?}");
        assert!(
            began.elapsed() < Duration::from_secs(12),
            "{:?}",
            began.elapsed()
        );
        let i = idb::get(instance).await.unwrap().unwrap();
        assert_eq!(i.status, idb::status::FAILED);
        assert!(!over_nats(nats, operation) && node.creates().len() == 1);
        // The time after the start is over, so the next job does not wait again.
        let again = tokio::time::Instant::now();
        assert_eq!(
            ping(state, "n").await.error_code.as_deref(),
            Some("node.offline")
        );
        assert!(again.elapsed() < Duration::from_secs(2));
    });
}

/// The second Hub resumes the create, and somebody cancels it before that Hub finds the bus.
async fn cancelled_early(state: &TestState, node: &OnBus, operation: uuid::Uuid, instance: i64) {
    laravel::task::spawn(crate::bus_link::follow((**state).clone()));
    operations::resume(state).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancel = format!("/api/v1/operations/{operation}/cancel");
    let (st, res) = call(state, Method::POST, &cancel, None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    under_way(state, operation, instance).await;
    assert!(node.heard.lock().unwrap().is_empty());
}

/// Nobody took the create for over yet: not the Operation, not what it holds, not the Instance.
async fn under_way(state: &TestState, operation: uuid::Uuid, instance: i64) {
    let op = db::get_operation(operation).await.unwrap().unwrap();
    assert!(op.status.is_open(), "{op:?}");
    assert!(state.locks.has_operation(operation));
    let i = idb::get(instance).await.unwrap().unwrap();
    assert_eq!(i.status, idb::status::CREATING);
}

/// The agent still creates the Instance when somebody cancels it before the bus is back. The cancellation reaches the order once
/// the agent is there, and the create is over only when the agent stopped.
#[test]
fn a_cancel_before_the_bus_is_back_waits_until_the_agent_stopped_the_create() {
    create_cut_off(true, async |state, nats, node, operation, instance| {
        let sent = node.creates();
        let mut bus = OnBus::bus(state).await;
        cancelled_early(state, &node, operation, instance).await;
        bus.start().await;
        let _agent = node.joins(state, &bus, true).await;
        within("the cancellation", async || {
            !node.heard.lock().unwrap().is_empty()
        })
        .await;
        // The action takes a while to stop.
        tokio::time::sleep(Duration::from_millis(700)).await;
        under_way(state, operation, instance).await;
        node.ends(ActionResult::failure(uuid::Uuid::nil(), rpc::cancelled()));

        let done = operations::wait_settled(state, operation, LIMIT)
            .await
            .unwrap();
        assert_eq!(done.status, db::Status::Cancelled, "{done:?}");
        let i = idb::get(instance).await.unwrap().unwrap();
        assert_eq!(i.status, idb::status::FAILED);
        assert_eq!(*node.heard.lock().unwrap(), ["cancel"]);
        assert_eq!(node.creates(), sent, "the order did not come again");
        assert!(!over_nats(nats, operation));
        let open = db::order_transports::open(operation).await.unwrap();
        assert!(open.is_empty(), "{open:?}");
    });
}

/// The agent finished before the cancellation came, or while it ran its last step. That result counts, and the Hub asks for it only
/// after the cancellation. The job then stops before its next order, as it does without a restart. The node
/// was prepared before the create went out first, so a runtime that it lacks by now sends no converge ahead of that result.
#[test]
fn a_cancel_before_the_bus_is_back_takes_the_result_of_a_create_that_ended() {
    for long in [false, true] {
        create_cut_off(long, async |state, nats, node, operation, instance| {
            let sent = node.creates();
            let mut bus = OnBus::bus(state).await;
            cancelled_early(state, &node, operation, instance).await;
            lacks_runtimes(state, "n");
            bus.start().await;
            let _agent = node.joins(state, &bus, true).await;
            within("the cancellation", async || {
                !node.heard.lock().unwrap().is_empty()
            })
            .await;
            if long {
                let made = answer(action::INSTANCE_CREATE, &json!({"instance_id": instance}));
                node.ends(ActionResult::success(uuid::Uuid::nil(), made.unwrap()));
            }

            let done = operations::wait_settled(state, operation, LIMIT)
                .await
                .unwrap();
            assert_eq!(done.status, db::Status::Cancelled, "{done:?}");
            // The records have what the agent made.
            let i = idb::get(instance).await.unwrap().unwrap();
            assert!(i.container.is_some() && i.address.is_some(), "{i:?}");
            {
                let journal = node.journal.lock().unwrap();
                assert!(journal[&sent[0]].ok);
                let fenced = journal.iter().filter(|(_, result)| !result.ok);
                let fenced: Vec<_> = fenced.map(|(id, _)| id).collect();
                assert!(
                    matches!(*fenced, [id] if id.ends_with(".create.schedules")),
                    "{fenced:?}"
                );
            }
            let came = node.came.lock().unwrap().clone();
            let converges = came
                .iter()
                .filter(|(_, kind)| kind == action::NODE_CONVERGE);
            assert_eq!(converges.count(), 0, "{came:?}");
            let heard = node.heard.lock().unwrap().clone();
            let again = heard.iter().position(|what| *what == "order").unwrap();
            assert!(again > 0, "the cancellation comes first: {heard:?}");
            assert!(node.creates().iter().all(|id| *id == sent[0]));
            assert!(!over_nats(nats, operation));
        });
    }
}

/// The order never reached the agent. The cancellation keeps it from ever starting, so the create is over at once.
#[test]
fn a_cancel_before_the_bus_is_back_fences_a_create_that_never_began() {
    create_cut_off(true, async |state, nats, node, operation, instance| {
        let sent = node.creates();
        *node.runs.lock().unwrap() = None;
        let mut bus = OnBus::bus(state).await;
        cancelled_early(state, &node, operation, instance).await;
        bus.start().await;
        let _agent = node.joins(state, &bus, true).await;
        let done = operations::wait_settled(state, operation, LIMIT)
            .await
            .unwrap();
        assert_eq!(done.status, db::Status::Cancelled, "{done:?}");
        assert_eq!(*node.heard.lock().unwrap(), ["cancel"]);
        assert_eq!(node.creates(), sent);
        assert!(!over_nats(nats, operation));
    });
}

/// The bus stays away, so nobody knows whether the agent stopped. The create ends as one whose node is offline, not as cancelled,
/// and the records keep the order as one that may run.
#[test]
fn a_cancel_without_the_bus_never_says_that_the_create_was_cancelled() {
    create_cut_off(true, async |state, nats, node, operation, instance| {
        let sent = node.creates();
        let _bus = OnBus::bus(state).await;
        let began = tokio::time::Instant::now();
        cancelled_early(state, &node, operation, instance).await;
        let done = operations::wait_settled(state, operation, LIMIT)
            .await
            .unwrap();
        assert_eq!(done.status, db::Status::Failed, "{done:?}");
        assert_eq!(done.error_code.as_deref(), Some("node.offline"));
        assert!(began.elapsed() < Duration::from_secs(12));
        assert!(node.heard.lock().unwrap().is_empty());
        assert!(!over_nats(nats, operation));
        let open = db::order_transports::open(operation).await.unwrap();
        let open: Vec<_> = open
            .iter()
            .map(|order| (&order.id, order.transport))
            .collect();
        assert_eq!(open, [(&sent[0], Transport::Bus)]);
    });
}

/// The attachments travel in the `instance.create` order, which the node carries out before the setup steps: a Hub
/// that stops while the node attaches resends the same order with the same attachments, and records them once the node
/// answers.
#[test]
fn instance_create_resumes_mid_attach_after_hub_restart() {
    restart(
        After::Resumed,
        Some((action::INSTANCE_CREATE, 1)),
        async |agent, state| {
            fleet(agent).await;
            let server = ddb::get_server("pg").await.unwrap().unwrap();
            let analytics = ddb::insert_database(
                &ddb::NewDatabase {
                    slug: "analytics",
                    driver: "pgsql",
                    server_id: server.id,
                    database: "analytics",
                    locale: None,
                    username: "analytics",
                    password: "analytics-owner-secret",
                    acl_rules: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(analytics, "active", Utc::now())
                .await
                .unwrap();

            let (st, res) = call(
                state,
                Method::POST,
                "/api/v1/projects",
                Some(json!({
                    "slug": "crm",
                    "type": "laravel-app",
                    "repository_url": "https://github.com/acme/crm.git",
                    "root": "public",
                    "default_branch": "main",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "{res}");

            (
                Method::POST,
                "/api/v1/instances".into(),
                Some(json!({
                    "project": "crm",
                    "node": "n",
                    "name": "default",
                    "databases": [
                        "shop",
                        {"slug": "analytics", "prefix": "ANALYTICS_DB"}
                    ]
                })),
            )
        },
        async |_| {
            assert_operations_hold_none_of(&["owner-secret", "analytics-owner-secret"]).await;
        },
        async |done, runs| {
            assert_eq!(done["status"], "succeeded", "{done}");
            assert!(
                of(&runs, action::INSTANCE_CONNECTION_ENVIRONMENT).is_empty(),
                "{runs:?}"
            );
            let creates: Vec<&Run> = runs
                .iter()
                .filter(|r| r.kind == action::INSTANCE_CREATE)
                .collect();
            assert!(!creates.is_empty(), "{runs:?}");
            // A resent order keeps its id and carries the same attachments.
            assert!(creates.iter().all(|r| r.order == creates[0].order));
            for c in &creates {
                let env: Map<String, Value> = c.params["attachments"]["environment"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|kv| (kv["key"].as_str().unwrap().to_owned(), kv["value"].clone()))
                    .collect();
                assert_eq!(env["DB_DATABASE"], "shop");
                assert_eq!(env["DB_PASSWORD"], "owner-secret");
                assert_eq!(env["ANALYTICS_DB_DATABASE"], "analytics");
                assert_eq!(env["ANALYTICS_DB_PASSWORD"], "analytics-owner-secret");
                assert!(
                    !c.params["attachments"]["access"]["endpoints"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
            }

            let proj = db::projects::get_project("crm").await.unwrap().unwrap();
            let inst = idb::by_name(proj.id, "default").await.unwrap().unwrap();
            assert_eq!(inst.status, idb::status::ACTIVE);
            let installed = db::list_operations(
                &db::OperationFilter {
                    kind: Some(action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS),
                    ..Default::default()
                },
                2,
            )
            .await
            .unwrap();
            assert_eq!(installed.len(), 1);
            let install = db::get_operation(installed[0].1.id).await.unwrap().unwrap();
            assert_eq!(install.status, db::Status::Succeeded);
            assert_eq!(install.input["instance_id"], inst.id);
            assert_eq!(install.input["parent_operation_id"], done["id"]);
            let shop_db = ddb::get_database("shop").await.unwrap().unwrap();
            let analytics_db = ddb::get_database("analytics").await.unwrap().unwrap();
            let targets = ddb::targets(inst.id).await.unwrap();
            assert!(
                targets
                    .iter()
                    .any(|t| t.database.id == shop_db.id && t.prefix == "DB")
            );
            assert!(
                targets
                    .iter()
                    .any(|t| t.database.id == analytics_db.id && t.prefix == "ANALYTICS_DB")
            );
            assert_eq!(inst.environment["DB_PASSWORD"], "owner-secret");
            assert_eq!(
                inst.environment["ANALYTICS_DB_PASSWORD"],
                "analytics-owner-secret"
            );
            assert_operations_hold_none_of(&[
                "owner-secret",
                "analytics-owner-secret",
                "admin-secret",
            ])
            .await;
        },
    );
}

#[test]
fn production_branch_head_deploy_resumes_with_its_recorded_commit_after_a_new_push() {
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);

    let initial_live = "1".repeat(40);
    let commit_a = "a".repeat(40);
    let commit_b = "b".repeat(40);
    let agent = Agent::new(|kind, params| {
        const GIB: u64 = 1 << 30;
        Ok(match kind {
            action::INSTANCE_CAPACITY_READ => json!({
                "mem_available": 8 * GIB,
                "pool": {"total": 100 * GIB, "used": 85 * GIB},
                "preparation": null, "live": null, "live_build_bytes": null,
            }),
            action::INSTANCE_DEPLOY => json!({
                "action": "deploy", "commit": params["commit"], "phases": {}, "started": [],
            }),
            action::INSTANCE_RELEASE_READ => json!({
                "live": "a".repeat(40), "old": "1".repeat(40),
                "address": "10.253.0.9", "artifact": "sha256:0",
            }),
            _ => json!({}),
        })
    });

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, instance_id) = laravel::testing::__run(first.scope(async || {
        let s = state(&first).await;
        let now = Utc::now();
        db::insert_node("prod", "h", &[], now).await.unwrap();
        db::set_role("prod", "app-prod", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        crate::presence::test_seen("prod", "0.1.0", now)
            .await
            .unwrap();
        let id =
            orbit_hub_test_support::instance_on("prod", "shop", "laravel-app", idb::status::ACTIVE)
                .await;
        let inst = idb::get(id).await.unwrap().unwrap();
        db::sql(
            "UPDATE projects SET repository_url = 'https://github.com/a/shop', \
             repository_identity = 'github.com/a/shop', source_access = 'github_app' WHERE id = ?1",
        )
        .unwrap()
        .bind(inst.project_id)
        .update()
        .await
        .unwrap();
        idb::set_production(id, id, "main", &initial_live, now)
            .await
            .unwrap();
        idb::set_release(
            id,
            &idb::Release {
                container: Some("instance-1-111111111111"),
                address: Some("10.253.0.9"),
                live: Some(&initial_live),
                old: None,
                artifact: None,
            },
            now,
        )
        .await
        .unwrap();
        let route = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "prod".into(),
                instance_id: Some(id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route, "active", now).await.unwrap();

        let _http = laravel::http::client::fake().with(
            "api.github.com/repos/a/shop/git/ref/heads/main",
            json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": commit_a}}),
        );
        agent.hold_kind(action::INSTANCE_DEPLOY);
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op_id = res["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_DEPLOY)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(reached(), "first Hub never sent instance.deploy");
        (op_id, id)
    }));
    // Hub stops; a new commit `commit_b` is pushed to `main` before the restart.
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        let http = laravel::http::client::fake().with(
            "api.github.com/repos/a/shop/git/ref/heads/main",
            json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": commit_b}}),
        );
        operations::resume(&s).await.unwrap();
        let done = finished(&s, &op_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        // Resume must use the commit recorded for the Operation, never re-reading branch HEAD.
        http.assert_nothing_sent();
        assert_eq!(done["result"]["commit"], commit_a);
        let history = db::deployments::for_instance(instance_id).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].commit.as_deref(), Some(commit_a.as_str()));
        let runs = agent.runs();
        let deploy_commits: Vec<&str> = runs
            .iter()
            .filter(|r| r.kind == action::INSTANCE_DEPLOY)
            .map(|r| r.params["commit"].as_str().unwrap())
            .collect();
        assert!(!deploy_commits.is_empty());
        assert!(
            deploy_commits.iter().all(|c| *c == commit_a),
            "resumed deploy switched commits: {deploy_commits:?}"
        );
    }));
}

/// Node `lone` (10.0.0.9: vpn), online with the agent's seal key.
async fn lone(agent: &Agent) {
    let now = Utc::now();
    db::insert_node("lone", "10.0.0.9", &[], now).await.unwrap();
    db::set_role("lone", "vpn", "active", now).await.unwrap();
    db::record_seal_key("lone", &agent.seal_key("lone"))
        .await
        .unwrap();
    crate::presence::test_seen("lone", "0.1.0", now)
        .await
        .unwrap();
}

/// A role install the restart cut off ends `operation.interrupted`, and the role it held `pending` turns `failed`, so
/// `role add` runs again.
#[test]
fn a_role_add_at_a_restart_ends_interrupted_and_fails_its_role() {
    interrupted_during(
        async |agent| {
            lone(agent).await;
            (
                Method::POST,
                "/api/v1/nodes/lone/roles".into(),
                Some(json!({"role": "app-prod"})),
            )
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROLE_ADD).len(), 1);
            let role = db::get_role("lone", "app-prod").await.unwrap().unwrap();
            assert_eq!(role.status, "failed");
        },
    );
}

/// A rename of the Hub's role the restart cut off leaves the node the one name it had, `active` or `failed`, so the next
/// converge orders that name alone.
#[test]
fn a_hub_role_rename_at_a_restart_keeps_one_name() {
    for held in ["active", "failed"] {
        interrupted_during(
            async |agent| {
                lone(agent).await;
                db::set_role("lone", orbit_proto::LEGACY_HUB_ROLE, held, Utc::now())
                    .await
                    .unwrap();
                (
                    Method::POST,
                    "/api/v1/nodes/lone/roles".into(),
                    Some(json!({"role": "hub"})),
                )
            },
            async |_, runs| {
                assert_eq!(of(&runs, action::ROLE_ADD).len(), 1);
                let node = db::get_node("lone").await.unwrap().unwrap();
                let mut ordered = operations::converge::Target::of(&node, None).roles;
                ordered.retain(|(role, _)| orbit_proto::is_hub_role(role));
                assert_eq!(
                    ordered,
                    [(orbit_proto::LEGACY_HUB_ROLE.to_owned(), held.to_owned())]
                );
            },
        );
    }
}

/// A database create the restart cut off ends `operation.interrupted`; the database it held `pending` turns `failed`,
/// so its destroy or a new create is admitted.
#[test]
fn a_database_create_at_a_restart_ends_interrupted_and_fails_its_database() {
    interrupted_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"slug": "blog", "server": "pg"});
            (
                Method::POST,
                "/api/v1/database-connections".into(),
                Some(body),
            )
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::DATABASE_CREATE).len(), 1);
            let d = ddb::get_database("blog").await.unwrap().unwrap();
            assert_eq!(d.status, "failed");
        },
    );
}

/// A short Operation's secret lives only in its task: the database never holds it, not even encrypted, so a restart
/// leaves nothing to resume with. The login's password reached the agent once; the Operation ends interrupted and
/// records no login.
#[test]
fn a_short_operation_keeps_its_secret_out_of_the_database() {
    const SECRET: &str = "reader-secret-4711";
    interrupted_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"username": "reader", "password": SECRET});
            (
                Method::POST,
                "/api/v1/database-connections/shop/users".into(),
                Some(body),
            )
        },
        async |_, runs| {
            let sent = of(&runs, action::DATABASE_USER_CREATE);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["password"], SECRET);
            let tables: i64 = db::sql(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('operation_secrets', 'operation_plans')",
            )
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
            assert_eq!(tables, 0);
            let d = ddb::get_database("shop").await.unwrap().unwrap();
            assert!(ddb::list_users(d.id).await.unwrap().is_empty());
            // The login may exist on the server: the database keeps its reservation.
            assert_eq!(
                ddb::username_reserved_by(d.server_id, "reader")
                    .await
                    .unwrap(),
                Some(d.id)
            );
            assert_operations_hold_none_of(&[SECRET]).await;
        },
    );
}

/// One Hub restart in the middle of a `node:role:relocate` from `src` to `dst`.
struct RelocateInterrupt {
    role: &'static str,
    /// The agent holds receipts from the Nth order of this kind on: the first Hub stops there.
    held: (&'static str, usize),
    /// The step the relocation recorded last before the Hub stopped.
    recorded: &'static str,
    /// A later step it had not recorded yet.
    unrecorded: &'static str,
    /// Whether the target fails before the cutover, so the resumed job finishes a rollback.
    rollback: bool,
    /// Every order the agent carried out, once each and in order, as `<node> <order id without the Operation id>`;
    /// `{instance}` stands for the attached Instance's id.
    orders: &'static [&'static str],
}

impl RelocateInterrupt {
    fn label(&self) -> String {
        let (kind, nth) = self.held;
        format!("{} relocate held at {kind} #{nth}", self.role)
    }
}

const WEBSOCKET_MOVED: &[&str] = &[
    "dst role.add.websocket",
    "dst websocket.listener.role-websocket",
    "apps instance.connection-environment.switch-{instance}",
    "src role.remove.retire-source",
];
const WEBSOCKET_ROLLED_BACK: &[&str] = &[
    "dst role.add.websocket",
    "dst websocket.listener.role-websocket",
    "dst role.remove.rollback-target",
];
const INGRESS_MOVED: &[&str] = &[
    "dst role.add.ingress",
    "dst route.caddy-change.publish",
    "dst route.ingress-watch.watch",
    "dst route.caddy-change.unmark-target",
    "src route.caddy-change.unpublish-source",
    "src role.remove.retire-source",
];
const INGRESS_ROLLED_BACK: &[&str] = &[
    "dst role.add.ingress",
    "dst route.caddy-change.publish",
    "dst route.ingress-watch.watch",
    "dst route.caddy-change.unpublish-target",
    "dst role.remove.rollback-target",
];

/// Seeds a relocation of `role` from online `src` (10.0.0.10) to online, role-free `dst` at `target`. A websocket
/// relocation also gets online `apps` with an Instance attached to app `chat` on `src`'s Reverb; an ingress
/// relocation gets one public Route on `src` at `domain`.
async fn relocation_fleet(agent: &Agent, role: &str, target: &str, domain: &str) {
    let now = Utc::now();
    for (node, host, roles) in [
        ("src", "10.0.0.10", &[role][..]),
        ("dst", target, &[][..]),
        ("apps", "10.0.0.12", &["app-dev"][..]),
    ] {
        if node == "apps" && role != "websocket" {
            continue;
        }
        db::insert_node(node, host, &[], now).await.unwrap();
        for role in roles {
            db::set_role(node, role, "active", now).await.unwrap();
        }
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
    if role == "websocket" {
        let instance =
            orbit_hub_test_support::instance_on("apps", "shop", "laravel-app", idb::status::ACTIVE)
                .await;
        let registry = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "src".into(),
            epoch: registry.epoch,
            revision: registry.revision,
            address: "10.0.0.10".into(),
            bridge_address: None,
            applied_at: now,
        })
        .await
        .unwrap();
        wdb::create("chat", "chat-id", "chat-key", "chat-secret", now)
            .await
            .unwrap()
            .unwrap();
        let chat = wdb::get("chat").await.unwrap().unwrap();
        wdb::set_target(instance, chat.id, now).await.unwrap();
    } else {
        let route = rdb::insert(
            &rdb::NewRoute {
                domain: domain.into(),
                publication: "public".into(),
                node: "src".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.0.0.20:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route, "active", now).await.unwrap();
    }
}

/// A Hub restart after each step a `websocket` or `ingress` relocation records, forward and in its rollback: the
/// restarted Hub retakes both nodes, sends the order it was waiting on again under the same id, carries out every
/// other order once and in order, and ends with the role on exactly one node.
#[test]
fn relocate_resumes_cleanly_after_prepare_cutover_and_rollback_interrupts() {
    let cases = [
        // Prepare: the target is taking the role.
        RelocateInterrupt {
            role: "websocket",
            held: (action::ROLE_ADD, 1),
            recorded: "target.preparing",
            unrecorded: "cutover",
            rollback: false,
            orders: WEBSOCKET_MOVED,
        },
        RelocateInterrupt {
            role: "websocket",
            held: (action::WEBSOCKET_LISTENER, 1),
            recorded: "target.preparing",
            unrecorded: "cutover",
            rollback: false,
            orders: WEBSOCKET_MOVED,
        },
        RelocateInterrupt {
            role: "websocket",
            held: (action::INSTANCE_CONNECTION_ENVIRONMENT, 1),
            recorded: "instance.1.binding",
            unrecorded: "cutover",
            rollback: false,
            orders: WEBSOCKET_MOVED,
        },
        // Post-cutover retirement of the source.
        RelocateInterrupt {
            role: "websocket",
            held: (action::ROLE_REMOVE, 1),
            recorded: "cutover",
            unrecorded: "source.removed",
            rollback: false,
            orders: WEBSOCKET_MOVED,
        },
        // Rollback: the target's listener failed.
        RelocateInterrupt {
            role: "websocket",
            held: (action::ROLE_REMOVE, 1),
            recorded: "target.rollback",
            unrecorded: "cutover",
            rollback: true,
            orders: WEBSOCKET_ROLLED_BACK,
        },
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROLE_ADD, 1),
            recorded: "target.preparing",
            unrecorded: "target.publishing",
            rollback: false,
            orders: INGRESS_MOVED,
        },
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROUTE_CADDY_CHANGE, 1),
            recorded: "target.publishing",
            unrecorded: "cutover",
            rollback: false,
            orders: INGRESS_MOVED,
        },
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROUTE_INGRESS_WATCH, 1),
            recorded: "target.publishing",
            unrecorded: "cutover",
            rollback: false,
            orders: INGRESS_MOVED,
        },
        // Post-cutover withdrawal: the target drops its marks, then the source withdraws the moved sites.
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROUTE_CADDY_CHANGE, 2),
            recorded: "cutover",
            unrecorded: "source.withdrawn",
            rollback: false,
            orders: INGRESS_MOVED,
        },
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROUTE_CADDY_CHANGE, 3),
            recorded: "cutover",
            unrecorded: "source.withdrawn",
            rollback: false,
            orders: INGRESS_MOVED,
        },
        // Post-cutover retirement of the source.
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROLE_REMOVE, 1),
            recorded: "source.withdrawn",
            unrecorded: "source.removed",
            rollback: false,
            orders: INGRESS_MOVED,
        },
        // Rollback: DNS never named the target. First the target unpublishes, then it drops the role.
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROUTE_CADDY_CHANGE, 2),
            recorded: "target.rollback",
            unrecorded: "cutover",
            rollback: true,
            orders: INGRESS_ROLLED_BACK,
        },
        RelocateInterrupt {
            role: "ingress",
            held: (action::ROLE_REMOVE, 1),
            recorded: "target.rollback",
            unrecorded: "cutover",
            rollback: true,
            orders: INGRESS_ROLLED_BACK,
        },
    ];
    for case in &cases {
        let label = case.label();
        let label = label.as_str();
        let role = case.role;
        let target = if case.rollback && role == "websocket" {
            UNREACHABLE_LISTENER
        } else {
            "10.0.0.11"
        };
        let domain = if case.rollback {
            UNMOVED_DOMAIN
        } else {
            "shop.example.test"
        };
        restart(
            if case.rollback {
                After::RolledBack
            } else {
                After::Resumed
            },
            Some(case.held),
            async |agent, _| {
                relocation_fleet(agent, role, target, domain).await;
                (
                    Method::POST,
                    format!("/api/v1/nodes/dst/roles/{role}/relocate"),
                    Some(json!({"force": true})),
                )
            },
            async |_| {
                // Presence lives in each Hub's memory: the restarted one hears the nodes again.
                for node in ["src", "dst", "apps"] {
                    crate::presence::test_seen(node, "0.1.0", Utc::now())
                        .await
                        .unwrap();
                }
                let filter = db::OperationFilter {
                    kind: Some(operations::relocate::KIND),
                    ..Default::default()
                };
                let (_, op) = db::list_operations(&filter, 1).await.unwrap().remove(0);
                assert!(
                    db::operation_step(op.id, case.recorded)
                        .await
                        .unwrap()
                        .is_some(),
                    "{label}: {} was not recorded",
                    case.recorded
                );
                assert!(
                    db::operation_step(op.id, case.unrecorded)
                        .await
                        .unwrap()
                        .is_none(),
                    "{label}: {} was recorded early",
                    case.unrecorded
                );
            },
            async |done, runs| {
                let id = done["id"].as_str().unwrap();
                let instance: i64 = db::sql("SELECT COALESCE(MAX(id), 0) FROM instances")
                    .unwrap()
                    .scalar()
                    .await
                    .unwrap()
                    .unwrap();
                let ran: Vec<String> = runs
                    .iter()
                    .map(|r| {
                        let order = r.order.strip_prefix(&format!("{id}.")).unwrap_or(&r.order);
                        format!("{} {order}", r.node)
                    })
                    .collect();
                let expected: Vec<String> = case
                    .orders
                    .iter()
                    .map(|o| o.replace("{instance}", &instance.to_string()))
                    .collect();
                assert_eq!(ran, expected, "{label}");
                let (holder, free) = if case.rollback {
                    ("src", "dst")
                } else {
                    ("dst", "src")
                };
                assert_eq!(
                    db::get_role(holder, role).await.unwrap().unwrap().status,
                    "active",
                    "{label}"
                );
                assert!(db::get_role(free, role).await.unwrap().is_none(), "{label}");
                if case.rollback {
                    let error = done["error"].as_str().unwrap_or_default();
                    let expected = if role == "websocket" {
                        "the registry did not reach Reverb"
                    } else {
                        "DNS still names the source"
                    };
                    assert!(error.contains(expected), "{label}: {done}");
                    assert!(!error.contains("Target cleanup failed"), "{label}: {done}");
                } else {
                    assert_eq!(done["result"]["role"], role, "{label}: {done}");
                    assert_eq!(done["result"]["to"], "dst", "{label}: {done}");
                }
                if role == "ingress" {
                    let route = rdb::on_node(holder).await.unwrap();
                    assert_eq!(route.len(), 1, "{label}");
                    assert!(rdb::on_node(free).await.unwrap().is_empty(), "{label}");
                } else {
                    let stored = db::get_operation(id.parse().unwrap())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(stored.input["instance_ids"], json!([instance]), "{label}");
                    if !case.rollback {
                        assert!(wdb::node_record("src").await.unwrap().is_none(), "{label}");
                    }
                }
            },
        );
    }
}

/// A Hub restart while an `app-dev` relocation prepares the target, moves its first or second Instance (before and
/// after that Instance's own cutover), and retires the source: the restarted Hub goes on with the Instance it was
/// moving under the same order ids, moves every Instance once and in order, and ends with all of them and the role on
/// the target.
#[test]
fn relocate_resumes_cleanly_while_app_dev_instances_move() {
    let cases = [
        // Before the target's cutover.
        (action::ROLE_ADD, 1),
        // The first Instance before its cutover, then after it (its old container's cleanup).
        (action::INSTANCE_TRANSFER_IMPORT, 1),
        (action::INSTANCE_DESTROY, 1),
        // The second Instance before and after its cutover.
        (action::INSTANCE_WAKE, 2),
        (action::INSTANCE_DESTROY, 2),
        // The source's retirement.
        (action::ROLE_REMOVE, 1),
    ];
    for held in cases {
        let label = format!("{} #{}", held.0, held.1);
        restart(
            After::Resumed,
            Some(held),
            async |agent, _| {
                let now = Utc::now();
                for (node, host) in [("src", "10.0.0.10"), ("dst", "10.0.0.11")] {
                    db::insert_node(node, host, &[], now).await.unwrap();
                    db::record_seal_key(node, &agent.seal_key(node))
                        .await
                        .unwrap();
                    crate::presence::test_seen(node, "0.1.0", now)
                        .await
                        .unwrap();
                }
                db::set_role("src", "app-dev", "active", now).await.unwrap();
                for slug in ["shop", "blog"] {
                    orbit_hub_test_support::instance_on(
                        "src",
                        slug,
                        "laravel-app",
                        idb::status::ACTIVE,
                    )
                    .await;
                }
                (
                    Method::POST,
                    "/api/v1/nodes/dst/roles/app-dev/relocate".into(),
                    Some(json!({"force": true})),
                )
            },
            async |_| {
                for node in ["src", "dst"] {
                    crate::presence::test_seen(node, "0.1.0", Utc::now())
                        .await
                        .unwrap();
                }
            },
            async |done, runs| {
                assert_eq!(done["result"]["to"], "dst", "{label}: {done}");
                for id in [1, 2] {
                    assert_eq!(idb::get(id).await.unwrap().unwrap().node, "dst", "{label}");
                }
                assert_eq!(
                    db::get_role("dst", "app-dev")
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                    "active",
                    "{label}"
                );
                assert!(
                    db::get_role("src", "app-dev").await.unwrap().is_none(),
                    "{label}"
                );
                let exports: Vec<&str> = runs
                    .iter()
                    .filter(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
                    .map(|r| r.order.rsplit('.').next().unwrap())
                    .collect();
                assert_eq!(exports, ["i1-export", "i2-export"], "{label}");
            },
        );
    }
}

/// A Hub restart while an `app-prod` relocation prepares the target, moves its first or second production Instance,
/// and retires the source: the restarted Hub goes on with the Instance it was moving under the same order ids and
/// its recorded transfer plan, moves every Instance once and in order, and ends with all of them and the role on the
/// target.
#[test]
fn relocate_resumes_cleanly_while_app_prod_instances_move() {
    const LIVE: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "0000000000000000000000000000000000000000";
    let cases = [
        // Before the target's cutover.
        (action::ROLE_ADD, 1),
        // The first Instance's import, then the second Instance's export.
        (action::INSTANCE_TRANSFER_IMPORT, 1),
        (action::INSTANCE_TRANSFER_EXPORT, 2),
        // The second Instance's import.
        (action::INSTANCE_TRANSFER_IMPORT, 2),
        // The source's retirement.
        (action::ROLE_REMOVE, 1),
    ];
    for held in cases {
        let label = format!("{} #{}", held.0, held.1);
        restart(
            After::Resumed,
            Some(held),
            async |agent, _| {
                let now = Utc::now();
                for (node, host) in [("src", "10.0.0.10"), ("dst", "10.0.0.11")] {
                    db::insert_node(node, host, &[], now).await.unwrap();
                    db::record_seal_key(node, &agent.seal_key(node))
                        .await
                        .unwrap();
                    crate::presence::test_seen(node, "0.1.0", now)
                        .await
                        .unwrap();
                }
                db::set_role("src", "app-prod", "active", now)
                    .await
                    .unwrap();
                let artifact = format!("sha256:{}", "c".repeat(64));
                for slug in ["shop", "blog"] {
                    let id = orbit_hub_test_support::instance_on(
                        "src",
                        slug,
                        "laravel-app",
                        idb::status::ACTIVE,
                    )
                    .await;
                    idb::set_production(id, id, "main", LIVE, now)
                        .await
                        .unwrap();
                    idb::set_release(
                        id,
                        &idb::Release {
                            container: Some("instance-1-111111111111"),
                            address: Some("10.253.0.9"),
                            live: Some(LIVE),
                            old: Some(OLD),
                            artifact: Some(&artifact),
                        },
                        now,
                    )
                    .await
                    .unwrap();
                    let route = rdb::insert(
                        &rdb::NewRoute {
                            domain: format!("{slug}.example.com"),
                            publication: "public".into(),
                            node: "src".into(),
                            instance_id: Some(id),
                            web_root: None,
                            upstream: None,
                        },
                        now,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    rdb::set_status(route, "active", now).await.unwrap();
                }
                (
                    Method::POST,
                    "/api/v1/nodes/dst/roles/app-prod/relocate".into(),
                    Some(json!({"force": true})),
                )
            },
            async |_| {
                for node in ["src", "dst"] {
                    crate::presence::test_seen(node, "0.1.0", Utc::now())
                        .await
                        .unwrap();
                }
            },
            async |done, runs| {
                assert_eq!(done["result"]["to"], "dst", "{label}: {done}");
                for id in [1, 2] {
                    assert_eq!(idb::get(id).await.unwrap().unwrap().node, "dst", "{label}");
                }
                assert_eq!(
                    db::get_role("dst", "app-prod")
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                    "active",
                    "{label}"
                );
                assert!(
                    db::get_role("src", "app-prod").await.unwrap().is_none(),
                    "{label}"
                );
                let exports: Vec<&str> = runs
                    .iter()
                    .filter(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
                    .map(|r| r.order.rsplit('.').next().unwrap())
                    .collect();
                assert_eq!(exports, ["i1-export", "i2-export"], "{label}");
            },
        );
    }
}

/// A Hub restarts while a relocation moves its first Instance, whose export went over NATS. Both nodes are ready for the
/// bulk lane by then, and the target has no address to read from the source at. The Instance under way still arrives. The
/// next one's transfer begins in the resumed job and is refused before its export, so that Instance keeps serving.
#[test]
fn a_resumed_relocation_stops_no_instance_that_has_no_path() {
    const LIVE: &str = "1111111111111111111111111111111111111111";
    for (role, held) in [
        ("app-dev", action::INSTANCE_TRANSFER_EXPORT),
        ("app-prod", action::INSTANCE_TRANSFER_EXPORT),
        ("app-dev", action::INSTANCE_TRANSFER_IMPORT),
    ] {
        let label = format!("{role} during {held}");
        restart(
            After::RolledBack,
            Some((held, 1)),
            async |agent, _| {
                let now = Utc::now();
                for (node, host) in [("src", "10.0.0.10"), ("dst", "10.0.0.11")] {
                    db::insert_node(node, host, &[], now).await.unwrap();
                    db::record_seal_key(node, &agent.seal_key(node))
                        .await
                        .unwrap();
                    crate::presence::test_seen(node, "0.1.0", now)
                        .await
                        .unwrap();
                }
                db::set_role("src", role, "active", now).await.unwrap();
                let artifact = format!("sha256:{}", "c".repeat(64));
                for slug in ["shop", "blog"] {
                    let id = orbit_hub_test_support::instance_on(
                        "src",
                        slug,
                        "laravel-app",
                        idb::status::ACTIVE,
                    )
                    .await;
                    if role == "app-prod" {
                        idb::set_production(id, id, "main", LIVE, now)
                            .await
                            .unwrap();
                        let release = idb::Release {
                            container: Some("instance-1-111111111111"),
                            address: Some("10.253.0.9"),
                            live: Some(LIVE),
                            old: None,
                            artifact: Some(&artifact),
                        };
                        idb::set_release(id, &release, now).await.unwrap();
                        let route = rdb::NewRoute {
                            domain: format!("{slug}.example.com"),
                            publication: "public".into(),
                            node: "src".into(),
                            instance_id: Some(id),
                            web_root: None,
                            upstream: None,
                        };
                        let route = rdb::insert(&route, now).await.unwrap().unwrap();
                        rdb::set_status(route, "active", now).await.unwrap();
                    }
                }
                (
                    Method::POST,
                    format!("/api/v1/nodes/dst/roles/{role}/relocate"),
                    Some(json!({"force": true})),
                )
            },
            async |state| {
                for node in ["src", "dst"] {
                    crate::presence::test_seen(node, "0.1.0", Utc::now())
                        .await
                        .unwrap();
                }
                crate::bulk::test_ready(state, &["src", "dst"]).await;
                db::sql(
                    "UPDATE nodes SET host = '203.0.113.7', wireguard_ip = NULL, lan_ip = NULL WHERE name = 'src'",
                )
                .unwrap()
                .statement()
                .await
                .unwrap();
            },
            async |done, runs| {
                assert_eq!(
                    done["error_code"], "role.relocate_incomplete",
                    "{label}: {done}"
                );
                assert!(
                    done["error"].as_str().unwrap().contains("bulk.no_path"),
                    "{label}: {done}"
                );
                for (id, node) in [(1, "dst"), (2, "src")] {
                    assert_eq!(idb::get(id).await.unwrap().unwrap().node, node, "{label}");
                }
                let exports: Vec<&str> = runs
                    .iter()
                    .filter(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
                    .map(|r| r.order.rsplit('.').next().unwrap())
                    .collect();
                assert_eq!(exports, ["i1-export"], "{label}");
                assert!(!runs.iter().any(|r| r.kind.starts_with("bulk.")), "{label}");
            },
        );
    }
}

/// Every order a `vpn` relocation carries out, once each and in order, as `<node> <order id without the Operation id>`.
const VPN_MOVED: &[&str] = &[
    "dst hub-switch.prepare.stage-dst",
    "src hub-switch.prepare.stage-src",
    "peer hub-switch.prepare.stage-peer",
    "src vpn.hub-fence.fence-hub",
    "dst hub-switch.execute.switch-dst",
    "src hub-switch.execute.switch-src",
    "peer hub-switch.execute.switch-peer",
    "dst hub-switch.execute.reach-dst",
    "src hub-switch.execute.reach-src",
    "peer hub-switch.execute.reach-peer",
    "dst vpn.hub-handshakes.handshakes-0",
    "dst role.add.vpn",
    "dst hub-switch.confirm.confirm-dst",
    "src hub-switch.confirm.confirm-src",
    "peer hub-switch.confirm.confirm-peer",
    "src vpn.hub-retire.retire-hub",
];

/// A Hub restart while a `vpn` relocation stages, fences, switches, verifies, records the role on the target,
/// confirms and retires the old hub: the restarted Hub sends the order it waited on again under the same id (the
/// staged switches keep their deadline), carries out every other order once and in order, never removes a role, and
/// ends with one active hub on the target and `dns` still on the source.
#[test]
fn relocate_resumes_cleanly_while_the_vpn_hub_moves() {
    let cases = [
        (action::HUB_SWITCH_PREPARE, 2),
        (action::VPN_HUB_FENCE, 1),
        (action::HUB_SWITCH_EXECUTE, 2),
        (action::HUB_SWITCH_EXECUTE, 5),
        (action::VPN_HUB_HANDSHAKES, 1),
        (action::ROLE_ADD, 1),
        (action::HUB_SWITCH_CONFIRM, 2),
        (action::VPN_HUB_RETIRE, 1),
    ];
    for held in cases {
        let label = format!("{} #{}", held.0, held.1);
        restart(
            After::Resumed,
            Some(held),
            async |agent, _| {
                let now = Utc::now();
                for (node, host, wireguard, key) in [
                    ("src", "10.0.0.10", "10.44.0.1", VPN_SRC_KEY),
                    ("dst", "10.0.0.11", "10.44.0.5", VPN_DST_KEY),
                    ("peer", "10.0.0.12", "10.44.0.6", VPN_PEER_KEY),
                ] {
                    db::insert_node(node, host, &[], now).await.unwrap();
                    db::record_seal_key(node, &agent.seal_key(node))
                        .await
                        .unwrap();
                    crate::presence::test_seen(node, "0.1.0", now)
                        .await
                        .unwrap();
                    db::vpn::set_wireguard_ip(node, Some(wireguard.parse().unwrap()))
                        .await
                        .unwrap();
                    db::node_settings::set_wireguard_key(node, key)
                        .await
                        .unwrap();
                }
                for role in ["vpn", "dns"] {
                    db::set_role("src", role, "active", now).await.unwrap();
                }
                db::vpn::set_settings(
                    &db::vpn::Settings {
                        address: "10.44.0.1/24".into(),
                        listen_port: 51820,
                        endpoint: None,
                        domain: "orbit.test".into(),
                        hub_node: Some("src".into()),
                        imported_domains: vec![],
                        zone_digest: None,
                        applied_input: None,
                        peer_policy: None,
                        converged_at: None,
                    },
                    now,
                )
                .await
                .unwrap();
                db::vpn::set_converged(&"a".repeat(64), "input", now)
                    .await
                    .unwrap();
                (
                    Method::POST,
                    "/api/v1/nodes/dst/roles/vpn/relocate".into(),
                    Some(json!({"force": true})),
                )
            },
            async |_| {
                for node in ["src", "dst", "peer"] {
                    crate::presence::test_seen(node, "0.1.0", Utc::now())
                        .await
                        .unwrap();
                }
            },
            async |done, runs| {
                let id = done["id"].as_str().unwrap();
                let ran: Vec<String> = runs
                    .iter()
                    .map(|r| {
                        let order = r.order.strip_prefix(&format!("{id}.")).unwrap_or(&r.order);
                        format!("{} {order}", r.node)
                    })
                    .collect();
                assert_eq!(ran, VPN_MOVED, "{label}");
                let deadlines: Vec<&Value> = runs
                    .iter()
                    .filter(|r| r.kind == action::HUB_SWITCH_PREPARE)
                    .map(|r| &r.params["deadline"])
                    .collect();
                assert!(deadlines.windows(2).all(|w| w[0] == w[1]), "{label}");
                assert_eq!(
                    db::get_role("dst", "vpn").await.unwrap().unwrap().status,
                    "active",
                    "{label}"
                );
                assert!(
                    db::get_role("src", "vpn").await.unwrap().is_none(),
                    "{label}"
                );
                assert_eq!(
                    db::get_role("src", "dns").await.unwrap().unwrap().status,
                    "active",
                    "{label}"
                );
                assert_eq!(db::vpn::active_hubs().await.unwrap(), 1, "{label}");
                let settings = db::vpn::settings().await.unwrap().unwrap();
                assert_eq!(settings.hub_node.as_deref(), Some("dst"), "{label}");
                assert_eq!(settings.address, "10.44.0.5/24", "{label}");
            },
        );
    }
}
