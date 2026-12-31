//! End-to-end fake-agent integration tests for split worker/web production Instances:
//! clone, 4-stage Btrfs deploy (with 2 GiB web host admission, dual runtime converge, &
//! SSR/Nightwatch LAN bridging), web deploy failure recovery (`abort_candidate`), paired
//! zero-transfer rollback, dual-node `env:sync`, dual-node attachments, and dual-node destroy.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use crate::api::instances::tests::instance_on;
use crate::api::tests::{call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{
    self, databases as ddb,
    instances::{self as idb, status},
    processes::{self as pdb, NewProcess},
    schedules as sdb,
};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const WORKER_LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 6, 10);
const WEB_LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 6, 12);
const COMMIT_1: &str = "1111111111111111111111111111111111111111";
const COMMIT_2: &str = "2222222222222222222222222222222222222222";
const COMMIT_3: &str = "3333333333333333333333333333333333333333";

#[derive(Clone, Default)]
enum SplitWebFailure {
    #[default]
    None,
    /// Web fails before switching traffic (live stays on previous commit).
    BeforeSwitch { action: String, commit: String },
    /// Web commits traffic to `commit` and then fails (e.g. required `after_activation` step).
    AfterSwitch { action: String, commit: String },
    /// Web fails AND subsequent web `INSTANCE_RELEASE_READ` fails (web node unreachable).
    Unreachable { action: String, commit: String },
}

#[derive(Default)]
struct SplitFakeConfig {
    web_failure: SplitWebFailure,
    fail_worker_activate_commit: Option<String>,
    /// How many of the next settlements get lost.
    lost_settlements: usize,
    /// How many of the next reads of the web node fail once a settlement got lost.
    failed_readbacks: usize,
    /// How many of the next changes of the worker's access get no answer.
    lost_worker_access: Option<&'static AtomicUsize>,
    /// The agent of the worker does not say what its old release exposes.
    earlier_worker: bool,
}

#[derive(Default)]
struct SplitFakeState {
    web_live: Option<String>,
    web_old: Option<String>,
    worker_live: Option<String>,
    worker_old: Option<String>,
    worker_exposed_by_commit: HashMap<String, Value>,
    config: SplitFakeConfig,
    web_unreachable_now: bool,
}

fn make_split_agent_with(config: SplitFakeConfig) -> Arc<Agent> {
    let shared = Arc::new(Mutex::new(SplitFakeState {
        config,
        ..Default::default()
    }));
    Agent::new_with_node(move |node, kind, params| {
        let mut st = shared.lock().expect("split fake state");
        match kind {
            action::INSTANCE_SOURCE_READ => Ok(json!({
                "branch": "main",
                "commit": COMMIT_1,
                "dirty": false,
            })),
            action::INSTANCE_CREATE => Ok(json!({
                "volume": format!("instance-{}-shared", params["instance_id"]),
                "folder": format!("/var/lib/orbit/production/{}", params["instance_id"]),
            })),
            action::INSTANCE_CAPACITY_READ => {
                if node == "web" {
                    // Simulate a 2 GiB web node with 808 MiB MemAvailable and (when a live
                    // release is running) a 160 MiB resident live container + 64 MiB reclaimable
                    // file cache on a 5 GiB release pool. Full build admission (`need_build`)
                    // rejects this host, while `need_web` admits it cleanly!
                    let live_mem = st.web_live.as_ref().map(|_| {
                        json!({
                            "current": 224 * MIB,
                            "active_file": 40 * MIB,
                            "inactive_file": 24 * MIB,
                            "swap": 0,
                        })
                    });
                    Ok(json!({
                        "mem_available": 808 * MIB,
                        "pool": {"total": 5 * GIB, "used": 2 * GIB},
                        "preparation": null,
                        "live": live_mem,
                        "live_build_bytes": st.web_live.as_ref().map(|_| 256 * MIB),
                    }))
                } else {
                    Ok(json!({
                        "mem_available": 16 * GIB,
                        "pool": {"total": 100 * GIB, "used": 20 * GIB},
                        "preparation": null,
                        "live": null,
                        "live_build_bytes": null,
                    }))
                }
            }
            action::NODE_CONVERGE => Ok(json!({"roles": {"app-prod": {"status": "ok"}}})),
            action::INCUS_PEER_CLIENT_IDENTITY => Ok(json!({
                "certificate_pem": "-----BEGIN CERTIFICATE-----\nWORKER\n-----END CERTIFICATE-----\n",
                "fingerprint": "a".repeat(64),
            })),
            action::INCUS_PEER_TRUST_ENSURE => Ok(json!({
                "https_address": params["bind_address"],
                "server_cert_pem": "-----BEGIN CERTIFICATE-----\nWEB\n-----END CERTIFICATE-----\n",
                "server_cert_fingerprint": "b".repeat(64),
            })),
            action::INSTANCE_SPLIT_WORKER_PREPARE => {
                let commit = params["commit"].as_str().unwrap_or(COMMIT_1).to_owned();
                let id = params["instance_id"].as_u64().unwrap_or(1);
                st.worker_exposed_by_commit
                    .insert(commit.clone(), params["exposed_services"].clone());
                Ok(json!({
                    "container": format!("instance-{id}-{}", &commit[..12]),
                    "artifact": format!("sha256:{}", &commit[..12]),
                    "build_bytes": 128 * MIB,
                    "staging_volume": format!("workspace-stage-{id}"),
                    "snapshot": &commit[..12],
                    "exposed_services": params["exposed_services"],
                    "units": [{"name": "orbit-process-1-ssr.service", "running": true}],
                    "best_effort_failed": [],
                    "phases": {"build": {"state": "done", "seconds": 0.1}},
                }))
            }
            action::INSTANCE_SPLIT_WORKER_CUTOVER => {
                let phase = params["phase"].as_str().unwrap_or("");
                let commit = params["commit"].as_str().unwrap_or("").to_owned();
                match phase {
                    "quiesce_previous" => Ok(json!({
                        "previous_work": [
                            {"name": "orbit-process-1-horizon.service", "active": true, "enabled": true},
                            {"name": "orbit-schedule-1.timer", "active": true, "enabled": true}
                        ]
                    })),
                    "rollback_prepare" => {
                        let exposed = st
                            .worker_exposed_by_commit
                            .get(&commit)
                            .cloned()
                            .unwrap_or_else(|| json!([]));
                        Ok(json!({
                            "exposed_services": exposed,
                            "previous_work": [
                                {"name": "orbit-process-1-horizon.service", "active": true, "enabled": true}
                            ],
                            "units": [{"name": "orbit-process-1-ssr.service", "running": true}],
                        }))
                    }
                    "activate_candidate" => {
                        if st.config.fail_worker_activate_commit.as_deref() == Some(commit.as_str())
                        {
                            return Err(orbit_proto::ActionError::coded(
                                "deployment.not_ready",
                                "worker process failed to activate",
                            ));
                        }
                        let prev = st.worker_live.replace(commit.clone());
                        if prev.as_deref() != Some(commit.as_str()) {
                            st.worker_old = prev;
                        }
                        Ok(json!({
                            "live": st.worker_live,
                            "old": st.worker_old,
                            "units": params["units"],
                        }))
                    }
                    "abort_candidate" => Ok(json!({
                        "aborted": true,
                        "restored": st.worker_live,
                    })),
                    "settle_grants" if st.config.lost_settlements > 0 => {
                        st.config.lost_settlements -= 1;
                        Err(orbit_proto::ActionError::from("the worker did not answer"))
                    }
                    "settle_grants" => Ok(json!({"settled": params["live"]})),
                    other => Err(orbit_proto::ActionError::from(format!(
                        "unexpected cutover phase {other}"
                    ))),
                }
            }
            action::INSTANCE_SPLIT_WEB_DEPLOY => {
                let commit = params["commit"].as_str().unwrap_or(COMMIT_1).to_owned();
                let act = params["action"].as_str().unwrap_or("deploy");
                st.web_unreachable_now = false;
                match &st.config.web_failure {
                    SplitWebFailure::BeforeSwitch { action, commit: c }
                        if action == act && c == &commit =>
                    {
                        return Err(orbit_proto::ActionError::coded(
                            "deployment.not_ready",
                            "public HTTPS /up returned 502",
                        ));
                    }
                    SplitWebFailure::AfterSwitch { action, commit: c }
                        if action == act && c == &commit =>
                    {
                        let prev = st.web_live.replace(commit.clone());
                        if prev.as_deref() != Some(commit.as_str()) {
                            st.web_old = prev;
                        }
                        return Err(orbit_proto::ActionError::coded(
                            "deployment.step_failed",
                            "after_activation step 1 (cache-warm) failed",
                        ));
                    }
                    SplitWebFailure::Unreachable { action, commit: c }
                        if action == act && c == &commit =>
                    {
                        st.web_unreachable_now = true;
                        return Err(orbit_proto::ActionError::from("web node disconnected"));
                    }
                    _ => {}
                }
                let id = params["instance_id"].as_u64().unwrap_or(1);
                let prev = st.web_live.replace(commit.clone());
                if prev.as_deref() != Some(commit.as_str()) {
                    st.web_old = prev;
                }
                Ok(json!({
                    "action": params["action"],
                    "container": format!("instance-{id}-{}", &commit[..12]),
                    "address": "10.253.0.42",
                    "artifact": params["artifact"].as_str().unwrap_or("sha256:web"),
                    "build_bytes": params["build_bytes"].as_u64().unwrap_or(0),
                    "live": st.web_live,
                    "old": st.web_old,
                    "best_effort_failed": [],
                    "phases": {"switch": {"state": "done", "seconds": 0.1}},
                }))
            }
            action::INSTANCE_RELEASE_READ => {
                if node == "worker" || params.get("role").and_then(Value::as_str) == Some("worker")
                {
                    let exposed = st
                        .worker_live
                        .as_ref()
                        .and_then(|sha| st.worker_exposed_by_commit.get(sha).cloned())
                        .unwrap_or_else(|| json!([]));
                    let mut read = json!({
                        "live": st.worker_live,
                        "old": st.worker_old,
                        "artifact": st.worker_live.as_ref().map(|c| format!("sha256:{}", &c[..12])),
                        "exposed_services": exposed,
                        "old_exposed_services": st
                            .worker_old
                            .as_ref()
                            .and_then(|sha| st.worker_exposed_by_commit.get(sha).cloned())
                            .unwrap_or_else(|| json!([])),
                    });
                    if st.config.earlier_worker {
                        read.as_object_mut().unwrap().remove("old_exposed_services");
                    }
                    Ok(read)
                } else {
                    if st.config.lost_settlements == 0 && st.config.failed_readbacks > 0 {
                        st.config.failed_readbacks -= 1;
                        return Err(orbit_proto::ActionError::from("web readback timed out"));
                    }
                    if st.web_unreachable_now {
                        return Err(orbit_proto::ActionError::from("web readback timed out"));
                    }
                    Ok(json!({
                        "live": st.web_live,
                        "old": st.web_old,
                        "address": st.web_live.as_ref().map(|_| "10.253.0.42"),
                        "artifact": st.web_live.as_ref().map(|c| format!("sha256:{}", &c[..12])),
                    }))
                }
            }
            action::INSTANCE_RELEASE_ENVIRONMENT => {
                let restarted: Vec<String> = params["restart"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| {
                        Some(format!(
                            "orbit-process-{}-{}.service",
                            p["process_id"].as_i64()?,
                            p["name"].as_str()?
                        ))
                    })
                    .collect();
                let live = if node == "worker" {
                    st.worker_live.clone()
                } else {
                    st.web_live.clone()
                };
                Ok(json!({
                    "live": live,
                    "runtime": "refreshed",
                    "restarted": restarted,
                }))
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT
                if node == "worker"
                    && st.config.lost_worker_access.is_some_and(|lost| {
                        lost.try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                            .is_ok()
                    }) =>
            {
                Err(orbit_proto::ActionError::from("no answer in time"))
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT => Ok(json!({
                "environment": {
                    "status": "changed",
                    "written": ["DB_HOST"],
                    "added": [],
                    "kept": [],
                    "unchanged": [],
                    "removed": []
                },
                "access": {
                    "changed": true,
                    "acl": true,
                    "hosts": true,
                    "endpoints": params["access"]["endpoints"].as_array().map_or(0, Vec::len)
                },
                "restarted": [],
            })),
            action::INSTANCE_DESTROY => Ok(json!({
                "removed": [],
                "volume": format!("instance-{}-shared", params["instance_id"]),
                "phases": {"releases": if node == "web" {
                    json!({"state": "done", "seconds": 0.0, "ms": 1})
                } else {
                    // An older agent.
                    json!({"state": "done", "seconds": 0.2})
                }},
            })),
            _ => Ok(json!({"state": "active"})),
        }
    })
}

fn make_split_agent(fail_web_commit: Option<&str>) -> Arc<Agent> {
    let web_failure = match fail_web_commit {
        Some(commit) => SplitWebFailure::BeforeSwitch {
            action: "deploy".into(),
            commit: commit.to_owned(),
        },
        None => SplitWebFailure::None,
    };
    make_split_agent_with(SplitFakeConfig {
        web_failure,
        ..Default::default()
    })
}

fn record_runtime_converge<'a>(
    state: &'a crate::AppState,
    node: &'a str,
    _arriving: Option<&'a orbit_proto::runtimes::Selection>,
) -> futures::future::BoxFuture<'a, crate::operations::JobResult> {
    Box::pin(async move {
        let step = format!("runtimes-{node}");
        crate::operations::send_step(
            state,
            node,
            action::NODE_CONVERGE,
            &step,
            json!({"roles": ["app-prod"]}),
        )
        .await
    })
}

fn split_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
                .with_agent(make_split_agent(None)),
        );
        s.hooks.converge_runtimes = Some(record_runtime_converge);
    })
}

fn split_failing_web_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
                .with_agent(make_split_agent(Some(COMMIT_2))),
        );
    })
}

async fn setup_split_nodes(agent: &Agent) {
    let now = Utc::now();
    for (node, role, lan) in [
        ("dev", "app-dev", None),
        ("web", "app-prod", Some(WEB_LAN)),
        ("worker", "app-prod", Some(WORKER_LAN)),
    ] {
        db::insert_node(node, "h", &[], now).await.unwrap();
        db::set_role(node, role, "active", now).await.unwrap();
        if let Some(ip) = lan {
            db::node_settings::set_lan_ip(node, Some(ip)).await.unwrap();
        }
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
}

async fn setup_split_instance() -> i64 {
    let now = Utc::now();
    let id = instance_on("web", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_worker_node(id, Some("worker"), now).await.unwrap();
    idb::set_production(id, id, "main", COMMIT_1, now)
        .await
        .unwrap();
    let mut env = Map::new();
    env.insert("APP_ENV".into(), json!("production"));
    env.insert("INERTIA_SSR_URL".into(), json!("http://127.0.0.1:13920"));
    idb::set_environment(id, &env, now).await.unwrap();

    let route = db::routes::insert(
        &db::routes::NewRoute {
            domain: "shop.orbit".into(),
            publication: "private".into(),
            node: "web".into(),
            instance_id: Some(id),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(route, "active", now).await.unwrap();
    id
}

async fn add_split_processes(instance_id: i64) -> (i64, i64, i64) {
    let now = Utc::now();
    let make = |name: &str, command: Value| {
        let mut spec = Map::new();
        spec.insert("command".into(), command);
        NewProcess {
            node: "worker".into(),
            instance_id: Some(instance_id),
            project_process_id: None,
            name: name.into(),
            runtime: "systemd".into(),
            spec,
            desired_state: "running".into(),
        }
    };
    let horizon = pdb::insert_process(&make("horizon", json!(["php", "artisan", "horizon"])), now)
        .await
        .unwrap();
    let ssr = pdb::insert_process(
        &make("ssr", json!(["php", "artisan", "inertia:start-ssr"])),
        now,
    )
    .await
    .unwrap();
    let nw = pdb::insert_process(
        &make("nightwatch", json!(["php", "artisan", "nightwatch:agent"])),
        now,
    )
    .await
    .unwrap();
    for p in [&horizon, &ssr, &nw] {
        pdb::set_state(p.id, "active", Some("running"), Some("active"), now)
            .await
            .unwrap();
    }
    (horizon.id, ssr.id, nw.id)
}

fn find_runs<'a>(runs: &'a [Run], node: &str, kind: &str) -> Vec<&'a Run> {
    runs.iter()
        .filter(|r| r.node == node && r.kind == kind)
        .collect()
}

async fn wait_op(s: &orbit_hub_core::testing::TestState, accepted: &Value) -> Value {
    let id = accepted["data"]["id"].as_str().expect("operation id");
    finished(s, id).await
}

#[laravel::test(app = split_app)]
async fn split_clone_creates_both_nodes_keeps_route_on_web_and_schedules_on_worker(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let candidate_id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let candidate = idb::get(candidate_id).await.unwrap().unwrap();
    idb::set_container(
        candidate_id,
        "instance-1",
        "10.253.0.10",
        "main",
        COMMIT_1,
        Utc::now(),
    )
    .await
    .unwrap();
    sdb::save_project_schedule(
        &sdb::ProjectSchedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: candidate.project_id,
            name: "nightly".into(),
            environments: vec!["production".into()],
            target_kind: Default::default(),
            enabled: true,
            concurrency: Default::default(),
            spec: sdb::ProjectScheduleSpec::Command {
                calendar: "daily".into(),
                command: "php artisan schedule:run".into(),
                timeout_seconds: 60,
            },
            runs: Default::default(),
        },
        Utc::now(),
    )
    .await
    .unwrap();

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{candidate_id}/clone"),
        Some(json!({
            "node": "web",
            "worker_node": "worker",
            "name": "production",
            "domain": "shop.orbit"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    let worker_creates = find_runs(&runs, "worker", action::INSTANCE_CREATE);
    let web_creates = find_runs(&runs, "web", action::INSTANCE_CREATE);
    assert_eq!(
        worker_creates.len(),
        1,
        "worker must receive INSTANCE_CREATE"
    );
    assert_eq!(web_creates.len(), 1, "web must receive INSTANCE_CREATE");
    assert_eq!(worker_creates[0].params["flavor"], "production");
    assert_eq!(web_creates[0].params["flavor"], "production");

    let prod_id = op["result"]["instance_id"].as_i64().unwrap();
    let prod = idb::get(prod_id).await.unwrap().unwrap();
    assert_eq!(prod.node, "web");
    assert_eq!(prod.worker_node.as_deref(), Some("worker"));
    assert_eq!(prod.effective_worker_node(), "worker");

    let routes = db::routes::for_instance(prod_id).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].node, "web");
    assert_eq!(routes[0].status, "active");

    let schedules = sdb::for_instance(prod_id).await.unwrap();
    assert_eq!(schedules.len(), 1);
    assert_eq!(schedules[0].instance_id, Some(prod_id));
}

#[laravel::test(app = split_app)]
async fn split_deploy_orchestrates_dual_capacity_peer_trust_lan_bridging_and_slot_alternation(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let (_horizon_id, ssr_id, nw_id) = add_split_processes(id).await;

    // First deploy (COMMIT_1 -> Primary slot).
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    let seq: Vec<(&str, &str)> = runs
        .iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        seq,
        vec![
            ("worker", action::INSTANCE_CAPACITY_READ),
            ("web", action::INSTANCE_CAPACITY_READ),
            ("worker", action::NODE_CONVERGE),
            ("web", action::NODE_CONVERGE),
            ("worker", action::INCUS_PEER_CLIENT_IDENTITY),
            ("web", action::INCUS_PEER_TRUST_ENSURE),
            ("worker", action::INSTANCE_SPLIT_WORKER_PREPARE),
            ("worker", action::INSTANCE_SPLIT_WORKER_CUTOVER),
            ("web", action::INSTANCE_SPLIT_WEB_DEPLOY),
            ("worker", action::INSTANCE_SPLIT_WORKER_CUTOVER),
            ("web", action::INSTANCE_RELEASE_READ),
        ],
        "unexpected split deploy action sequence: {seq:?}"
    );

    // Peer trust coordinates.
    let trust = &runs[5].params;
    assert_eq!(trust["bind_address"], format!("{WEB_LAN}:8444"));
    assert_eq!(trust["peer_source_ip"], WORKER_LAN.to_string());
    assert_eq!(trust["client_name"], "orbit-peer-worker");

    // Worker prepare payload: SSR port 13920 parsed from INERTIA_SSR_URL + Nightwatch 2407.
    let wp = &runs[6].params;
    assert_eq!(
        wp["push_target"]["target_base_url"],
        format!("https://{WEB_LAN}:8444")
    );
    assert_eq!(wp["push_target"]["target_project"], "orbit-releases");
    assert_eq!(wp["push_target"]["target_pool"], "orbit-releases");
    assert!(
        wp["environment"]
            .as_str()
            .unwrap()
            .contains("INERTIA_SSR_URL=http://127.0.0.1:13920"),
        "worker env keeps original localhost SSR URL"
    );
    let exposed = wp["exposed_services"].as_array().unwrap();
    assert_eq!(exposed.len(), 2);
    let expected_ssr_port =
        crate::split_services::ssr_host_port(id, crate::split_services::ServiceSlot::Primary);
    let expected_nw_port = crate::split_services::nightwatch_host_port(
        id,
        crate::split_services::ServiceSlot::Primary,
    );
    assert_eq!(exposed[0]["kind"], "ssr");
    assert_eq!(exposed[0]["container_port"], 13_920);
    assert_eq!(exposed[0]["host_port"], expected_ssr_port);
    assert_eq!(exposed[0]["listen_ip"], WORKER_LAN.to_string());
    assert_eq!(exposed[0]["web_peer_ip"], WEB_LAN.to_string());
    assert_eq!(
        exposed[0]["unit_name"],
        format!("orbit-process-{ssr_id}-ssr.service")
    );
    assert_eq!(exposed[1]["kind"], "nightwatch");
    assert_eq!(exposed[1]["container_port"], 2_407);
    assert_eq!(exposed[1]["host_port"], expected_nw_port);
    assert_eq!(
        exposed[1]["unit_name"],
        format!("orbit-process-{nw_id}-nightwatch.service")
    );

    // Cutover phases: quiesce_previous before web deploy, activate_candidate after.
    assert_eq!(runs[7].params["phase"], "quiesce_previous");
    assert_eq!(runs[9].params["phase"], "activate_candidate");

    // Web deploy payload: hostname-based INERTIA_SSR_URL, bundle flag, timeout, Nightwatch IP:port,
    // plus Access endpoints and /etc/hosts entry.
    let wd = &runs[8].params;
    assert_eq!(wd["action"], "deploy");
    assert_eq!(wd["staging_volume"], format!("workspace-stage-{id}"));
    assert_eq!(wd["snapshot"], &COMMIT_1[..12]);
    let web_env_text = wd["environment"].as_str().unwrap();
    assert!(
        web_env_text.contains(&format!(
            "INERTIA_SSR_URL=http://worker-{id}.orbit:{expected_ssr_port}"
        )),
        "{web_env_text}"
    );
    assert!(
        web_env_text.contains("INERTIA_SSR_ENSURE_BUNDLE_EXISTS=false"),
        "{web_env_text}"
    );
    assert!(
        web_env_text.contains("INERTIA_SSR_TIMEOUT=2"),
        "{web_env_text}"
    );
    assert!(
        web_env_text.contains(&format!(
            "NIGHTWATCH_INGEST_URI={WORKER_LAN}:{expected_nw_port}"
        )),
        "{web_env_text}"
    );
    assert_eq!(
        wd["access"]["hosts"],
        json!([{"address": WORKER_LAN.to_string(), "name": format!("worker-{id}.orbit")}])
    );
    assert_eq!(
        wd["access"]["endpoints"],
        json!([
            {"address": WORKER_LAN.to_string(), "port": expected_ssr_port},
            {"address": WORKER_LAN.to_string(), "port": expected_nw_port}
        ])
    );

    // Final DB state.
    let updated = idb::get(id).await.unwrap().unwrap();
    assert_eq!(updated.release_live.as_deref(), Some(COMMIT_1));
    assert_eq!(updated.address.as_deref(), Some("10.253.0.42"));
    assert_eq!(
        updated.container.as_deref(),
        Some(format!("instance-{id}-{}", &COMMIT_1[..12]).as_str())
    );

    // Second deploy (COMMIT_2) runs while live web container holds 160 MiB on the 808 MiB
    // MemAvailable 2 GiB web host (proving need_web admission!) and alternates to Secondary slot!
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_2})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op2 = wait_op(&s, &body).await;
    assert_eq!(op2["status"], "succeeded", "{op2}");

    let runs2 = agent.runs();
    let wp2 = find_runs(&runs2, "worker", action::INSTANCE_SPLIT_WORKER_PREPARE)[1];
    let expected_ssr_slot2 =
        crate::split_services::ssr_host_port(id, crate::split_services::ServiceSlot::Secondary);
    assert_eq!(
        wp2.params["exposed_services"][0]["host_port"],
        expected_ssr_slot2
    );
    assert_ne!(expected_ssr_slot2, expected_ssr_port);
}

#[laravel::test(app = split_failing_web_app)]
async fn split_deploy_web_failure_aborts_worker_candidate_and_preserves_live(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    // First deploy (COMMIT_1) succeeds.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    let runs_before = agent.runs().len();

    // Second deploy (COMMIT_2) fails during web deploy -> Hub runs abort_candidate on worker!
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_2})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.not_ready", "{op}");

    let runs = agent.runs();
    let second_runs = &runs[runs_before..];
    let cutovers = find_runs(second_runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert_eq!(
        cutovers.len(),
        2,
        "expected quiesce_previous + abort_candidate"
    );
    assert_eq!(cutovers[0].params["phase"], "quiesce_previous");
    assert_eq!(cutovers[1].params["phase"], "abort_candidate");
    assert_eq!(cutovers[1].params["action"], "deploy");
    assert_eq!(cutovers[1].params["previous"], COMMIT_1);
    assert!(
        cutovers[1].params["previous_work"]
            .as_array()
            .is_some_and(|w| !w.is_empty()),
        "abort_candidate must restore quiesced worker units"
    );

    // Previous live stays intact in DB.
    let current = idb::get(id).await.unwrap().unwrap();
    assert_eq!(current.release_live.as_deref(), Some(COMMIT_1));
}

#[laravel::test(app = split_app)]
async fn split_rollback_transfers_zero_volumes_and_reuses_old_worker_service_ports(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    // Deploy COMMIT_1 (Primary) then COMMIT_2 (Secondary) so COMMIT_1 is retained `old`.
    for commit in [COMMIT_1, COMMIT_2] {
        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            Some(json!({"commit": commit})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = wait_op(&s, &body).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    let runs_before = agent.runs().len();

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    let (read, rb_runs) = runs[runs_before..].split_first().unwrap();
    assert_eq!(
        (&*read.node, &*read.kind),
        ("worker", action::INSTANCE_RELEASE_READ),
        "which ports the web node is about to dial"
    );
    let seq: Vec<(&str, &str)> = rb_runs
        .iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        seq,
        vec![
            ("worker", action::INSTANCE_SPLIT_WORKER_CUTOVER),
            ("web", action::INSTANCE_SPLIT_WEB_DEPLOY),
            ("worker", action::INSTANCE_SPLIT_WORKER_CUTOVER),
            ("web", action::INSTANCE_RELEASE_READ),
        ],
        "rollback must never touch peer trust or worker_prepare (zero volume transfer): {seq:?}"
    );
    let old_ssr_port =
        crate::split_services::ssr_host_port(id, crate::split_services::ServiceSlot::Primary);
    assert_eq!(rb_runs[0].params["phase"], "rollback_prepare");
    assert_eq!(rb_runs[0].params["commit"], COMMIT_1);
    assert_eq!(rb_runs[1].params["action"], "rollback");
    assert_eq!(rb_runs[1].params["commit"], COMMIT_1);
    assert!(
        rb_runs[1].params["environment"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "INERTIA_SSR_URL=http://worker-{id}.orbit:{old_ssr_port}"
            )),
        "web rollback must wire old worker's exact SSR port"
    );
    assert_eq!(rb_runs[2].params["phase"], "activate_candidate");

    let current = idb::get(id).await.unwrap().unwrap();
    assert_eq!(current.release_live.as_deref(), Some(COMMIT_1));
    assert_eq!(current.release_old.as_deref(), Some(COMMIT_2));
}

#[laravel::test(app = split_app)]
async fn split_env_sync_targets_web_with_overrides_and_worker_with_original_env_and_restarts(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    let runs_before = agent.runs().len();

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/environment/sync"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    let sync_runs = &runs[runs_before..];
    let web_syncs = find_runs(sync_runs, "web", action::INSTANCE_RELEASE_ENVIRONMENT);
    let worker_syncs = find_runs(sync_runs, "worker", action::INSTANCE_RELEASE_ENVIRONMENT);
    assert_eq!(web_syncs.len(), 1);
    assert_eq!(worker_syncs.len(), 1);

    let ssr_port =
        crate::split_services::ssr_host_port(id, crate::split_services::ServiceSlot::Primary);
    let nw_port = crate::split_services::nightwatch_host_port(
        id,
        crate::split_services::ServiceSlot::Primary,
    );
    assert_eq!(web_syncs[0].params["role"], "web");
    assert_eq!(web_syncs[0].params["restart"], json!([]));
    let web_env = web_syncs[0].params["environment"].as_str().unwrap();
    assert!(web_env.contains(&format!(
        "INERTIA_SSR_URL=http://worker-{id}.orbit:{ssr_port}"
    )));
    assert!(web_env.contains("INERTIA_SSR_ENSURE_BUNDLE_EXISTS=false"));
    assert!(web_env.contains(&format!("NIGHTWATCH_INGEST_URI={WORKER_LAN}:{nw_port}")));

    assert_eq!(worker_syncs[0].params["role"], "worker");
    assert_eq!(
        worker_syncs[0].params["restart"].as_array().unwrap().len(),
        3
    );
    let worker_env = worker_syncs[0].params["environment"].as_str().unwrap();
    assert!(worker_env.contains("INERTIA_SSR_URL=http://127.0.0.1:13920"));
}

#[laravel::test(app = split_app)]
async fn split_database_attachment_and_destroy_both_fan_out_to_web_and_worker(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    // Add a database node and managed database to attach.
    let now = Utc::now();
    db::insert_node("db-1", "h", &[], now).await.unwrap();
    db::set_role("db-1", "database", "active", now)
        .await
        .unwrap();
    let server_id = ddb::upsert_server("pg-main", "pgsql", "db-1", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    ddb::set_server_active(server_id, "10.0.0.50", None, now)
        .await
        .unwrap();
    let db_id = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "shop-db",
            driver: "pgsql",
            server_id,
            database: "shop_prod",
            locale: None,
            username: "shop_user",
            password: "secret-password",
            acl_rules: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    ddb::set_database_status(db_id, "active", now)
        .await
        .unwrap();

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    let runs_after_deploy = agent.runs().len();

    // Attach database -> hits BOTH web (preserving worker-<id>.orbit SSR + NW access) and worker!
    let (status, body) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/instances/{id}/database-connections/shop-db"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    let attach_runs = &runs[runs_after_deploy..];
    let web_conn = find_runs(attach_runs, "web", action::INSTANCE_CONNECTION_ENVIRONMENT);
    let worker_conn = find_runs(
        attach_runs,
        "worker",
        action::INSTANCE_CONNECTION_ENVIRONMENT,
    );
    assert_eq!(web_conn.len(), 1);
    assert_eq!(worker_conn.len(), 1);
    assert_eq!(web_conn[0].params["role"], "web");
    assert_eq!(worker_conn[0].params["role"], "worker");

    let ssr_port =
        crate::split_services::ssr_host_port(id, crate::split_services::ServiceSlot::Primary);
    let nw_port = crate::split_services::nightwatch_host_port(
        id,
        crate::split_services::ServiceSlot::Primary,
    );
    assert_eq!(
        web_conn[0].params["access"]["hosts"],
        json!([{"address": WORKER_LAN.to_string(), "name": format!("worker-{id}.orbit")}])
    );
    assert_eq!(
        web_conn[0].params["access"]["endpoints"],
        json!([
            {"address": "10.0.0.50", "port": 5432},
            {"address": WORKER_LAN.to_string(), "port": ssr_port},
            {"address": WORKER_LAN.to_string(), "port": nw_port}
        ])
    );
    assert_eq!(
        worker_conn[0].params["access"]["endpoints"],
        json!([{"address": "10.0.0.50", "port": 5432}])
    );

    // Destroy -> withdraws routes on web and sends INSTANCE_DESTROY to BOTH web and worker!
    let (status, body) = call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let result = &op["result"];
    assert!(result["seconds"].is_number(), "{result}");
    assert_eq!(result["phases"]["releases"]["ms"], 1, "the web node's");
    assert_eq!(result["worker"]["phases"]["releases"]["ms"], 200);
    assert_eq!(result["worker"]["removed"], json!([]));
    for phase in [
        "load",
        "worker_online",
        "routes",
        "web",
        "worker",
        "records",
    ] {
        assert_eq!(
            result["phases"][phase]["state"], "done",
            "{phase}: {result}"
        );
        assert!(result["phases"][phase]["ms"].is_u64(), "{phase}: {result}");
    }

    let runs_after = agent.runs();
    let web_destroy = find_runs(&runs_after, "web", action::INSTANCE_DESTROY);
    let worker_destroy = find_runs(&runs_after, "worker", action::INSTANCE_DESTROY);
    assert_eq!(web_destroy.len(), 1);
    assert_eq!(worker_destroy.len(), 1);
    assert_eq!(web_destroy[0].params["flavor"], "production");
    assert_eq!(worker_destroy[0].params["flavor"], "production");
    assert!(idb::get(id).await.unwrap().is_none());
}

fn split_post_switch_web_error_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    web_failure: SplitWebFailure::AfterSwitch {
                        action: "deploy".into(),
                        commit: COMMIT_2.into(),
                    },
                    ..Default::default()
                }),
            ),
        );
    })
}

fn split_web_unreachable_deploy_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    web_failure: SplitWebFailure::Unreachable {
                        action: "deploy".into(),
                        commit: COMMIT_2.into(),
                    },
                    ..Default::default()
                }),
            ),
        );
    })
}

fn split_worker_activate_fails_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    fail_worker_activate_commit: Some(COMMIT_2.into()),
                    ..Default::default()
                }),
            ),
        );
    })
}

fn split_rollback_post_switch_web_error_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    web_failure: SplitWebFailure::AfterSwitch {
                        action: "rollback".into(),
                        commit: COMMIT_1.into(),
                    },
                    ..Default::default()
                }),
            ),
        );
    })
}

fn split_rollback_pre_switch_web_error_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    web_failure: SplitWebFailure::BeforeSwitch {
                        action: "rollback".into(),
                        commit: COMMIT_1.into(),
                    },
                    ..Default::default()
                }),
            ),
        );
    })
}

fn split_rollback_web_unreachable_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    web_failure: SplitWebFailure::Unreachable {
                        action: "rollback".into(),
                        commit: COMMIT_1.into(),
                    },
                    ..Default::default()
                }),
            ),
        );
    })
}

#[laravel::test(app = split_post_switch_web_error_app)]
async fn split_deploy_post_switch_web_error_rolls_forward_worker_and_never_aborts(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    // First deploy (COMMIT_1) succeeds.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    let runs_before = agent.runs().len();

    // Second deploy (COMMIT_2): web switches to COMMIT_2 and then fails in after_activation.
    // Hub must read back web, see live == COMMIT_2, and roll worker FORWARD (ActivateCandidate),
    // NEVER AbortCandidate, while still honestly surfacing the after_activation failure.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_2})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.step_failed", "{op}");

    let runs = agent.runs();
    let second_runs = &runs[runs_before..];
    let web_reads = find_runs(second_runs, "web", action::INSTANCE_RELEASE_READ);
    assert_eq!(
        web_reads.len(),
        1,
        "Hub must read back web once before deciding cutover"
    );
    let cutovers = find_runs(second_runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert_eq!(
        cutovers.len(),
        2,
        "expected quiesce_previous + activate_candidate: {cutovers:?}"
    );
    assert_eq!(cutovers[0].params["phase"], "quiesce_previous");
    assert_eq!(cutovers[1].params["phase"], "activate_candidate");
    assert_eq!(cutovers[1].params["commit"], COMMIT_2);
    assert!(
        cutovers
            .iter()
            .all(|r| r.params["phase"] != "abort_candidate"),
        "must never abort worker after web already switched"
    );

    // DB records the actual live commit serving on web (and now active on worker).
    let current = idb::get(id).await.unwrap().unwrap();
    assert_eq!(current.release_live.as_deref(), Some(COMMIT_2));
    assert_eq!(current.release_old.as_deref(), Some(COMMIT_1));
}

#[laravel::test(app = split_web_unreachable_deploy_app)]
async fn split_deploy_web_unreachable_refuses_blind_abort_and_marks_selection_unconfirmed(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    // First deploy (COMMIT_1) succeeds.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    let runs_before = agent.runs().len();

    // Second deploy (COMMIT_2): web disconnects during web-deploy AND readback fails.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_2})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.selection_unconfirmed", "{op}");
    let err_msg = op["error"].as_str().unwrap_or_default();
    assert!(
        err_msg.contains("deployment.selection_unconfirmed"),
        "{err_msg}"
    );
    assert!(err_msg.contains("web readback timed out"), "{err_msg}");

    let runs = agent.runs();
    let second_runs = &runs[runs_before..];
    let cutovers = find_runs(second_runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert_eq!(
        cutovers.len(),
        1,
        "only quiesce_previous should run; must refuse blind abort/activate when web is unreachable: {cutovers:?}"
    );
    assert_eq!(cutovers[0].params["phase"], "quiesce_previous");
    let web_reads = find_runs(second_runs, "web", action::INSTANCE_RELEASE_READ);
    assert_eq!(
        web_reads.len(),
        1,
        "must not repeat web readback a second time in finish()"
    );
}

#[laravel::test(app = split_worker_activate_fails_app)]
async fn split_deploy_worker_activate_failure_surfaces_divergence_and_keeps_processes_unchanged(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    // First deploy (COMMIT_1) succeeds.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_op(&s, &body).await["status"], "succeeded");

    // Add a new project-level process so COMMIT_2 plans a new process on `worker`.
    let inst = idb::get(id).await.unwrap().unwrap();
    db::projects::save_project_process(
        &db::projects::ProjectProcess {
            id: "proj-proc-queue".into(),
            project_id: inst.project_id,
            name: "queue-extra".into(),
            environments: vec!["production".into()],
            spec: json!({"runtime": "systemd", "command": ["php", "artisan", "queue:work"]})
                .as_object()
                .unwrap()
                .clone(),
        },
        Utc::now(),
    )
    .await
    .unwrap();

    // Second deploy (COMMIT_2): web succeeds, worker ActivateCandidate fails -> diverged!
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_2})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.not_ready", "{op}");
    let err_msg = op["error"].as_str().unwrap_or_default();
    assert!(
        err_msg.contains("worker diverged"),
        "must clearly surface worker divergence: {err_msg}"
    );

    // DB reflects web's actual live commit, while the new worker process was NOT falsely marked active.
    let current = idb::get(id).await.unwrap().unwrap();
    assert_eq!(current.release_live.as_deref(), Some(COMMIT_2));
    assert!(
        pdb::find_by_name(&pdb::Owner::Instance(id), "queue-extra")
            .await
            .unwrap()
            .is_none(),
        "new planned worker process must not be marked active when ActivateCandidate failed"
    );
}

#[laravel::test(app = split_rollback_post_switch_web_error_app)]
async fn split_rollback_post_switch_web_error_rolls_forward_worker_and_never_aborts(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    for commit in [COMMIT_1, COMMIT_2] {
        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            Some(json!({"commit": commit})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    }
    let runs_before = agent.runs().len();

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.step_failed", "{op}");

    let runs = agent.runs();
    let rb_runs = &runs[runs_before..];
    let cutovers = find_runs(rb_runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert_eq!(
        cutovers.len(),
        2,
        "expected rollback_prepare + activate_candidate: {cutovers:?}"
    );
    assert_eq!(cutovers[0].params["phase"], "rollback_prepare");
    assert_eq!(cutovers[1].params["phase"], "activate_candidate");
    assert_eq!(cutovers[1].params["commit"], COMMIT_1);

    let current = idb::get(id).await.unwrap().unwrap();
    assert_eq!(current.release_live.as_deref(), Some(COMMIT_1));
    assert_eq!(current.release_old.as_deref(), Some(COMMIT_2));
}

#[laravel::test(app = split_rollback_pre_switch_web_error_app)]
async fn split_rollback_pre_switch_web_error_aborts_worker_and_preserves_live(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    for commit in [COMMIT_1, COMMIT_2] {
        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            Some(json!({"commit": commit})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    }
    let runs_before = agent.runs().len();

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.not_ready", "{op}");

    let runs = agent.runs();
    let rb_runs = &runs[runs_before..];
    let cutovers = find_runs(rb_runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert_eq!(cutovers.len(), 2);
    assert_eq!(cutovers[0].params["phase"], "rollback_prepare");
    assert_eq!(cutovers[1].params["phase"], "abort_candidate");
    assert_eq!(cutovers[1].params["action"], "rollback");
    assert_eq!(cutovers[1].params["previous"], COMMIT_2);

    let current = idb::get(id).await.unwrap().unwrap();
    assert_eq!(current.release_live.as_deref(), Some(COMMIT_2));
    assert_eq!(current.release_old.as_deref(), Some(COMMIT_1));
}

#[laravel::test(app = split_rollback_web_unreachable_app)]
async fn split_rollback_web_unreachable_refuses_blind_abort(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;

    for commit in [COMMIT_1, COMMIT_2] {
        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            Some(json!({"commit": commit})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(wait_op(&s, &body).await["status"], "succeeded");
    }
    let runs_before = agent.runs().len();

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(op["error_code"], "deployment.selection_unconfirmed", "{op}");

    let runs = agent.runs();
    let rb_runs = &runs[runs_before..];
    let cutovers = find_runs(rb_runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert_eq!(
        cutovers.len(),
        1,
        "only rollback_prepare should run; must refuse blind abort when web is unreachable: {cutovers:?}"
    );
    assert_eq!(cutovers[0].params["phase"], "rollback_prepare");
}

#[laravel::test(app = split_app)]
async fn split_deploy_bumps_incus_peer_port_past_coexistence_caddy_https_port(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;

    // Configure web node as coexistence host with Caddy HTTPS on 8444.
    db::node_settings::set_settings(
        "web",
        &orbit_proto::RoleSettings {
            caddy_http_port: Some(8080),
            caddy_https_port: Some(8444),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let id = setup_split_instance().await;
    add_split_processes(id).await;

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": COMMIT_1})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = wait_op(&s, &body).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    let trust = find_runs(&runs, "web", action::INCUS_PEER_TRUST_ENSURE);
    assert_eq!(trust.len(), 1);
    assert_eq!(trust[0].params["bind_address"], format!("{WEB_LAN}:8445"));

    let prepare = find_runs(&runs, "worker", action::INSTANCE_SPLIT_WORKER_PREPARE);
    assert_eq!(prepare.len(), 1);
    assert_eq!(
        prepare[0].params["push_target"]["target_base_url"],
        format!("https://{WEB_LAN}:8445")
    );
}

/// The worker's agent keeps grants, as its first report says.
fn keeps_grants(s: &crate::AppState, node: &str) {
    let known = orbit_proto::state::KnownRoles {
        capabilities: vec![orbit_proto::FIREWALL_GRANTS_CAPABILITY.into()],
        ..Default::default()
    };
    s.node_states.record_known_roles(node, known);
}

/// What each settlement so far named as the release that serves, and the phase the worker was in last before it.
fn settlements(agent: &Agent) -> Vec<(Value, String)> {
    let runs = agent.runs();
    let mut out = Vec::new();
    let mut before = String::new();
    for run in find_runs(&runs, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER) {
        let phase = run.params["phase"].as_str().unwrap().to_owned();
        if phase == "settle_grants" {
            let sent: orbit_proto::production::SettleGrants =
                serde_json::from_value(run.params.clone()).expect("the agent reads it");
            assert_eq!(sent.web_peer, sent.live.is_some().then_some(WEB_LAN));
            out.push((run.params["live"].clone(), before.clone()));
        } else {
            before = phase;
        }
    }
    out
}

async fn release(s: &orbit_hub_core::testing::TestState, id: i64, commit: Option<&str>) -> Value {
    let (what, body) = match commit {
        Some(commit) => ("deploy", Some(json!({"commit": commit}))),
        None => ("rollback", None),
    };
    let path = format!("/api/v1/instances/{id}/{what}");
    let (status, body) = call(s, Method::POST, &path, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    wait_op(s, &body).await
}

#[laravel::test(app = split_app)]
async fn every_split_deploy_and_rollback_ends_with_a_settlement_by_the_web_node(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;
    // An earlier agent refuses the phase, so it is never asked.
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(settlements(agent), []);

    keeps_grants(&s, "worker");
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "succeeded");
    assert_eq!(release(&s, id, None).await["status"], "succeeded");
    let activated = "activate_candidate".to_owned();
    assert_eq!(
        settlements(agent),
        [
            (json!(COMMIT_2), activated.clone()),
            (json!(COMMIT_1), activated)
        ]
    );
}

/// A release gives its containers the listener that each side picks then, and the Hub keeps that. A worker that a rollback
/// wakes has the one of its own release.
#[laravel::test(app = split_app)]
async fn a_release_keeps_which_listener_each_side_got(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;
    let now = Utc::now();
    let listener = async |node: &str, address: &str| {
        db::set_role(node, "websocket", "active", now)
            .await
            .unwrap();
        let record = db::websockets::NodeRecord {
            node: node.into(),
            epoch: "e".into(),
            revision: 1,
            address: address.into(),
            bridge_address: Some("10.253.0.1".into()),
            applied_at: now,
        };
        db::websockets::record_node(&record).await.unwrap();
    };
    listener("dev", "10.44.0.10").await;
    db::websockets::create("chat", "chat", "key", "synthetic", now)
        .await
        .unwrap()
        .unwrap();
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, now).await.unwrap();
    let bound = async || {
        let bound = "SELECT COALESCE((SELECT name FROM nodes WHERE id = listener_node) || ' '
                     || (SELECT name FROM nodes WHERE id = worker_listener_node), '') FROM websocket_app_targets";
        let bound = db::sql(bound).unwrap().scalar::<String>().await.unwrap();
        bound.unwrap_or_default()
    };
    assert_eq!(bound().await, "");
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(bound().await, "dev dev");
    // The web node has a listener of its own now.
    listener("web", "10.44.0.11").await;
    assert_eq!(bound().await, "dev dev");
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "succeeded");
    assert_eq!(bound().await, "web dev");
}

#[laravel::test(app = split_failing_web_app)]
async fn an_abandoned_candidate_is_settled_by_the_release_that_still_serves(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    keeps_grants(&s, "worker");
    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "failed");
    let (live, before) = settlements(agent).pop().unwrap();
    assert_eq!(
        (live, before.as_str()),
        (json!(COMMIT_1), "abort_candidate")
    );
}

#[laravel::test(app = split_worker_activate_fails_app)]
async fn a_failed_activation_is_settled_by_the_release_the_web_node_switched_to(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    keeps_grants(&s, "worker");
    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "failed");
    let (live, before) = settlements(agent).pop().unwrap();
    assert_eq!(
        (live, before.as_str()),
        (json!(COMMIT_2), "activate_candidate")
    );
}

#[laravel::test(app = split_web_unreachable_deploy_app)]
async fn nothing_is_settled_while_nobody_knows_what_the_web_node_serves(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    keeps_grants(&s, "worker");
    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(settlements(agent).len(), 1);
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "failed");
    assert_eq!(settlements(agent).len(), 1);
}

/// A Hub that stopped in the middle of a deploy runs it again, and settles at its end. What it could not settle, the
/// worker reports.
#[laravel::test(app = split_app)]
async fn an_interrupted_deploy_is_settled_after_a_hub_restart(app: Application) {
    use crate::operations::{self, production::settle_reported_grants};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    let id = setup_split_instance().await;
    let _ = add_split_processes(id).await;
    let input = json!({"instance_id": id, "commit": COMMIT_1, "origin": "manual"});
    let op = operations::record("web", operations::kinds::instances::DEPLOY, input)
        .await
        .unwrap();
    s.locks.release(op.id);
    keeps_grants(&s, "worker");
    operations::resume(&s, |state, op| {
        operations::resumable(state, op).map(Into::into)
    })
    .await
    .unwrap();
    let ended = operations::wait_settled(&s, op.id, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(ended.status, db::Status::Succeeded, "{:?}", ended.error);
    assert_eq!(settlements(agent).pop().unwrap().0, COMMIT_1);

    let reports = |id: i64| {
        let instances = std::collections::BTreeSet::from([u64::try_from(id).unwrap()]);
        settle_reported_grants(crate::AppState::clone(&s), "worker".into(), instances);
    };
    let settled = async |count: usize| {
        for _ in 0..100 {
            if settlements(agent).len() == count {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(settlements(agent).len(), count);
        settlements(agent).pop().unwrap().0
    };
    // While an Operation holds the Instance, what it is about to serve is not known, and it settles that itself.
    let key = crate::locks::Key::new(crate::locks::ResourceKind::Instance, id.to_string());
    let running = s.locks.try_claim([key]).unwrap();
    reports(id);
    drop(running);
    reports(id);
    assert_eq!(settled(2).await, COMMIT_1);
    // A repeated report does not repeat the question at once.
    reports(id);
    // An Instance that is gone serves nothing.
    reports(id + 1000);
    assert_eq!(settled(3).await, Value::Null);
}

fn split_lost_settlement_app() -> Application {
    crate::app::testing_with(|s| {
        s.bus = Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(
                make_split_agent_with(SplitFakeConfig {
                    lost_settlements: 1,
                    failed_readbacks: 1,
                    ..Default::default()
                }),
            ),
        );
    })
}

/// The order after a release gets lost, and the web node is away for one report. The worker goes on reporting every 25
/// seconds, more often than the Hub tries.
#[laravel::test(app = split_lost_settlement_app)]
async fn steady_reports_settle_a_lost_order_once_the_web_node_is_back(app: Application) {
    use crate::operations::production::settle_reported_at;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_split_nodes(agent).await;
    keeps_grants(&s, "worker");
    let id = setup_split_instance().await;
    // This release has no service at all, so the worker has nothing new that waits for the Hub.
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(settlements(agent).len(), 1, "sent, and lost");

    let reads = || {
        let runs = agent.runs();
        find_runs(&runs, "web", action::INSTANCE_RELEASE_READ).len()
    };
    let start = std::time::Instant::now();
    let (first, instance) = (reads(), u64::try_from(id).unwrap());
    let mut tries = Vec::new();
    for report in 0..7 {
        let now = start + std::time::Duration::from_secs(report * 25);
        settle_reported_at(&s, "worker", [instance].into(), now);
        // Its work ends before the next report comes.
        let key = crate::locks::Key::new(crate::locks::ResourceKind::Instance, id.to_string());
        let wait = Some(std::time::Duration::from_secs(10));
        drop(s.locks.claim([key], wait).await.unwrap());
        tries.push((reads() - first, settlements(agent).len() - 1));
    }
    // Tried at 0 s, when the web node is away, then at 75 s, the first report a minute later, and at 150 s.
    let expected = [(1, 0), (1, 0), (1, 0), (2, 1), (2, 1), (2, 1), (3, 2)];
    assert_eq!(tries, expected);
    assert_eq!(settlements(agent).pop().unwrap().0, COMMIT_1);
}

/// A split production Instance and two nodes that can have the listener, `old` and `next`, all with their own address on
/// WireGuard.
struct Listening<'a> {
    s: &'a orbit_hub_core::testing::TestState,
    id: i64,
}

impl<'a> Listening<'a> {
    async fn new(s: &'a orbit_hub_core::testing::TestState) -> Self {
        let agent = s.bus.agent().unwrap();
        setup_split_nodes(agent).await;
        let id = setup_split_instance().await;
        let _ = add_split_processes(id).await;
        let now = Utc::now();
        for node in ["old", "next"] {
            db::insert_node(node, "h", &[], now).await.unwrap();
        }
        for (node, last) in [("web", 1), ("worker", 2), ("old", 3), ("next", 4)] {
            let address = format!("10.44.0.{last}");
            let row = "UPDATE nodes SET wireguard_ip = ?2, host = ?2 WHERE name = ?1";
            let row = db::sql(row).unwrap().bind(node).bind(&address);
            row.statement().await.unwrap();
        }
        db::websockets::create("chat", "chat", "key", "synthetic", now)
            .await
            .unwrap()
            .unwrap();
        let this = Self { s, id };
        this.active("old", 3).await;
        this
    }

    /// `node` serves the listener from now on.
    async fn active(&self, node: &str, last: u8) -> db::websockets::NodeRecord {
        let now = Utc::now();
        db::set_role(node, "websocket", "active", now)
            .await
            .unwrap();
        let record = db::websockets::NodeRecord {
            node: node.into(),
            epoch: "e".into(),
            revision: 1,
            address: format!("10.44.0.{last}"),
            bridge_address: None,
            applied_at: now,
        };
        db::websockets::record_node(&record).await.unwrap();
        record
    }

    /// The listener is on `next`, and the one on `old` did not go.
    async fn retire_old(&self) -> db::websockets::NodeRecord {
        let next = self.active("next", 4).await;
        db::fail_role_removal("old", "websocket", Utc::now())
            .await
            .unwrap();
        next
    }

    async fn attach(&self) -> Value {
        let uri = format!("/api/v1/instances/{}/websocket-apps/chat", self.id);
        let (status, body) = call(self.s, Method::PUT, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        finished(self.s, body["data"]["id"].as_str().unwrap()).await
    }

    /// Who `old` and `next` let in to their listener, and the sides that are unresolved. All of it from the records alone, as
    /// a Hub that starts again finds them.
    async fn known(&self) -> (String, String, String) {
        orbit_hub_core::operations::resume(self.s, |_, _| None)
            .await
            .unwrap();
        let records = orbit_hub_core::firewall::exposures::Records::load(self.s, None).await;
        let records = records.unwrap();
        let admits = |node: &str| {
            let derived = records.derive(records.node(node).unwrap());
            let mut reverb = derived.exposures.into_iter();
            let reverb = reverb.find(|declared| declared.exposure.name.starts_with("reverb"));
            let consumers = reverb.and_then(|declared| declared.consumers);
            consumers
                .unwrap_or_default()
                .into_keys()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let unresolved = db::websockets::unresolved_listeners().await.unwrap();
        let sides: Vec<_> = unresolved.into_iter().map(|side| side.side).collect();
        (admits("old"), admits("next"), sides.join(" "))
    }
}

fn known(old: &str, next: &str, unresolved: &str) -> (String, String, String) {
    (old.into(), next.into(), unresolved.into())
}

static FIRST_ATTACHMENT: AtomicUsize = AtomicUsize::new(1);

fn lost_first_attachment_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = make_split_agent_with(SplitFakeConfig {
            lost_worker_access: Some(&FIRST_ATTACHMENT),
            ..Default::default()
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The web side took the access of a first attachment, and the worker never answered. The attachment is not on record, and what
/// the web side has for certain counts all the same. The worker may have the environment, so it keeps its way to that listener, and
/// which one it has stays unresolved.
#[laravel::test(app = lost_first_attachment_app)]
async fn a_first_attachment_that_fails_on_the_way_keeps_what_the_web_side_took(app: Application) {
    let s = state(&app).await;
    let listening = Listening::new(&s).await;
    let id = listening.id;
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    assert_eq!(listening.known().await, known("", "", ""));
    assert_eq!(listening.attach().await["status"], "failed");
    assert!(db::websockets::target(id).await.unwrap().is_none());
    assert_eq!(listening.known().await, known("web worker", "", "worker"));
    // Also once that listener is retired, and the one that is active then lets nobody in for it.
    listening.retire_old().await;
    assert_eq!(listening.known().await, known("web worker", "", "worker"));
    // The repeat gives both sides the active one for certain.
    assert_eq!(listening.attach().await["status"], "succeeded");
    assert_eq!(listening.known().await, known("", "web worker", ""));
}

static ROLLBACK_ACCESS: AtomicUsize = AtomicUsize::new(0);

fn lost_rollback_access_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = make_split_agent_with(SplitFakeConfig {
            lost_worker_access: Some(&ROLLBACK_ACCESS),
            ..Default::default()
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The worker that a rollback wakes still has the listener of its own time. It gets the one of today, and the Hub records that
/// once the worker said so.
#[laravel::test(app = lost_rollback_access_app)]
async fn a_rollback_gives_the_woken_worker_the_listener_of_today(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let listening = Listening::new(&s).await;
    let id = listening.id;
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, Utc::now())
        .await
        .unwrap();
    for commit in [COMMIT_1, COMMIT_2] {
        assert_eq!(release(&s, id, Some(commit)).await["status"], "succeeded");
    }
    assert_eq!(listening.known().await, known("web worker", "", ""));
    // Reverb moves, which reaches the releases that serve. The retained ones keep what they had.
    let next = listening.retire_old().await;
    let instance = idb::get(id).await.unwrap().unwrap();
    crate::operations::attach::rebind_websocket(&s, &instance, &[next], "move")
        .await
        .unwrap();
    assert_eq!(listening.known().await, known("", "web worker", ""));

    let before = agent.runs().len();
    assert_eq!(release(&s, id, None).await["status"], "succeeded");
    let runs = agent.runs().split_off(before);
    let at = |is: &dyn Fn(&Run) -> bool| runs.iter().position(is).unwrap();
    let activated = at(&|run| run.params["phase"] == "activate_candidate");
    let refreshed =
        at(&|run| run.node == "worker" && run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
    assert!(activated < refreshed);
    let params = &runs[refreshed].params;
    assert_eq!(params["role"], "worker");
    assert_eq!(params["access"]["hosts"][0]["address"], "10.44.0.4");
    assert_eq!(params["environment"], json!({"set": [], "remove": []}));
    assert_eq!(listening.known().await, known("", "web worker", ""));

    // Without its answer the rollback still serves. What the worker of the release before had is none of the woken one's, so it
    // gets in nowhere until a later change reaches it.
    ROLLBACK_ACCESS.store(1, SeqCst);
    assert_eq!(release(&s, id, None).await["status"], "succeeded");
    assert_eq!(listening.known().await, known("", "web", "worker"));
    assert_eq!(release(&s, id, Some(COMMIT_3)).await["status"], "succeeded");
    assert_eq!(listening.known().await, known("", "web worker", ""));
}

fn lost_readback_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = make_split_agent_with(SplitFakeConfig {
            web_failure: SplitWebFailure::Unreachable {
                action: "deploy".into(),
                commit: COMMIT_2.into(),
            },
            failed_readbacks: 1,
            ..Default::default()
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// Both sides said that they serve the first release, and only its readback got lost: that is proof enough. When the web node is
/// lost during its switch nothing says which release serves, so each side is unresolved until a later release is confirmed.
#[laravel::test(app = lost_readback_app)]
async fn a_lost_readback_leaves_no_listener_stale(app: Application) {
    let s = state(&app).await;
    let listening = Listening::new(&s).await;
    let id = listening.id;
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, Utc::now())
        .await
        .unwrap();
    let done = release(&s, id, Some(COMMIT_1)).await;
    assert_eq!(
        done["error_code"], "deployment.selection_unconfirmed",
        "{done}"
    );
    listening.retire_old().await;
    assert_eq!(listening.known().await, known("web worker", "", ""));

    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "failed");
    assert_eq!(
        listening.known().await,
        known("web worker", "", "web worker")
    );
    assert_eq!(release(&s, id, Some(COMMIT_3)).await["status"], "succeeded");
    assert_eq!(listening.known().await, known("", "web worker", ""));
}

/// The web node did not switch, so both sides still have the listener they had, and nothing is in doubt.
#[laravel::test(app = split_failing_web_app)]
async fn a_release_that_never_served_changes_no_listener(app: Application) {
    let s = state(&app).await;
    let listening = Listening::new(&s).await;
    let id = listening.id;
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    listening.retire_old().await;
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "failed");
    assert_eq!(listening.known().await, known("web worker", "", ""));
}

/// A move of Reverb left both sides unresolved, each with its paths to both listeners. A deploy settles the side that it surely gave
/// a listener. The worker did not confirm that, so it keeps both paths until a later deploy.
#[laravel::test(app = split_worker_activate_fails_app)]
async fn a_deploy_settles_only_the_side_that_it_rebound(app: Application) {
    use crate::db::websockets::{Binding, Side};
    use orbit_hub_core::firewall::exposures::Opening;
    use orbit_proto::firewall::exposure::{Path, Protocol, Zone};

    let s = state(&app).await;
    let listening = Listening::new(&s).await;
    let id = listening.id;
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(release(&s, id, Some(COMMIT_1)).await["status"], "succeeded");
    let op = crate::operations::record("old", "proof.moves", json!({})).await;
    let doubted = crate::operations::run_and_wait(&s, op.unwrap(), move |_| async move {
        for (side, consumer) in [(Side::Web, "web"), (Side::Worker, "worker")] {
            let way = |node: &str| Opening {
                node: node.into(),
                consumer: Some(consumer.into()),
                service: "reverb".into(),
                zone: Zone::Wireguard,
                port: 8443,
                protocol: Protocol::Tcp,
                path: Path::Host,
                at: None,
            };
            let next = Binding::To("next".into());
            let ways = [way("old"), way("next")];
            db::websockets::doubt_keeping(id, side, &next, &ways)
                .await
                .unwrap();
        }
        Ok(json!({}))
    });
    assert_eq!(doubted.await.unwrap().status, db::Status::Succeeded);
    let both = "web worker";
    assert_eq!(listening.known().await, known(both, both, both));
    assert_eq!(release(&s, id, Some(COMMIT_2)).await["status"], "failed");
    assert_eq!(listening.known().await, known(both, "worker", "worker"));
    assert_eq!(release(&s, id, Some(COMMIT_3)).await["status"], "succeeded");
    assert_eq!(listening.known().await, known(both, "", ""));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
}

/// Both nodes of the split Instance can be switched to strict access.
async fn switchable_split(s: &orbit_hub_core::testing::TestState) {
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let agent = s.bus.agent().unwrap();
    for (node, last) in [("web", 12), ("worker", 10)] {
        let address = format!("10.44.0.{last}");
        db::access::set_address(node, Some(&address)).await.unwrap();
        db::set_nats_key(node, &format!("synthetic-{node}"))
            .await
            .unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        agent.keep_firewall(node, fake::Node::default());
        fake::make_switchable(s, node).await;
    }
    refresh(s).await;
}

/// What the two nodes were told, without what only reads and what is about their firewall.
fn changes(agent: &Agent) -> Vec<Run> {
    let runs = agent.runs().into_iter();
    let changes = runs.filter(|run| {
        !run.kind.starts_with("firewall.") && run.kind != action::INSTANCE_RELEASE_READ
    });
    changes.collect()
}

fn switched_at(agent: &Agent) -> usize {
    let runs = agent.runs();
    let switch = runs
        .iter()
        .rposition(|run| run.params["switch"].is_string());
    switch.expect("a switch")
}

async fn back_to_legacy(s: &orbit_hub_core::testing::TestState, node: &str) {
    use orbit_proto::firewall::exposure::Access;

    let back = orbit_hub_core::firewall::snapshot::switch::start(s, node, Access::Legacy).await;
    let back = back.unwrap().expect("it was strict").id;
    let done = finished(s, &back.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// `node` of a split Instance that attaches nothing is about to get strict access when a release starts, which leads the other one to a
/// port of `denied` there. Neither node changes anything before the switch is over, and the live worker goes on. An operator's deny for
/// `source` refuses the release then, also when the switch comes to nothing. Without one it goes through. `commit` is none for a rollback.
async fn a_release_waits_for_the_switch_of(
    app: Application,
    node: &str,
    (denied, source): (&str, Ipv4Addr),
    commit: Option<&'static str>,
) {
    use crate::api::instances::strict_path_tests::deny_on;
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};
    use orbit_hub_core::firewall::{paths, snapshot};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    setup_split_nodes(&agent).await;
    let id = setup_split_instance().await;
    add_split_processes(id).await;
    for commit in [COMMIT_1, COMMIT_2] {
        let done = release(&s, id, Some(commit)).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    switchable_split(&s).await;
    let rule = deny_on(&s, node, denied, &source.to_string()).await;
    for (denies, reverts) in [(true, true), (true, false), (false, false)] {
        if !denies {
            db::firewall::delete(rule).await.unwrap();
            snapshot::deliver(&s, node).await.unwrap();
        }
        agent.firewall(node, |f| {
            f.reverts = reverts.then_some(("firewall.unconfirmed", "no answer"));
        });
        let before = changes(&agent).len();
        let switch = queue_strict(&s, node).await;
        let hub = s.clone();
        let released = laravel::task::spawn(async move { release(&hub, id, commit).await });
        until_waiting(1).await;
        assert_eq!(changes(&agent).len(), before, "nothing before the switch");
        let ended = switch.ends(&s).await.status;
        assert_eq!(ended == db::Status::Failed, reverts);
        let done = released.await.unwrap();
        if denies {
            assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
            assert_eq!(changes(&agent).len(), before, "the live worker goes on");
            let kept = idb::get(id).await.unwrap().unwrap();
            assert_eq!(kept.release_live.as_deref(), Some(COMMIT_2));
        } else {
            assert_eq!(done["status"], "succeeded", "{done}");
            assert!(changes(&agent).len() > before);
        }
        let planned = pdb::list_processes(&pdb::Owner::Instance(id), None, 100).await;
        assert!(planned.unwrap().iter().all(|p| p.status == "active"));
        if !reverts && denies {
            back_to_legacy(&s, node).await;
        }
    }
}

const SERVICE_PORTS: (&str, Ipv4Addr) = ("20000:27999", WEB_LAN);

#[laravel::test(app = split_app)]
async fn a_split_release_waits_for_the_switch_of_its_own_worker(app: Application) {
    a_release_waits_for_the_switch_of(app, "worker", SERVICE_PORTS, Some(COMMIT_3)).await;
}

#[laravel::test(app = split_app)]
async fn a_split_rollback_waits_for_the_switch_of_its_own_worker(app: Application) {
    a_release_waits_for_the_switch_of(app, "worker", SERVICE_PORTS, None).await;
}

/// The worker pushes the built workspace to the web node.
#[laravel::test(app = split_app)]
async fn a_split_release_waits_for_the_switch_of_its_web_node(app: Application) {
    let push = ("8444", WORKER_LAN);
    a_release_waits_for_the_switch_of(app, "web", push, Some(COMMIT_3)).await;
}

/// A split release is under way when somebody asks for strict access to its own worker. The switch waits for the last order that depends on
/// the way of the web node there.
#[laravel::test(app = split_app)]
async fn the_switch_of_a_worker_waits_for_a_split_release_under_way(app: Application) {
    use orbit_hub_core::firewall::fake::ask_for_strict;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    setup_split_nodes(&agent).await;
    let id = setup_split_instance().await;
    add_split_processes(id).await;
    let done = release(&s, id, Some(COMMIT_1)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    switchable_split(&s).await;
    keeps_grants(&s, "worker");
    agent.hold_kind(action::INSTANCE_SPLIT_WORKER_PREPARE);
    let hub = s.clone();
    let released = laravel::task::spawn(async move { release(&hub, id, Some(COMMIT_2)).await });
    agent.wait_for_held_receipt().await;
    // Its report says what the test node can do about its firewall.
    orbit_hub_core::firewall::fake::announce_access(&s, "worker");
    let switch = ask_for_strict(&s, "worker").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.began());
    agent.hold(false);
    s.bus.release_held();
    let done = released.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let runs = agent.runs();
    let last = runs.iter().rposition(|run| {
        [
            action::INSTANCE_SPLIT_WEB_DEPLOY,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
        ]
        .contains(&run.kind.as_str())
    });
    assert!(last.unwrap() < switched_at(&agent), "{runs:?}");
}

/// The split Instance serves [`COMMIT_2`] with an SSR and no Nightwatch Process, and both nodes can be switched. The operator of the worker
/// denies the web node every port that Nightwatch can get there. Answers the Instance and the rule.
async fn without_nightwatch(s: &orbit_hub_core::testing::TestState) -> (i64, i64) {
    use crate::api::instances::strict_path_tests::deny_on;

    setup_split_nodes(s.bus.agent().unwrap()).await;
    let id = setup_split_instance().await;
    let (.., nightwatch) = add_split_processes(id).await;
    pdb::delete_process(nightwatch).await.unwrap();
    for commit in [COMMIT_1, COMMIT_2] {
        let done = release(s, id, Some(commit)).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    switchable_split(s).await;
    let rule = deny_on(s, "worker", "24000:27999", &WEB_LAN.to_string()).await;
    (id, rule)
}

/// Somebody gives the Project of `id` a production Process for Nightwatch. Answers its definition.
async fn define_nightwatch(id: i64) -> String {
    let definition = db::projects::ProjectProcess {
        id: "synthetic-nightwatch".into(),
        project_id: idb::get(id).await.unwrap().unwrap().project_id,
        name: "nightwatch".into(),
        environments: vec!["production".into()],
        spec: json!({"runtime": "systemd", "command": ["php", "artisan", "nightwatch:agent"]})
            .as_object()
            .unwrap()
            .clone(),
    };
    db::projects::save_project_process(&definition, Utc::now())
        .await
        .unwrap();
    definition.id
}

fn prepared(agent: &Agent) -> Vec<Value> {
    let runs = agent.runs();
    let prepared = find_runs(&runs, "worker", action::INSTANCE_SPLIT_WORKER_PREPARE);
    prepared.iter().map(|run| run.params.clone()).collect()
}

/// `done` was refused for the ports of Nightwatch after `before` orders, and [`COMMIT_2`] goes on with everything it has.
async fn refused_for_nightwatch(agent: &Agent, id: i64, done: &Value, before: usize) {
    use orbit_hub_core::firewall::paths;

    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    let port = crate::split_services::nightwatch_host_port(
        id,
        crate::split_services::ServiceSlot::Primary,
    );
    let error = done["error"].as_str().unwrap();
    assert!(error.contains(&format!("{port}/tcp")), "{error}");
    assert_eq!(prepared(agent).len(), 2, "no other worker is prepared");
    let since = agent.runs().split_off(before);
    let stops = find_runs(&since, "worker", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    assert!(stops.is_empty(), "the live worker goes on: {stops:?}");
    let kept = idb::get(id).await.unwrap().unwrap();
    assert_eq!(kept.release_live.as_deref(), Some(COMMIT_2));
    let kept = pdb::list_processes(&pdb::Owner::Instance(id), None, 100).await;
    let kept = kept.unwrap();
    assert!(kept.iter().all(|p| p.name != "nightwatch"), "{kept:?}");
}

/// A release waits for the switch of its worker, and the Project gets a Process meanwhile that the web node would dial there. What the
/// release brings is checked as it is after the wait, and the operator's deny refuses it before either node changes. Once the way is open
/// it brings both services. The other way round, a Process that is gone by then refuses nothing.
#[laravel::test(app = split_app)]
async fn a_process_defined_while_a_split_release_waits_is_checked(app: Application) {
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, rule) = without_nightwatch(&s).await;
    let deploy = |commit: &'static str| {
        let hub = s.clone();
        laravel::task::spawn(async move { release(&hub, id, Some(commit)).await })
    };

    let (all, before) = (agent.runs().len(), changes(&agent).len());
    let switch = queue_strict(&s, "worker").await;
    let released = deploy(COMMIT_3);
    until_waiting(1).await;
    let definition = define_nightwatch(id).await;
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    refused_for_nightwatch(&agent, id, &released.await.unwrap(), all).await;
    assert_eq!(changes(&agent).len(), before, "neither node changed");

    back_to_legacy(&s, "worker").await;
    let switch = queue_strict(&s, "worker").await;
    let released = deploy(COMMIT_3);
    until_waiting(1).await;
    db::projects::delete_project_process(&definition)
        .await
        .unwrap();
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = released.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    let exposed = prepared(&agent).pop().unwrap()["exposed_services"].take();
    assert_eq!(exposed.as_array().unwrap().len(), 1, "{exposed}");

    define_nightwatch(id).await;
    db::firewall::delete(rule).await.unwrap();
    orbit_hub_core::firewall::snapshot::deliver(&s, "worker")
        .await
        .unwrap();
    let done = release(&s, id, Some("4444444444444444444444444444444444444444")).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let exposed = prepared(&agent).pop().unwrap()["exposed_services"].take();
    assert_eq!(exposed.as_array().unwrap().len(), 2, "{exposed}");
}

/// The Process comes after the first check, while the two nodes learn to trust each other. The plan that goes to the worker is the one that
/// was checked last.
#[laravel::test(app = split_app)]
async fn a_process_defined_after_the_first_check_of_a_split_release_is_checked(app: Application) {
    use orbit_hub_core::firewall::fake::queue_strict;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = without_nightwatch(&s).await;
    let switch = queue_strict(&s, "worker").await;
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let all = agent.runs().len();
    agent.hold_kind(action::INCUS_PEER_TRUST_ENSURE);
    let hub = s.clone();
    let released = laravel::task::spawn(async move { release(&hub, id, Some(COMMIT_3)).await });
    agent.wait_for_held_receipt().await;
    define_nightwatch(id).await;
    s.bus.release_held();
    refused_for_nightwatch(&agent, id, &released.await.unwrap(), all).await;
}

fn split_with_earlier_worker() -> Application {
    crate::app::testing_with(|s| {
        let agent = make_split_agent_with(SplitFakeConfig {
            earlier_worker: true,
            ..Default::default()
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The worker's agent is older than the Hub and does not say which ports its old release exposes. That is not the same as none. With strict
/// access nobody can tell whether the web node gets in there, so the rollback is refused before the live worker stops anything. A switch that
/// came to nothing leaves the operator's rules, which may deny none of the ports that it can be. Without any switch it goes on as before.
#[laravel::test(app = split_with_earlier_worker)]
async fn a_rollback_to_services_that_nobody_tells_is_refused_where_they_count(app: Application) {
    use crate::api::instances::strict_path_tests::deny_on;
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};
    use orbit_hub_core::firewall::{paths, snapshot};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    setup_split_nodes(&agent).await;
    let id = setup_split_instance().await;
    add_split_processes(id).await;
    for commit in [COMMIT_1, COMMIT_2] {
        let done = release(&s, id, Some(commit)).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    switchable_split(&s).await;
    let refused = async |done: Value, before: usize| {
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        assert_eq!(changes(&agent).len(), before, "the live worker goes on");
        let kept = idb::get(id).await.unwrap().unwrap();
        assert_eq!(kept.release_live.as_deref(), Some(COMMIT_2));
        done["error"].as_str().unwrap().to_owned()
    };
    let behind = async |reverts: bool| {
        agent.firewall("worker", |f| {
            f.reverts = reverts.then_some(("firewall.unconfirmed", "no answer"));
        });
        let switch = queue_strict(&s, "worker").await;
        let hub = s.clone();
        let released = laravel::task::spawn(async move { release(&hub, id, None).await });
        until_waiting(1).await;
        switch.ends(&s).await;
        released.await.unwrap()
    };

    let before = changes(&agent).len();
    let error = refused(behind(false).await, before).await;
    assert!(error.contains("update"), "{error}");
    // It has strict access by now, and nothing to wait for.
    refused(release(&s, id, None).await, before).await;
    back_to_legacy(&s, "worker").await;

    let rule = deny_on(&s, "worker", "20000:23999", &WEB_LAN.to_string()).await;
    refused(behind(true).await, before).await;
    db::firewall::delete(rule).await.unwrap();
    snapshot::deliver(&s, "worker").await.unwrap();
    let done = behind(true).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    let done = release(&s, id, Some(COMMIT_3)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let done = release(&s, id, None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// The Hub stopped after it told the worker what to expose, and may have had the live one stop for that. The Project defines Nightwatch by
/// then, and the worker's strict table denies its port. The next Hub goes on with what the worker was told, and refuses nothing.
#[laravel::test(app = split_app)]
async fn a_split_release_restarted_with_its_worker_told_keeps_its_plan(app: Application) {
    use crate::operations;
    use orbit_hub_core::firewall::fake::queue_strict;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = without_nightwatch(&s).await;
    let told = prepared(&agent).pop().unwrap()["exposed_services"].take();
    let mut told = told;
    told[0]["host_port"] = json!(crate::split_services::ssr_host_port(
        id,
        crate::split_services::ServiceSlot::Primary
    ));
    let switch = queue_strict(&s, "worker").await;
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    define_nightwatch(id).await;
    let input = json!({"instance_id": id, "commit": COMMIT_3, "origin": "manual"});
    let op = operations::record("web", operations::kinds::instances::DEPLOY, input).await;
    let op = op.unwrap();
    db::put_operation_step(op.id, "split.services", &told, Utc::now())
        .await
        .unwrap();
    s.locks.release(op.id);
    operations::resume(&s, |state, op| {
        operations::resumable(state, op).map(Into::into)
    })
    .await
    .unwrap();
    let wait = std::time::Duration::from_secs(20);
    let ended = operations::wait_settled(&s, op.id, wait).await.unwrap();
    assert_eq!(ended.status, db::Status::Succeeded, "{:?}", ended.error);
    assert_eq!(prepared(&agent).pop().unwrap()["exposed_services"], told);
}
