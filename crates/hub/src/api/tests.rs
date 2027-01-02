//! Handler tests against an in-memory database. NATS is not running, so node contact
//! is only tested through the offline paths; the local run covers the agent paths.

pub use orbit_hub_test_support::*;

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use serde_json::{Value, json};

use crate::{bootstrap::testing::FakeBootstrap, db};

// The real router's catalogue for the Hub inventory (`contracts/hub_inventory.py`): registered
// here, inside this test-only module, so it changes no release input of the Hub.
mod egress;
mod route_inventory_tests;

/// The receipt files the fake nodes hold, by Instance and handoff ID. [`settle_run`] writes them; a fake agent answers
/// `task.receipt` from them with [`receipt_answer`].
pub(super) static RECEIPTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(u64, String), orbit_proto::conn::ReceiptFile>>,
> = std::sync::LazyLock::new(Default::default);

/// A fake agent's answer to a `task.receipt` call: the file [`settle_run`] left under its handoff ID, else missing.
pub(crate) fn receipt_answer(params: &Value) -> Value {
    let call: orbit_proto::rpc::TaskReceipt = serde_json::from_value(params.clone()).unwrap();
    let file = RECEIPTS
        .lock()
        .unwrap()
        .get(&(call.instance_id, call.handoff.to_string()))
        .cloned()
        .unwrap_or(orbit_proto::conn::ReceiptFile::Missing);
    serde_json::to_value(file).unwrap()
}

/// A fake agent's answer to a `task.history` call: one complete, empty page of the asked thread, so teardown's
/// history capture finishes at once in fixtures that do not test it.
pub(crate) fn history_answer(params: &Value) -> Value {
    let call: orbit_proto::rpc::TaskHistory = serde_json::from_value(params.clone()).unwrap();
    serde_json::to_value(orbit_proto::rpc::TaskHistoryReply {
        version: orbit_proto::conn::TASK_HISTORY_VERSION,
        thread_id: call.thread_id,
        delegated_from: None,
        status: orbit_proto::rpc::TaskHistoryStatus::Complete,
        reason: None,
        items: Vec::new(),
        omitted_items: 0,
        oversized_items: Vec::new(),
        export_next_cursor: None,
        export_has_more: false,
        children: Vec::new(),
        children_next_cursor: None,
        children_has_more: false,
    })
    .unwrap()
}

/// An agent's run ending as the node reports it: `turn_finished` for `run`, then the settle
/// Conn Server answered for it, with `run` as Conn's result run, after the agent wrote `receipt`
/// under handoff ID `run` (the fake agents answer each turn with its request ID as its run).
/// `envelope` gives the other fields; the two event IDs are its own and its own with `:settled`.
pub(crate) async fn finish_run(
    node: &str,
    envelope: &orbit_proto::conn::Observation,
    run: &str,
    receipt: orbit_proto::conn::ReceiptFile,
) {
    finish_handoff(node, envelope, run, run, receipt).await;
}

/// [`finish_run`] for a run whose turn has handoff ID `handoff`.
pub(crate) async fn finish_handoff(
    node: &str,
    envelope: &orbit_proto::conn::Observation,
    run: &str,
    handoff: &str,
    receipt: orbit_proto::conn::ReceiptFile,
) {
    use orbit_proto::conn::{Event, Observation};
    let finished = Observation {
        event: Event::TurnFinished { run_id: run.into() },
        ..envelope.clone()
    };
    crate::conn_relay::observed(node, &finished).await.unwrap();
    settle_run(node, envelope, handoff, run, receipt).await;
}

/// The agent writes `receipt` under handoff ID `handoff`, then the node settles `envelope`'s thread with `result` as
/// Conn's result run. Its event ID is `envelope`'s with `:settled`. The task branch is clean, at the commit of a
/// delivery or, with any other receipt or none, where it was.
pub(crate) async fn settle_run(
    node: &str,
    envelope: &orbit_proto::conn::Observation,
    handoff: &str,
    result: &str,
    receipt: orbit_proto::conn::ReceiptFile,
) {
    use orbit_proto::conn::{Event, Observation, ReceiptFile};
    let delivered = match &receipt {
        ReceiptFile::Present(text) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|delivery| Some(delivery["candidate_commit"].as_str()?.to_owned())),
        _ => None,
    };
    if let Some(branch) = db::sql("SELECT name FROM task_starts WHERE instance_id = ?1")
        .unwrap()
        .bind(i64::try_from(envelope.instance_id).unwrap())
        .scalar::<String>()
        .await
        .unwrap()
        && let Some(agent) = laravel::resolve::<crate::AppState>()
            .await
            .unwrap()
            .bus
            .agent()
    {
        agent.checked_out(envelope.instance_id, branch, delivered);
    }
    RECEIPTS
        .lock()
        .unwrap()
        .insert((envelope.instance_id, handoff.to_owned()), receipt);
    let settled = Observation {
        event_id: format!("{}:settled", envelope.event_id),
        event: Event::WorkSettled {
            run_id: result.into(),
        },
        ..envelope.clone()
    };
    crate::conn_relay::observed(node, &settled).await.unwrap();
}

/// How long each phase of [`admission_signals_settled`] and [`task_settled`] may take before the test fails. Above 10 s:
/// a resume a copy-admission signal starts can wait that long for its admission decision.
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Waits until every admission signal `app` sent so far was handled by every enabled extension. Signals of other
/// applications, such as a parallel test's, are not waited for. Panics after [`SETTLE_WAIT`].
pub(crate) async fn admission_signals_settled(app: &Application) {
    let state = app.resolve::<crate::AppState>().await;
    tokio::time::timeout(SETTLE_WAIT, state.admission_signals.settled())
        .await
        .unwrap_or_else(|_| panic!("admission signals did not settle within {SETTLE_WAIT:?}"));
}

/// Waits until every admission signal `app` sent so far was handled, then until no start, cancel, resume or merge
/// holds task `task`, so the work a signal or an Operation started for it has ended. Each phase panics after
/// [`SETTLE_WAIT`], naming the phase and the task.
pub(crate) async fn task_settled(app: &Application, task: impl std::fmt::Display) {
    let task = task.to_string();
    let state = app.resolve::<crate::AppState>().await;
    tokio::time::timeout(SETTLE_WAIT, state.admission_signals.settled())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "admission signals did not settle within {SETTLE_WAIT:?} while settling task {task}"
            )
        });
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let lock = tokio::time::timeout(SETTLE_WAIT, host.lock("tasks", &task))
        .await
        .unwrap_or_else(|_| {
            panic!("the tasks lock for task {task} was not free within {SETTLE_WAIT:?}")
        });
    drop(lock.unwrap_or_else(|error| {
        panic!("could not take the tasks lock for task {task}: {error:?}")
    }));
}

/// A test application whose node.add gives up at once.
fn zero_timeout() -> Application {
    crate::app::testing_with(|s| s.node_add_timeout = TimeDelta::zero())
}

#[laravel::test(app = crate::app::testing)]
async fn optional_json_bodies_answer_in_the_envelope(app: Application) {
    let state = state(&app).await;
    for (method, uri) in [
        (Method::DELETE, "/api/v1/routes/1"),
        (Method::PUT, "/api/v1/instances/1/database-connections/shop"),
        (
            Method::DELETE,
            "/api/v1/instances/1/database-connections/shop",
        ),
        (Method::POST, "/api/v1/instances/1/deploy"),
        (Method::POST, "/api/v1/instances/1/environment/sync"),
        (Method::POST, "/api/v1/nodes/edge/converge"),
    ] {
        for empty in ["", " \n"] {
            let (status, body) = call_raw(&state, method.clone(), uri, empty).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} {uri} {empty:?}: {body}"
            );
            assert_eq!(body["error"]["code"], "not_found", "{method} {uri}");
        }
        for bad in ["{\"bogus\":1}", "{", "1"] {
            let (status, body) = call_raw(&state, method.clone(), uri, bad).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {uri} {bad}: {body}"
            );
            assert_eq!(
                body["error"]["code"], "validation.failed",
                "{method} {uri} {bad}"
            );
            assert!(
                body["error"]["details"]["body"].is_array(),
                "{method} {uri} {bad}: {body}"
            );
        }
    }
    let (status, body) = call_raw(
        &state,
        Method::DELETE,
        "/api/v1/routes/1",
        "{\"force\":\"yes\"}",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation.failed");
    assert!(body["error"]["details"]["body"].is_array(), "{body}");
}

async fn heartbeat(node: &str) {
    crate::presence::test_heartbeat(node, Utc::now())
        .await
        .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn unknown_paths_and_methods_answer_with_the_envelope(app: Application) {
    let state = state(&app).await;
    let (status, body) = call(&state, Method::GET, "/api/v1/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    let (status, body) = call(&state, Method::PUT, "/api/v1/nodes", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["error"]["code"], "method_not_allowed");
}

#[laravel::test(app = crate::app::testing)]
async fn a_refused_transaction_rolls_its_writes_back() {
    let refused = super::transaction(async || {
        db::insert_node("n1", "h", &[], Utc::now()).await?;
        Err::<(), _>(super::ApiError::conflict("x.refused", "refused"))
    })
    .await;
    assert!(refused.is_err());
    assert!(db::get_node("n1").await.unwrap().is_none());
    super::transaction(async || Ok(db::insert_node("n1", "h", &[], Utc::now()).await?))
        .await
        .unwrap();
    assert!(db::get_node("n1").await.unwrap().is_some());
}

#[laravel::test(app = zero_timeout)]
async fn hub_status_counts_nodes(app: Application) {
    let state = state(&app).await;
    for (name, ip) in [("a", "10.44.0.40"), ("b", "10.44.0.41")] {
        let (status, body) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(
                json!({"name": name, "host": "h", "wireguard_ip": ip, "ssh_host_fingerprint": FP}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        // Bootstrap and timeout cleanup can both clear presence before node.add settles.
        crate::operations::wait_settled(&state, id, std::time::Duration::from_secs(10))
            .await
            .expect("node.add settles before the fixture heartbeat");
    }
    heartbeat("a").await;
    let (status, body) = call(&state, Method::GET, "/api/v1/hub/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let d = &body["data"];
    assert_eq!(d["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(d["database_ok"], true);
    assert_eq!(d["nats_connected"], false);
    assert!(d["uptime_secs"].is_number());
    assert_eq!(d["nodes"], json!({"total": 3, "online": 1}));
}

static GATED: std::sync::LazyLock<std::sync::Arc<FakeBootstrap>> = std::sync::LazyLock::new(|| {
    std::sync::Arc::new(FakeBootstrap {
        gate: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
        ..FakeBootstrap::default()
    })
});

/// node.add gives up at once once its SSH step, held by a gate, ends.
fn gated_bootstrap() -> Application {
    crate::app::testing_with(|s| {
        s.node_add_timeout = TimeDelta::zero();
        s.bootstrap = GATED.clone();
    })
}

#[laravel::test(app = gated_bootstrap)]
async fn node_add_bootstraps_over_ssh_before_it_waits_for_a_heartbeat(app: Application) {
    let state = state(&app).await;
    let (status, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "local", "host": "10.0.0.5", "wireguard_ip": "10.44.0.5", "ssh_host_fingerprint": FP, "roles": ["app-dev"]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let op = &body["data"];
    assert_eq!(op["kind"], "node.add");
    assert_eq!(op["status"], "running");
    assert_eq!(op["poll_after_seconds"], 2);
    assert_eq!(
        op["input"],
        json!({"name": "local", "host": "10.0.0.5", "ssh_port": 22, "ssh_user": "root",
            "ssh_key": "hub", "ssh_host_fingerprint": FP, "login_user": "orbit", "http_port": 80, "https_port": 443,
            "harden_ssh": true, "roles": ["app-dev"]})
    );

    // The deadline has passed, but the SSH step holds the Operation until it ends.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let id = op["id"].as_str().unwrap();
    let (_, still) = call(
        &state,
        Method::GET,
        &format!("/api/v1/operations/{id}"),
        None,
    )
    .await;
    assert_eq!(still["data"]["status"], "running");
    assert_eq!(GATED.targets.lock().unwrap()[0].host, "10.0.0.5");
    let (_, node) = call(&state, Method::GET, "/api/v1/nodes/local", None).await;
    assert_eq!(node["data"]["online"], false);

    GATED.gate.as_ref().unwrap().notify_one();
    let done = finished(&state, id).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["error"], "no heartbeat from node local within 0s");
}

fn failing_bootstrap() -> Application {
    crate::app::testing_with(|s| {
        s.bootstrap = std::sync::Arc::new(FakeBootstrap {
            outcome: Some("host key SHA256:x does not match the pinned fingerprint".into()),
            ..FakeBootstrap::default()
        });
    })
}

#[laravel::test(app = failing_bootstrap)]
async fn node_add_fails_when_the_ssh_step_fails(app: Application) {
    let state = state(&app).await;
    let (_, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
    )
    .await;
    let op_id = body["data"]["id"].as_str().unwrap();
    let done = finished(&state, op_id).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(
        done["error"],
        "bootstrap over SSH: host key SHA256:x does not match the pinned fingerprint"
    );
    // A heartbeat does not rescue a node whose bootstrap failed.
    heartbeat("n").await;
    let after = finished(&state, op_id).await;
    assert_eq!(after["status"], "failed");
    // A refused SSH step stores no key: the node keeps the one its agent runs with (here none).
    assert_eq!(db::get_node("n").await.unwrap().unwrap().nats_key, None);
}

/// Each secret shape a failed step's output can carry, with the secret it holds.
pub(crate) const SECRET_SHAPES: [(&str, &str); 6] = [
    ("+ TOKEN=s3cr3t-step-value", "s3cr3t-step-value"),
    (
        "> Authorization: token s3cr3t-header-value",
        "s3cr3t-header-value",
    ),
    ("curl: Bearer s3cr3tbearervalue01", "s3cr3tbearervalue01"),
    (
        "remote: ghp_0123456789abcdefghijABCDEFGHIJ",
        "ghp_0123456789abcdefghijABCDEFGHIJ",
    ),
    (
        "remote: ghs_0123456789abcdefghijABCDEFGHIJ",
        "ghs_0123456789abcdefghijABCDEFGHIJ",
    ),
    (
        "fatal: unable to access 'https://x-access-token:s3cr3t-url-value@github.com/o/r.git/'",
        "s3cr3t-url-value",
    ),
];

fn secret_shapes() -> String {
    SECRET_SHAPES.map(|(line, _)| line).join("\n")
}

/// A bootstrap whose SSH step fails with every secret shape in its output.
fn leaking_bootstrap() -> Application {
    crate::app::testing_with(|s| {
        s.bootstrap = std::sync::Arc::new(FakeBootstrap {
            outcome: Some(secret_shapes()),
            ..FakeBootstrap::default()
        });
    })
}

/// A failed step's output is redacted in operation:show, operation:list and the store, wherever the failure comes
/// from: here an SSH step the Hub runs itself.
#[laravel::test(app = leaking_bootstrap)]
async fn a_failed_operations_error_holds_no_secret(app: Application) {
    let state = state(&app).await;
    let (_, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
    )
    .await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    let (_, list) = call(&state, Method::GET, "/api/v1/operations", None).await;
    for error in [&done["error"], &list["data"][0]["error"]] {
        let error = error.as_str().unwrap();
        assert!(error.starts_with("bootstrap over SSH: "), "{error}");
        assert_eq!(
            error.matches(orbit_redact::REDACTED).count(),
            SECRET_SHAPES.len(),
            "{error}"
        );
        for (_, secret) in SECRET_SHAPES {
            assert!(!error.contains(secret), "{error}");
        }
    }
    assert_operations_hold_none_of(&SECRET_SHAPES.map(|(_, secret)| secret)).await;
}

/// An agent failing with an ANSI-colored token and a PEM tail without BEGIN is redacted end to end
/// across operation:show, operation:list and the SQLite store.
fn leaking_colored_and_pem_tail() -> Application {
    crate::app::testing_with(|s| {
        s.bootstrap = std::sync::Arc::new(FakeBootstrap {
            outcome: Some(
                "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\n\
                 remote: \x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m denied"
                    .into(),
            ),
            ..FakeBootstrap::default()
        });
    })
}

#[laravel::test(app = leaking_colored_and_pem_tail)]
async fn a_failed_operations_error_redacts_colored_tokens_and_pem_tails(app: Application) {
    let state = state(&app).await;
    let (_, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
    )
    .await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    let (_, list) = call(&state, Method::GET, "/api/v1/operations", None).await;
    for error in [&done["error"], &list["data"][0]["error"]] {
        let error = error.as_str().unwrap();
        assert!(
            !error.contains("ghp_0123456789abcdefghijABCDEFGHIJ"),
            "{error}"
        );
        assert!(
            !error.contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"),
            "{error}"
        );
        assert!(!error.contains('\x1b'), "{error}");
        assert!(error.contains(orbit_redact::REDACTED), "{error}");
        assert!(error.contains("denied"), "{error}");
    }
    assert_operations_hold_none_of(&[
        "ghp_0123456789abcdefghijABCDEFGHIJ",
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC",
    ])
    .await;
}

/// An agent that fails `database` with every secret shape in its step output.
fn leaking_database() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == orbit_proto::action::ROLE_ADD && params["role"] == "database" {
                Err(secret_shapes().into())
            } else {
                Ok(json!({}))
            }
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// An action's failure text is redacted even when the agent sent it unredacted.
#[laravel::test(app = leaking_database)]
async fn a_failed_actions_error_holds_no_secret(app: Application) {
    let state = state(&app).await;
    let body = json!({"name": "n", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "roles": ["database"]});
    let (_, body) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    while db::get_node("n").await.unwrap().unwrap().nats_key.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let agent = state.bus.agent().unwrap();
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    crate::presence::test_seen("n", "0.1.0", Utc::now())
        .await
        .unwrap();
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    let error = done["error"].as_str().unwrap();
    assert!(error.starts_with("role database: "), "{error}");
    assert_eq!(
        error.matches(orbit_redact::REDACTED).count(),
        SECRET_SHAPES.len(),
        "{error}"
    );
    assert_operations_hold_none_of(&SECRET_SHAPES.map(|(_, secret)| secret)).await;
}

#[laravel::test(app = zero_timeout)]
async fn node_add_fails_after_timeout(app: Application) {
    let state = state(&app).await;
    let (_, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "slow", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
    )
    .await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["error"], "no heartbeat from node slow within 0s");
}

/// An agent that installs every role but `database`.
fn refusing_database() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == orbit_proto::action::ROLE_ADD && params["role"] == "database" {
                Err("apt-get install failed".into())
            } else if kind == orbit_proto::action::WEBSOCKET_LISTENER {
                Ok(
                    json!({"epoch": params["snapshot"]["epoch"], "revision": params["snapshot"]["revision"],
                    "listener": {"bridge_address": null}}),
                )
            } else {
                Ok(json!({}))
            }
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// A node.add that fails on one role leaves no later role `pending`: each role it did not install is `failed`, which
/// role add retries and role remove clears.
#[laravel::test(app = refusing_database)]
async fn node_add_failing_on_a_role_fails_every_role_it_did_not_install(app: Application) {
    let state = state(&app).await;
    let body = json!({"name": "n", "host": "10.0.0.9", "wireguard_ip": "10.44.0.9", "ssh_host_fingerprint": FP,
        "roles": ["app-dev", "database", "websocket"]});
    let (_, body) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    // The agent starts with the key node.add issues; that key clears any seal key recorded before it.
    while db::get_node("n").await.unwrap().unwrap().nats_key.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let agent = state.bus.agent().unwrap();
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    crate::presence::test_seen("n", "0.1.0", Utc::now())
        .await
        .unwrap();
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error"], "role database: apt-get install failed");

    let statuses: Vec<_> = db::list_roles("n")
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.role, r.status))
        .collect();
    assert_eq!(
        statuses,
        [
            ("app-dev".into(), "active".into()),
            ("database".into(), "failed".into()),
            ("websocket".into(), "failed".to_string())
        ]
    );
    // The failed roles take the API's role calls: websocket installs, database leaves.
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "websocket"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let added = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(added["status"], "succeeded", "{added}");
    let role = db::get_role("n", "websocket").await.unwrap().unwrap();
    assert_eq!(role.status, "active");
    // The new websocket role took the current registry.
    assert_eq!(added["result"]["registry"]["nodes"][0]["node"], "n");
    let (status, res) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let removed = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(removed["status"], "succeeded", "{removed}");
    assert!(db::get_role("n", "database").await.unwrap().is_none());
}

#[laravel::test(app = zero_timeout)]
async fn node_add_without_a_heartbeat_fails_its_roles(app: Application) {
    let state = state(&app).await;
    let body = json!({"name": "slow", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "roles": ["database"]});
    let (_, body) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    finished(&state, body["data"]["id"].as_str().unwrap()).await;
    let role = db::get_role("slow", "database").await.unwrap().unwrap();
    assert_eq!(role.status, "failed");
}

/// The account `node.setup` provisions is the node's login user, whoever the Hub logs in as to bootstrap it. Every way in
/// records it: a new node, one enrolled again, and one enrolled again at another address.
#[laravel::test(app = zero_timeout)]
async fn node_add_records_the_login_user_that_setup_provisions(app: Application) {
    let state = state(&app).await;
    for (address, ssh_user, login_user, expected) in [
        ("10.44.0.40", None, None, "orbit"),
        ("10.44.0.40", Some("root"), Some("nick"), "nick"),
        ("10.44.0.40", Some("ubuntu"), None, "orbit"),
        ("10.44.0.41", Some("ubuntu"), Some("deploy"), "deploy"),
    ] {
        let mut body =
            json!({"name": "a", "host": "h", "wireguard_ip": address, "ssh_host_fingerprint": FP});
        for (field, value) in [("ssh_user", ssh_user), ("login_user", login_user)] {
            if let Some(value) = value {
                body[field] = json!(value);
            }
        }
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body.clone())).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let input = &res["data"]["input"];
        assert_eq!(input["ssh_user"], ssh_user.unwrap_or("root"), "{body}");
        assert_eq!(input["login_user"], expected, "{body}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
        let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/a", None).await;
        assert_eq!(shown["data"]["login_user"], expected, "{body}");
        assert_eq!(shown["data"]["wireguard_ip"], address, "{body}");
    }
    let body = json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.41", "ssh_host_fingerprint": FP, "login_user": "root"});
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let kept = db::get_node("a").await.unwrap().unwrap();
    assert_eq!(kept.login_user.as_deref(), Some("deploy"));

    // An operator device has no account that Orbit set up.
    let device =
        json!({"name": "mac", "wireguard_ip": "10.44.0.42", "agent": false, "platform": "macos"});
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(device)).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    assert_eq!(res["data"]["login_user"], Value::Null);
}

/// Only a registered node takes the Terminal switch, so neither way to add one does, and a refused request leaves nothing
/// behind.
#[laravel::test(app = zero_timeout)]
async fn node_add_refuses_a_setting_it_does_not_know(app: Application) {
    let state = state(&app).await;
    let device =
        json!({"name": "mac", "wireguard_ip": "10.44.0.42", "agent": false, "platform": "macos"});
    let managed = json!({"name": "web", "host": "h", "wireguard_ip": "10.44.0.43", "ssh_host_fingerprint": FP});
    let add = async |mut body: Value, settings: Value| {
        body["settings"] = settings;
        call(&state, Method::POST, "/api/v1/nodes", Some(body)).await
    };
    let operations = async || {
        let (_, list) = call(&state, Method::GET, "/api/v1/operations", None).await;
        list["data"].as_array().unwrap().len()
    };
    for body in [&device, &managed] {
        for settings in [
            json!({"remote_control_terminal": true}),
            json!({"remote_control_terminal": false}),
            json!({"remote_control_terminal": null}),
            json!({"caddy_http_port": 8480, "unknown": 1}),
        ] {
            let (status, res) = add(body.clone(), settings.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{settings}: {res}"
            );
            assert_eq!(res["error"]["code"], "validation.failed", "{settings}");
        }
        let name = body["name"].as_str().unwrap();
        assert!(db::get_node(name).await.unwrap().is_none(), "{name}");
    }
    assert_eq!(operations().await, 0);

    // The same requests are fine with settings the Hub knows.
    let (status, res) = add(device, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let (status, res) = add(managed, json!({"caddy_http_port": 8480})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let web = db::get_node("web").await.unwrap().unwrap();
    assert_eq!(web.settings.caddy_http_port, Some(8480));
    assert_eq!(operations().await, 1);
}

#[laravel::test(app = crate::app::testing)]
async fn node_add_validates_and_refuses_duplicates(app: Application) {
    let state = state(&app).await;
    let bad = [
        json!({"name": "a.b", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP}),
        json!({"name": "a", "host": "", "wireguard_ip": "10.44.0.40"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "roles": ["relay"]}),
        json!({"host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": "SHA256:short"}),
        json!({"name": "a", "host": "-oProxyCommand=x", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "ssh_port": 0}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "ssh_user": "-l"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "ssh_key": "../id"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "http_port": 443}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "login_user": "root"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "ssh_private_key": "x"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "instance_proxy": "https://p:3128"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "instance_proxy": "http://u:s@p:3128"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "instance_proxy": "http://p:3128\nORBIT_NODE=x"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "instance_proxy": "http://p:3128/x"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "instance_proxy": "http://p"}),
        json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "instance_proxy": "http://p:0"}),
    ];
    for body in bad {
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "validation.failed");
    }
    let body = json!({"name": "a", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "roles": ["database", "app-dev", "database"]});
    let (status, _) = call(&state, Method::POST, "/api/v1/nodes", Some(body.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // While node.add holds node "a", a second node:add for "a" is refused with 409 operation.target_busy.
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "operation.target_busy");
    // Once a checked-in node already exists with no running Operation holding it, node:add refuses with 409 node.exists.
    db::insert_node("existing", "h", &[], Utc::now())
        .await
        .unwrap();
    heartbeat("existing").await;
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "existing", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "node.exists");
    // The Instance proxy goes into the Operation's input, which the SSH step writes into the agent's config.
    let body = json!({"name": "p", "host": "h", "wireguard_ip": "10.44.0.41", "ssh_host_fingerprint": FP, "instance_proxy": "http://10.253.0.1:3128"});
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(
        res["data"]["input"]["instance_proxy"],
        "http://10.253.0.1:3128"
    );

    let (_, roles) = call(&state, Method::GET, "/api/v1/nodes/a/roles", None).await;
    let names: Vec<_> = roles["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["role"].clone())
        .collect();
    assert_eq!(names, [json!("app-dev"), json!("database")]);
    assert_eq!(roles["data"][0]["status"], "pending");
}

#[laravel::test(app = crate::app::testing)]
async fn node_list_pages_with_cursor(app: Application) {
    let state = state(&app).await;
    for (name, wireguard_ip) in [
        ("c", "10.44.0.40"),
        ("a", "10.44.0.41"),
        ("b", "10.44.0.42"),
    ] {
        call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": name, "host": "h", "wireguard_ip": wireguard_ip, "ssh_host_fingerprint": FP})),
        )
        .await;
    }
    let (_, first) = call(&state, Method::GET, "/api/v1/nodes?limit=2", None).await;
    assert_eq!(first["data"].as_array().unwrap().len(), 2);
    assert_eq!(first["data"][0]["name"], "a");
    assert_eq!(first["data"][0]["online"], false);
    let cursor = first["meta"]["next_cursor"].as_str().unwrap();
    let (_, second) = call(
        &state,
        Method::GET,
        &format!("/api/v1/nodes?limit=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(second["data"][0]["name"], "c");
    assert_eq!(second["meta"]["next_cursor"], Value::Null);

    let (status, _) = call(&state, Method::GET, "/api/v1/nodes?cursor=zz", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = call(&state, Method::GET, "/api/v1/nodes/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(res["error"]["code"], "not_found");
}

#[laravel::test(app = crate::app::testing)]
async fn heartbeat_from_unknown_node_is_ignored(app: Application) {
    let state = state(&app).await;
    heartbeat("ghost").await;
    let (_, list) = call(&state, Method::GET, "/api/v1/nodes", None).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(list["data"][0]["name"], SERVING_NODE);
    assert!(!state.presence.is_online("ghost"));
}

#[laravel::test(app = crate::app::testing)]
async fn offline_node_remove_deletes_without_contact(app: Application) {
    let state = state(&app).await;
    db::insert_node("gone", "h", &["database".into()], Utc::now())
        .await
        .unwrap();
    // A node-level Process goes with an offline removal.
    db::sql("INSERT INTO processes (node, name, runtime, spec, desired_state, status, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = 'gone'), 'p', 'systemd', '{}', 'running', 'active', 't', 't')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/gone",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "node.remove");
    assert_eq!(
        body["data"]["input"],
        json!({"offline": true, "force": true})
    );
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["contacted"], false);
    let (status, _) = call(&state, Method::GET, "/api/v1/nodes/gone", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(db::list_roles("gone").await.unwrap().is_empty());
    assert_eq!(count("SELECT COUNT(*) FROM processes").await, 0);
}

async fn count(query: &'static str) -> i64 {
    db::sql(query)
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

async fn exec(query: &'static str) {
    db::sql(query).unwrap().statement().await.unwrap();
}

/// Adds settled node `n`, with the agent online.
async fn online_node(_state: &TestState) {
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    heartbeat("n").await;
}

async fn node_remove_operations() -> i64 {
    count("SELECT COUNT(*) FROM operations WHERE kind = 'node.remove'").await
}

/// Orbit's NodeRemovalPolicy: each record a node owns refuses its removal with Orbit's code, before any Operation
/// starts; the node, its records and its agent stay as they were.
#[laravel::test(app = crate::app::testing)]
async fn node_remove_refuses_while_the_node_owns_records(app: Application) {
    let state = state(&app).await;
    online_node(&state).await;
    exec(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
          VALUES (1, 'p', 'p', 'PPP', 'laravel', 'public', 't', 't')",
    )
    .await;
    let guards: [(&str, &'static str, &'static str); 8] = [
        (
            "node.has_instances",
            "INSERT INTO instances (project_id, node, name, status, created_at, updated_at)
             VALUES (1, (SELECT id FROM nodes WHERE name = 'n'), 'i', 'active', 't', 't')",
            "DELETE FROM instances",
        ),
        (
            "node.has_database_servers",
            "INSERT INTO database_servers (slug, driver, node, tag, port, status, created_at, updated_at)
             VALUES ('pg', 'pgsql', (SELECT id FROM nodes WHERE name = 'n'), '18', 5432, 'active', 't', 't')",
            "DELETE FROM database_servers",
        ),
        (
            "node.hub_removal_forbidden",
            "INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'hub', 'active', '2026-12-07 00:00:00+00:00')",
            "DELETE FROM node_roles",
        ),
        (
            "node.vpn_removal_forbidden",
            "INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'vpn', 'active', '2026-12-07 00:00:00+00:00')",
            "DELETE FROM node_roles",
        ),
        (
            "node.vpn_removal_forbidden",
            "INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'dns', 'active', '2026-12-07 00:00:00+00:00')",
            "DELETE FROM node_roles",
        ),
        (
            "node.has_routes",
            "INSERT INTO routes (domain, publication, node, status, created_at, updated_at)
             VALUES ('a.test', 'public', (SELECT id FROM nodes WHERE name = 'n'), 'active', 't', 't')",
            "DELETE FROM routes",
        ),
        (
            "node.has_firewall_rules",
            "INSERT INTO firewall_rules (node, action, port, protocol, source, status, drift, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'allow', '22', 'tcp', 'any', 'active', 'in_sync', 't', 't')",
            "DELETE FROM firewall_rules",
        ),
        (
            "node.has_processes",
            "INSERT INTO processes (node, name, runtime, spec, desired_state, status, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'p', 'systemd', '{}', 'running', 'active', 't', 't')",
            "DELETE FROM processes",
        ),
    ];
    for (code, add, clear) in guards {
        exec(add).await;
        let (status, body) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{code}: {body}");
        assert_eq!(body["error"]["code"], code);
        assert_eq!(node_remove_operations().await, 0, "{code}");
        assert!(db::get_node("n").await.unwrap().is_some(), "{code}");
        assert!(!db::node_removal::claimed("n").await.unwrap(), "{code}");
        exec(clear).await;
    }
}

#[laravel::test(app = crate::app::testing)]
async fn node_remove_needs_force_for_offline_and_for_roles(app: Application) {
    let state = state(&app).await;
    online_node(&state).await;
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n",
        Some(json!({"offline": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation.failed");
    assert_eq!(body["error"]["message"], "The request data is invalid.");
    assert_eq!(
        body["error"]["details"]["force"],
        json!(["The force field must be true when offline removal is requested."])
    );
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n",
        Some(json!({"offline": "yes", "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation.failed");
    assert!(body["error"]["details"]["offline"].is_array(), "{body}");
    db::set_role("n", "database", "active", Utc::now())
        .await
        .unwrap();
    let (status, body) = call(&state, Method::DELETE, "/api/v1/nodes/n", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "node.confirmation_required");
    assert_eq!(node_remove_operations().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn unreachable_node_remove_needs_offline_and_force(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    for body in [None, Some(json!({"force": true}))] {
        let (status, res) = call(&state, Method::DELETE, "/api/v1/nodes/n", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.unreachable");
    }
    assert_eq!(node_remove_operations().await, 0);
    assert!(db::get_node("n").await.unwrap().is_some());
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(db::get_node("n").await.unwrap().is_none());
}

/// The Operation checks the guards again before it contacts the node, so a record placed after admission refuses the
/// removal with the node, the record and the agent untouched.
#[laravel::test(app = crate::app::testing)]
async fn node_remove_operation_checks_the_guards_before_contact(app: Application) {
    let state = state(&app).await;
    online_node(&state).await;
    exec("INSERT INTO firewall_rules (node, action, port, protocol, source, status, drift, created_at, updated_at)
          VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'allow', '22', 'tcp', 'any', 'active', 'in_sync', 't', 't')")
    .await;
    for offline in [false, true] {
        let err = crate::operations::node_remove((*state).clone(), "n".into(), offline)
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "node.has_firewall_rules: The Node still owns firewall rules."
        );
        assert!(db::get_node("n").await.unwrap().is_some());
        assert!(!db::node_removal::claimed("n").await.unwrap());
        assert_eq!(count("SELECT COUNT(*) FROM firewall_rules").await, 1);
    }
}

fn unreachable_node() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|_, _| Err("node unreachable".into()));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// A removal that cannot reach the agent frees the node and leaves its records; the node takes records again.
#[laravel::test(app = unreachable_node)]
async fn failed_node_remove_contact_leaves_the_node_whole(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    crate::presence::test_seen("n", "0.1.0", Utc::now())
        .await
        .unwrap();

    let err = crate::operations::node_remove((*state).clone(), "n".into(), false).await;
    assert!(err.is_err());
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.kind == orbit_proto::action::NODE_REMOVE)
    );
    assert!(db::get_node("n").await.unwrap().is_some());
    assert!(!db::node_removal::claimed("n").await.unwrap());
    exec("INSERT INTO firewall_rules (node, action, port, protocol, source, status, drift, created_at, updated_at)
          VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'allow', '22', 'tcp', 'any', 'active', 'in_sync', 't', 't')")
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_on_offline_node_fails_and_marks_role_failed(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "relay"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");

    let (status, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "websocket"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["kind"], "node.role_add");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["error"], "role websocket: node n is offline");
    let (_, roles) = call(&state, Method::GET, "/api/v1/nodes/n/roles", None).await;
    assert_eq!(roles["data"][0]["status"], "failed");
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_and_remove_refuse_conflicts(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    db::set_role("n", "database", "active", Utc::now())
        .await
        .unwrap();
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "database"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "role.exists");

    let (status, _) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/websocket",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The node is offline: removal fails and the role keeps its status.
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["kind"], "node.role_remove");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    let role = db::get_role("n", "database").await.unwrap().unwrap();
    assert_eq!(role.status, "active");
}

#[laravel::test(app = crate::app::testing)]
async fn role_remove_takes_purge_data_as_orbit_does(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    db::set_role("n", "database", "active", Utc::now())
        .await
        .unwrap();
    for bad in [
        json!({"purge_data": "yes"}),
        json!({"purge_data": 1}),
        json!({"purge": true}),
        json!([true]),
        json!({"force": "yes"}),
        json!({"purge_data": true}),
        json!({"purge_data": true, "force": false}),
    ] {
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n/roles/database",
            Some(bad.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(res["error"]["code"], "validation.failed");
    }
    let role = db::get_role("n", "database").await.unwrap().unwrap();
    assert_eq!(role.status, "active");

    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        Some(json!({"purge_data": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body["data"]["input"],
        json!({"role": "database", "purge_data": true, "previous": "active"})
    );
    finished(&state, body["data"]["id"].as_str().unwrap()).await;

    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body["data"]["input"],
        json!({"role": "database", "purge_data": false, "previous": "active"})
    );
    finished(&state, body["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn role_remove_purge_needs_force_with_orbits_error(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    db::set_role("n", "database", "active", Utc::now())
        .await
        .unwrap();
    let (status, res) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        Some(json!({"purge_data": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(res["error"]["message"], "The request data is invalid.");
    assert_eq!(
        res["error"]["details"]["force"],
        json!(["The force field must be true when purge data is requested."])
    );
    // force alone, without purge_data, is accepted and purges nothing.
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body["data"]["input"],
        json!({"role": "database", "purge_data": false, "previous": "active"})
    );
}

#[laravel::test(app = crate::app::testing)]
async fn operation_list_filters_and_pages(app: Application) {
    let state = state(&app).await;
    for (name, wireguard_ip) in [
        ("a", "10.44.0.40"),
        ("b", "10.44.0.41"),
        ("c", "10.44.0.42"),
    ] {
        call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": name, "host": "h", "wireguard_ip": wireguard_ip, "ssh_host_fingerprint": FP})),
        )
        .await;
    }
    db::insert_node("d", "h", &[], Utc::now()).await.unwrap();
    let (_, removed) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/d",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    finished(&state, removed["data"]["id"].as_str().unwrap()).await;

    let (_, all) = call(&state, Method::GET, "/api/v1/operations", None).await;
    let kinds: Vec<_> = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["kind"].clone())
        .collect();
    assert_eq!(kinds, ["node.remove", "node.add", "node.add", "node.add"]);
    // A list row leaves out input, result and progress, so a page stays small; show keeps the whole record.
    for row in all["data"].as_array().unwrap() {
        for key in ["input", "result", "steps", "progress"] {
            assert!(row.get(key).is_none(), "list row carries {key}: {row}");
        }
        assert!(row.get("poll_after_seconds").is_some());
    }
    let id = all["data"][0]["id"].as_str().unwrap();
    let (_, shown) = call(
        &state,
        Method::GET,
        &format!("/api/v1/operations/{id}"),
        None,
    )
    .await;
    for key in ["input", "result", "progress"] {
        assert!(shown["data"].get(key).is_some(), "show lacks {key}");
    }

    let (_, by_kind) = call(
        &state,
        Method::GET,
        "/api/v1/operations?kind=node.add&status=running",
        None,
    )
    .await;
    assert_eq!(by_kind["data"].as_array().unwrap().len(), 3);
    let (_, by_node) = call(&state, Method::GET, "/api/v1/operations?node=d", None).await;
    assert_eq!(by_node["data"].as_array().unwrap().len(), 1);
    // The name of a node of today finds what that node did, and no node that had the name before: neither one the Hub
    // knows nor one from before the nodes had identities.
    let legacy = uuid::Uuid::new_v4();
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, 'd', 'node.converge', '{}', 'failed', '2026-01-01 00:00:00+00:00')",
    )
    .unwrap()
    .bind(legacy.to_string())
    .statement()
    .await
    .unwrap();
    let of = async |filter: &str| -> Vec<Value> {
        let path = format!("/api/v1/operations?{filter}");
        let (status, page) = call(&state, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let rows = page["data"].as_array().unwrap().iter();
        rows.map(|row| row["id"].clone()).collect()
    };
    let earlier = [json!(legacy), removed["data"]["id"].clone()];
    assert_eq!(of("node=d").await, earlier);
    let row = async |id: &Value| -> Value {
        let (_, page) = call(&state, Method::GET, "/api/v1/operations", None).await;
        let rows = page["data"].as_array().unwrap();
        rows.iter().find(|row| row["id"] == *id).unwrap().clone()
    };
    // The node that is gone keeps its ID, and its name only where it always was.
    let gone = row(&earlier[1]).await;
    assert_eq!(gone["node"], "d");
    assert_eq!(gone["target"]["type"], "node");
    assert!(
        gone["target"]["id"]
            .as_str()
            .unwrap()
            .parse::<uuid::Uuid>()
            .is_ok()
    );
    assert_eq!(gone["target"]["name"], Value::Null);
    db::insert_node("d", "h", &[], Utc::now()).await.unwrap();
    assert!(of("node=d").await.is_empty());
    let own = crate::operations::record("d", "node.converge", json!({}))
        .await
        .unwrap();
    let many = crate::operations::record("*", "node.converge", json!({"nodes": ["d"]}))
        .await
        .unwrap();
    assert_eq!(of("node=d").await, [json!(own.id)]);
    assert_eq!(row(&earlier[1]).await, gone);
    let id = db::node_ids::find("d").await.unwrap().unwrap().to_string();
    assert_ne!(gone["target"]["id"], id);
    let live = json!({"type": "node", "id": id, "name": "d"});
    assert_eq!(row(&json!(own.id)).await["target"], live);
    assert_eq!(of("node=*").await, [json!(many.id)]);
    let all = of("").await;
    for id in earlier.iter().chain(&[json!(own.id), json!(many.id)]) {
        assert!(all.contains(id));
        let path = format!("/api/v1/operations/{}", id.as_str().unwrap());
        let (status, shown) = call(&state, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
    }
    for id in [legacy, own.id, many.id] {
        db::sql("DELETE FROM operations WHERE id = ?1")
            .unwrap()
            .bind(id.to_string())
            .delete()
            .await
            .unwrap();
    }

    let (_, p1) = call(&state, Method::GET, "/api/v1/operations?limit=3", None).await;
    let cursor = p1["meta"]["next_cursor"].as_str().unwrap();
    let (_, p2) = call(
        &state,
        Method::GET,
        &format!("/api/v1/operations?limit=3&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(p2["data"].as_array().unwrap().len(), 1);
    assert_eq!(p2["data"][0]["node"], "a");
    assert_eq!(p2["meta"]["next_cursor"], Value::Null);

    let (status, res) = call(&state, Method::GET, "/api/v1/operations?status=done", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(res["error"]["message"], "The request data is invalid.");
    assert!(res["error"]["details"]["status"].is_array(), "{res}");
    let (status, res) = call(&state, Method::GET, "/api/v1/operations?limit=abc", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(res["error"]["message"], "The request data is invalid.");
    assert!(res["error"]["details"]["query"].is_array(), "{res}");
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(res["error"]["message"], "The request data is invalid.");
    assert!(res["error"]["details"]["body"].is_array(), "{res}");
    let (status, _) = call(&state, Method::GET, "/api/v1/operations/not-a-uuid", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Recording an Operation holds its Instance at once, so the next admission sees it; a rollback of the transaction that
/// recorded it lets the Instance go again.
#[laravel::test(app = crate::app::testing)]
async fn a_rolled_back_admission_leaves_no_instance_hold(app: Application) {
    let state = state(&app).await;
    let held = crate::operations::instances::instance_key(7);
    let kinds = crate::operations::instances::busy_kinds();
    let refused: crate::db::Result<()> = crate::db::transaction(async |_| {
        crate::operations::record(
            "n",
            crate::operations::instances::DEPLOY,
            json!({"instance_id": 7}),
        )
        .await?;
        assert!(state.locks.held_by(&held, &kinds));
        Err(laravel::Error::msg("rollback"))
    })
    .await;
    assert!(refused.is_err());
    assert!(!state.locks.held(&held));
}

/// An Instance a running Operation held before a Hub restart is held again once resume rebuilds the Operation: the
/// lock map starts empty, and resume takes every running Operation's holds from its stored input before any job runs.
#[laravel::test(app = crate::app::testing)]
async fn resume_takes_back_the_instances_running_operations_hold(app: Application) {
    let state = state(&app).await;
    orbit_hub_core::testing::ensure_node("n").await;
    let held = crate::operations::instances::instance_key(42);
    let deploy = db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "n".into(),
        kind: crate::operations::instances::DEPLOY.into(),
        input: json!({"instance_id": 42}),
        status: db::Status::Running,
        result: None,
        error: None,
        error_code: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&deploy).await.unwrap();
    assert!(
        state
            .locks
            .held_by(&held, &[crate::operations::instances::DEPLOY])
    );

    // The restarted Hub's lock map holds nothing until resume.
    let mut restarted = (*state).clone();
    restarted.locks = crate::locks::Locks::default();
    assert!(!restarted.locks.held(&held));
    // A claim on the node parks the rebuilt deploy before it starts, so its failure on the missing Instance cannot
    // release the hold before the check.
    let node = orbit_hub_core::testing::node_lock("n").await;
    let parked = restarted.locks.try_claim([node.clone()]).unwrap();
    crate::operations::resume(&restarted).await.unwrap();
    assert!(
        restarted
            .locks
            .held_by(&held, &crate::operations::instances::busy_kinds())
    );
    // Freed, it runs; its end releases the hold (here on the Hub the end reaches).
    drop(parked);
    finished(&state, &deploy.id.to_string()).await;
    assert!(!state.locks.held(&held));
    // The woken job leaves neither its hold nor its node entry behind on the restarted map.
    let free = std::time::Duration::from_secs(5);
    let kinds = crate::operations::instances::busy_kinds();
    assert!(restarted.locks.wait_free(&held, &kinds, free).await);
    restarted.locks.claim([node], Some(free)).await.unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn restart_fails_interrupted_operations_and_resumes_node_add(app: Application) {
    let state = state(&app).await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
    )
    .await;
    let stale = db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "n".into(),
        kind: "node.role_add".into(),
        input: json!({}),
        status: db::Status::Running,
        result: None,
        error: None,
        error_code: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&stale).await.unwrap();
    // Simulate a Hub restart with a fresh in-memory lock map.
    let mut restarted = (*state).clone();
    restarted.locks = crate::locks::Locks::default();
    crate::operations::resume(&restarted).await.unwrap();
    let done = finished(&state, &stale.id.to_string()).await;
    assert_eq!(done["error"], crate::operations::interrupt::ERROR);
    let (_, adds) = call(
        &state,
        Method::GET,
        "/api/v1/operations?kind=node.add",
        None,
    )
    .await;
    assert_eq!(adds["data"][0]["status"], "running");
    // The resumed node.add reclaimed the per-node lock on the restarted Hub.
    assert!(
        restarted
            .locks
            .try_claim([orbit_hub_core::testing::node_lock("n").await])
            .is_err()
    );
}

static RECORDING: std::sync::LazyLock<std::sync::Arc<FakeBootstrap>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(FakeBootstrap::default()));

fn recording_bootstrap() -> Application {
    crate::app::testing_with(|s| s.bootstrap = RECORDING.clone())
}

#[laravel::test(app = recording_bootstrap)]
async fn node_add_hands_the_nats_seed_to_the_ssh_step_and_keeps_only_its_public_half(
    app: Application,
) {
    let state = state(&app).await;
    let (status, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "a", "host": "10.0.0.2", "wireguard_ip": "10.44.0.2", "ssh_host_fingerprint": FP})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["kind"], "node.add");
    assert_eq!(
        body.get("credentials"),
        None,
        "the seed goes to the node, not the caller"
    );
    let seed = loop {
        if let Some(seed) = RECORDING.seeds.lock().unwrap().first() {
            break seed.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let public = nkeys::KeyPair::from_seed(&seed).unwrap().public_key();
    // The key is stored once the SSH step finished.
    while db::get_node("a").await.unwrap().unwrap().nats_key.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let (_, node) = call(&state, Method::GET, "/api/v1/nodes/a", None).await;
    assert_eq!(node["data"]["nats_key"], public);
    assert_eq!(node["data"]["seal_key"], Value::Null);
    assert!(!node.to_string().contains(&seed));
    assert_eq!(
        db::node_by_nats_key(&public).await.unwrap().as_deref(),
        Some("a")
    );
    // The seed is stored nowhere: not on the node, not in an Operation.
    let rows = db::sql("SELECT * FROM nodes")
        .unwrap()
        .select()
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        for column in 0..row.len() {
            let value: Option<String> = row.try_get(column).unwrap_or(None);
            assert!(!value.unwrap_or_default().contains(&seed[2..]));
        }
    }
    assert_operations_hold_none_of(&[&seed, &seed[2..]]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn new_credentials_replace_the_nats_key_and_forget_the_seal_key(app: Application) {
    let state = state(&app).await;
    db::insert_node("a", "10.0.0.2", &[], Utc::now())
        .await
        .unwrap();
    let first = nkeys::KeyPair::new_user().public_key();
    db::set_nats_key("a", &first).await.unwrap();
    heartbeat("a").await;
    assert!(db::node_seal_key("a").await.unwrap().unwrap().is_some());

    // A peer without a grant to the node gets no seed, and the node keeps its key.
    db::access::insert_operator_node("phone", "10.44.0.42", "ios", Utc::now())
        .await
        .unwrap();
    let refused = app
        .post("/api/v1/nodes/a/credentials")
        .with_ip([10, 44, 0, 42])
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let refused: Value = serde_json::from_str(&refused.text()).unwrap();
    assert_eq!(refused["error"]["code"], "node_access.required");
    assert!(!refused.to_string().contains("seed"), "{refused}");
    let node = db::get_node("a").await.unwrap().unwrap();
    assert_eq!(node.nats_key.as_ref(), Some(&first));

    let (status, body) = call(&state, Method::POST, "/api/v1/nodes/a/credentials", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let seed = body["credentials"]["nats_seed"].as_str().unwrap();
    let issued = json!({"nats_seed": seed, "node_seed": seed});
    assert_eq!(body["credentials"], issued);
    let public = nkeys::KeyPair::from_seed(seed).unwrap().public_key();
    assert_ne!(public, first);
    assert_eq!(body["data"]["nats_key"], public);
    assert_eq!(body["data"]["seal_key"], Value::Null);
    assert_eq!(db::node_by_nats_key(&first).await.unwrap(), None);
    assert_eq!(
        db::node_by_nats_key(&public).await.unwrap().as_deref(),
        Some("a")
    );

    let (status, _) = call(&state, Method::POST, "/api/v1/nodes/nope/credentials", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn the_first_seal_key_stays(app: Application) {
    let _ = app;
    use db::SealKeyRecord::{Different, Recorded, Same, Unknown};
    db::insert_node("a", "h", &[], Utc::now()).await.unwrap();
    assert_eq!(db::node_seal_key("a").await.unwrap(), Some(None));
    assert_eq!(db::record_seal_key("a", "k1").await.unwrap(), Recorded);
    assert_eq!(db::record_seal_key("a", "k1").await.unwrap(), Same);
    assert_eq!(db::record_seal_key("a", "k2").await.unwrap(), Different);
    assert_eq!(
        db::node_seal_key("a").await.unwrap(),
        Some(Some("k1".into()))
    );
    assert_eq!(db::record_seal_key("nope", "k1").await.unwrap(), Unknown);
}

#[laravel::test(app = crate::app::testing)]
async fn an_order_to_a_node_without_a_seal_key_is_not_sent(app: Application) {
    let state = state(&app).await;
    db::insert_node("a", "h", &[], Utc::now()).await.unwrap();
    let err = crate::operations::send_action(&state, "a", "ping", json!({}))
        .await
        .unwrap_err();
    assert!(err.message().contains("has no seal key"), "{err}");
}

#[laravel::test(app = crate::app::testing)]
async fn node_liveness_comes_from_the_presence_view(app: Application) {
    let state = state(&app).await;
    let now = Utc::now();
    db::insert_node("n1", "10.0.0.5", &[], now).await.unwrap();
    db::insert_node("n2", "10.0.0.6", &[], now).await.unwrap();
    crate::presence::test_heartbeat("n1", now).await.unwrap();

    // n1 put its presence: online, with the version it put. n2 never checked in.
    let (status, body) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["online"], true);
    assert_eq!(
        body["data"]["agent"],
        json!({"state": "online", "since": null})
    );
    assert_eq!(body["data"]["version"], "0.1.0");
    let (_, body) = call(&state, Method::GET, "/api/v1/nodes/n2", None).await;
    assert_eq!(body["data"]["online"], false);
    assert_eq!(body["data"]["health"], "offline");
    assert_eq!(body["data"]["agent"]["state"], "not_seen");
    let (_, body) = call(&state, Method::GET, "/api/v1/hub/status", None).await;
    assert_eq!(body["data"]["nodes"], json!({"total": 3, "online": 1}));
    assert!(body["data"].get("heartbeat_subscriber").is_none(), "{body}");

    // n1's presence ran out: offline since its last put.
    let last = now - TimeDelta::seconds(16);
    crate::presence::test_heartbeat("n1", last).await.unwrap();
    let (_, body) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
    assert_eq!(body["data"]["health"], "offline");
    assert_eq!(
        body["data"]["agent"],
        json!({"state": "offline", "since": last})
    );
    let (_, body) = call(&state, Method::GET, "/api/v1/hub/status", None).await;
    assert_eq!(body["data"]["nodes"], json!({"total": 3, "online": 0}));

    // A node that checked in before this Hub started, and has no presence now, is offline.
    state.presence.forget("n1");
    let (_, body) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
    assert_eq!(
        body["data"]["agent"],
        json!({"state": "offline", "since": null})
    );

    // A request that needs the node online is refused as offline.
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/database-servers",
        Some(json!({"slug": "pg", "node": "n1"})),
    )
    .await;
    assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    assert_ne!(res["error"]["code"], "node.liveness_unknown", "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_refuses_every_conflicting_pair_before_starting_an_operation(app: Application) {
    let state = state(&app).await;
    let pairs = [
        ("hub", "app-dev"),
        ("hub", "app-prod"),
        ("hub", "database"),
        ("hub", "ingress"),
        ("vpn", "database"),
        ("ingress", "app-dev"),
        ("ingress", "database"),
        ("app-dev", "app-prod"),
    ];
    // A request cannot name the Hub's role by its former name.
    let public = |role: &str| orbit_proto::ownership_name(role) == role;
    let requestable = orbit_proto::ROLE_CONFLICT_PAIRS
        .iter()
        .filter(|(a, b)| public(a) && public(b));
    assert_eq!(pairs.len(), requestable.count());

    let mut index = 0usize;
    for (a, b) in pairs {
        for (held, added) in [(a, b), (b, a)] {
            index += 1;
            let name = format!("conflict-{index}");
            db::insert_node(&name, "10.0.0.10", &[], Utc::now())
                .await
                .unwrap();
            db::set_role(&name, held, "active", Utc::now())
                .await
                .unwrap();

            let (status, res) = call(
                &state,
                Method::POST,
                &format!("/api/v1/nodes/{name}/roles"),
                Some(json!({"role": added})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{held} -> {added}: {res}"
            );
            assert_eq!(
                res["error"]["code"], "validation.failed",
                "{held} -> {added}: {res}"
            );
            assert_eq!(
                res["error"]["message"], "The request data is invalid.",
                "{held} -> {added}: {res}"
            );
            let expected = if added == "vpn" {
                "Role [vpn] is protected from generic mutation.".to_owned()
            } else {
                format!("Role [{added}] conflicts with assigned role [{held}].")
            };
            assert_eq!(
                res["error"]["details"]["role"],
                json!([expected]),
                "{held} -> {added}: {res}"
            );

            let ops = db::list_operations(
                &db::OperationFilter {
                    node: Some(&name),
                    kind: None,
                    status: None,
                    before: None,
                },
                10,
            )
            .await
            .unwrap();
            assert!(
                ops.is_empty(),
                "{held} -> {added}: unexpected Operation started"
            );
            let roles: Vec<String> = db::list_roles(&name)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.role)
                .collect();
            assert_eq!(roles, vec![held], "{held} -> {added}: roles changed");
            // Clear the role so singleton holders from earlier pairs do not affect later iterations.
            db::delete_role(&name, held).await.unwrap();
        }
    }
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_refuses_conflict_with_installing_removing_or_failed_role(app: Application) {
    let state = state(&app).await;
    for (idx, role_status) in ["pending", "removing", "failed"].into_iter().enumerate() {
        let name = format!("status-{idx}");
        db::insert_node(&name, "10.0.0.11", &[], Utc::now())
            .await
            .unwrap();
        db::set_role(&name, "app-dev", role_status, Utc::now())
            .await
            .unwrap();
        // While pending, hold the node lock as an active install does: role conflict still wins over node.busy.
        let lock = orbit_hub_core::testing::node_lock(&name).await;
        let _claim = (role_status == "pending").then(|| state.locks.try_claim([lock]).unwrap());

        let (status, res) = call(
            &state,
            Method::POST,
            &format!("/api/v1/nodes/{name}/roles"),
            Some(json!({"role": "app-prod"})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{role_status}: {res}"
        );
        assert_eq!(
            res["error"]["code"], "validation.failed",
            "{role_status}: {res}"
        );
        assert_eq!(
            res["error"]["message"], "The request data is invalid.",
            "{role_status}: {res}"
        );
        assert_eq!(
            res["error"]["details"]["role"],
            json!(["Role [app-prod] conflicts with assigned role [app-dev]."]),
            "{role_status}: {res}"
        );

        let ops = db::list_operations(
            &db::OperationFilter {
                node: Some(&name),
                kind: None,
                status: None,
                before: None,
            },
            10,
        )
        .await
        .unwrap();
        assert!(ops.is_empty(), "{role_status}: unexpected Operation");
        let roles = db::list_roles(&name).await.unwrap();
        assert_eq!(roles.len(), 1, "{role_status}: roles changed");
        assert_eq!(roles[0].role, "app-dev");
        assert_eq!(roles[0].status, role_status);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_admits_compatible_pairs_including_app_prod_and_database(app: Application) {
    let state = state(&app).await;
    for (idx, (held, added)) in [
        ("app-prod", "database"),
        ("database", "app-prod"),
        ("app-dev", "database"),
        ("vpn", "hub"),
        ("hub", "websocket"),
        ("app-prod", "ingress"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("compat-{idx}");
        db::insert_node(&name, "10.0.0.12", &[], Utc::now())
            .await
            .unwrap();
        db::set_role(&name, held, "active", Utc::now())
            .await
            .unwrap();

        let (status, res) = call(
            &state,
            Method::POST,
            &format!("/api/v1/nodes/{name}/roles"),
            Some(json!({"role": added})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{held} -> {added}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
        db::delete_role(&name, held).await.unwrap();
        db::delete_role(&name, added).await.unwrap();
    }
}

#[laravel::test(app = crate::app::testing)]
async fn node_add_refuses_every_conflicting_role_pair_before_creating_node_or_operation(
    app: Application,
) {
    let state = state(&app).await;
    let mut index = 0usize;
    for &(a, b) in orbit_proto::ROLE_CONFLICT_PAIRS {
        if [a, b].contains(&orbit_proto::LEGACY_HUB_ROLE) {
            continue;
        }
        for (first, second) in [(a, b), (b, a)] {
            index += 1;
            let name = format!("add-conflict-{index}");
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes",
                Some(json!({
                    "name": name,
                    "host": "10.0.0.20",
                    "wireguard_ip": "10.44.0.20",
                    "ssh_host_fingerprint": FP,
                    "roles": [first, second],
                })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{first} + {second}: {res}"
            );
            assert_eq!(
                res["error"]["code"], "node.role_conflict",
                "{first} + {second}: {res}"
            );
            assert_eq!(
                res["error"]["message"],
                format!("Role [{first}] conflicts with requested role [{second}]."),
                "{first} + {second}: {res}"
            );
            assert!(
                db::get_node(&name).await.unwrap().is_none(),
                "{first} + {second}: node should not be recorded"
            );
            let ops = db::list_operations(
                &db::OperationFilter {
                    node: Some(&name),
                    kind: None,
                    status: None,
                    before: None,
                },
                10,
            )
            .await
            .unwrap();
            assert!(
                ops.is_empty(),
                "{first} + {second}: unexpected Operation started"
            );
        }
    }
}

/// The Hub's role has one public name. A node that recorded it under its former name shows it as `hub`, and requests
/// name it `hub` alone. Adding it renames the record: one `role.add`, no `role.remove`, and one row under the new
/// name. An agent that refuses the name leaves the record as it was, and no other node can take the role.
#[test]
fn role_add_renames_the_hub_role_without_removing_it() {
    use orbit_proto::action;
    let former = orbit_proto::LEGACY_HUB_ROLE;
    let dir = tempfile::tempdir().unwrap();
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let refuse = std::sync::atomic::AtomicBool::new(true);
    let agent = crate::bus::fake::Agent::new(move |_, params| {
        if params["role"] == "hub" && refuse.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err("unknown role: hub".into());
        }
        Ok(json!({"ok": true}))
    });
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, agent.clone());
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        for (name, host) in [("control", "10.0.0.41"), ("other", "10.0.0.42")] {
            db::insert_node(name, host, &[], Utc::now()).await.unwrap();
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            heartbeat(name).await;
        }
        db::set_role("control", former, "active", Utc::now())
            .await
            .unwrap();
        let add = async |node: &str, role: &str| {
            call(
                &state,
                Method::POST,
                &format!("/api/v1/nodes/{node}/roles"),
                Some(json!({"role": role})),
            )
            .await
        };
        let held = async || {
            db::list_roles("control")
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.role, r.status))
                .collect::<Vec<_>>()
        };
        let (status, refused) = add("other", "hub").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(
            refused["error"]["details"]["role"],
            json!(["Role [hub] is already assigned to node [control]."])
        );

        for (uri, role) in [
            ("/api/v1/nodes/control/roles", "/data/0/role"),
            ("/api/v1/nodes/control", "/data/roles/0/role"),
        ] {
            let (status, shown) = call(&state, Method::GET, uri, None).await;
            assert_eq!(status, StatusCode::OK, "{shown}");
            assert_eq!(shown.pointer(role), Some(&json!("hub")), "{shown}");
        }
        let operations = operation_count().await;
        let (status, refused) = add("control", former).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert!(
            refused["error"]["details"]["role"][0]
                .as_str()
                .unwrap()
                .starts_with(&format!("unknown role {former}; roles are hub, app-dev,")),
            "{refused}"
        );
        for node in ["control", "other"] {
            let force = Some(json!({"force": true}));
            let uri = format!("/api/v1/nodes/{node}/roles/{former}");
            let (status, refused) = call(&state, Method::DELETE, &uri, force).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        }
        assert_eq!(operation_count().await, operations);

        for (outcome, recorded) in [("failed", former), ("succeeded", "hub")] {
            let (status, op) = add("control", "hub").await;
            assert_eq!(status, StatusCode::ACCEPTED, "{op}");
            let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], outcome, "{done}");
            assert_eq!(held().await, [(recorded.to_owned(), "active".to_owned())]);
        }
        let kinds: Vec<_> = agent
            .runs()
            .into_iter()
            .map(|run| run.kind)
            .filter(|kind| [action::ROLE_ADD, action::ROLE_REMOVE].contains(&kind.as_str()))
            .collect();
        assert_eq!(kinds, [action::ROLE_ADD, action::ROLE_ADD]);
    }));
}

#[laravel::test(app = crate::app::testing)]
async fn node_add_admits_compatible_role_pairs(app: Application) {
    let state = state(&app).await;
    for (name, host, wireguard_ip, roles) in [
        (
            "prod-db",
            "10.0.0.21",
            "10.44.0.21",
            vec!["app-prod", "database"],
        ),
        (
            "gw-vpn-ws",
            "10.0.0.22",
            "10.44.0.22",
            vec!["hub", "vpn", "websocket"],
        ),
    ] {
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": name,
                "host": host,
                "wireguard_ip": wireguard_ip,
                "ssh_host_fingerprint": FP,
                "roles": roles,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{name}: {res}");
    }
}

/// Orbit's role removal refusals: a role that still serves records on its node is not removed, and the agent is not
/// asked to remove it.
#[laravel::test(app = crate::app::testing)]
async fn role_remove_refuses_while_the_role_serves_records(app: Application) {
    let state = state(&app).await;
    // Offline: the one removal this test admits fails at once instead of waiting on NATS.
    db::insert_node("n", "h", &[], Utc::now()).await.unwrap();
    let now = Utc::now();
    for role in ["app-dev", "app-prod", "database", "websocket"] {
        db::set_role("n", role, "active", now).await.unwrap();
    }
    exec(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
          VALUES (1, 'p', 'p', 'PPP', 'laravel', 'public', 't', 't')",
    )
    .await;
    exec(
        "INSERT INTO instances (project_id, node, name, status, kind, created_at, updated_at)
          VALUES (1, (SELECT id FROM nodes WHERE name = 'n'), 'i', 'active', 'development', 't', 't')",
    )
    .await;
    exec("INSERT INTO database_servers (slug, driver, node, tag, port, status, created_at, updated_at)
          VALUES ('pg', 'pgsql', (SELECT id FROM nodes WHERE name = 'n'), '18', 5432, 'active', 't', 't')")
    .await;
    exec(
        "INSERT INTO routes (domain, publication, node, status, created_at, updated_at)
          VALUES ('a.test', 'public', (SELECT id FROM nodes WHERE name = 'n'), 'active', 't', 't')",
    )
    .await;
    let remove = async |role: &str| {
        call(
            &state,
            Method::DELETE,
            &format!("/api/v1/nodes/n/roles/{role}"),
            Some(json!({"force": true, "purge_data": true})),
        )
        .await
    };
    for (role, code) in [
        ("app-dev", "instance.host_busy"),
        ("database", "node.has_database_servers"),
    ] {
        let (status, body) = remove(role).await;
        assert_eq!(status, StatusCode::CONFLICT, "{role}: {body}");
        assert_eq!(body["error"]["code"], code);
        assert_eq!(
            db::get_role("n", role).await.unwrap().unwrap().status,
            "active"
        );
    }
    // app-prod owns no production Instance, and app-dev keeps Caddy for the Routes: it may go.
    let (status, body) = remove("app-prod").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    finished(&state, body["data"]["id"].as_str().unwrap()).await;
    // With app-dev gone, websocket is the last Caddy role, and the node serves a Route.
    exec("DELETE FROM instances").await;
    db::delete_role("n", "app-dev").await.unwrap();
    db::delete_role("n", "app-prod").await.unwrap();
    let (status, body) = remove("websocket").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "node.has_routes");
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE kind = 'node.role_remove'").await,
        1
    );
}

/// The Operation checks the role guards again before it contacts the node, and the role keeps its status.
#[laravel::test(app = crate::app::testing)]
async fn role_remove_operation_checks_the_guards_before_contact(app: Application) {
    let state = state(&app).await;
    online_node(&state).await;
    db::set_role("n", "database", "removing", Utc::now())
        .await
        .unwrap();
    exec("INSERT INTO database_servers (slug, driver, node, tag, port, status, created_at, updated_at)
          VALUES ('pg', 'pgsql', (SELECT id FROM nodes WHERE name = 'n'), '18', 5432, 'active', 't', 't')")
    .await;
    let err = crate::operations::role_remove(
        (*state).clone(),
        "n".into(),
        "database".into(),
        true,
        "active".into(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.message(),
        "node.has_database_servers: Remove the Node Database servers first."
    );
    assert_eq!(
        db::get_role("n", "database").await.unwrap().unwrap().status,
        "active"
    );
    assert_eq!(count("SELECT COUNT(*) FROM database_servers").await, 1);
}

/// A node whose Instance is the clone source of an Instance elsewhere is refused before anything is contacted, so
/// the reference cannot make the delete fail after the agent stopped.
#[laravel::test(app = crate::app::testing)]
async fn node_remove_refuses_a_node_with_a_clone_source(app: Application) {
    let state = state(&app).await;
    online_node(&state).await;
    db::insert_node("m", "h", &[], Utc::now()).await.unwrap();
    exec(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
          VALUES (1, 'p', 'p', 'PPP', 'laravel', 'public', 't', 't')",
    )
    .await;
    exec(
        "INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
          VALUES (1, 1, (SELECT id FROM nodes WHERE name = 'n'), 'source', 'active', 't', 't')",
    )
    .await;
    exec("INSERT INTO instances (project_id, node, name, status, source_instance_id, created_at, updated_at)
          VALUES (1, (SELECT id FROM nodes WHERE name = 'm'), 'clone', 'active', 1, 't', 't')")
    .await;
    for body in [
        json!({"force": true}),
        json!({"offline": true, "force": true}),
    ] {
        let (status, res) = call(&state, Method::DELETE, "/api/v1/nodes/n", Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.has_instances");
    }
    let err = crate::operations::node_remove((*state).clone(), "n".into(), true)
        .await
        .unwrap_err();
    assert!(err.message().starts_with("node.has_instances"), "{err}");
    assert!(db::get_node("n").await.unwrap().is_some());
    assert_eq!(count("SELECT COUNT(*) FROM instances").await, 2);
    assert!(!db::node_removal::claimed("n").await.unwrap());
}

/// Orbit's proof case executor-unavailable: a node that runs no agent able to remove Orbit (an operator device) is
/// refused online with nothing recorded, and removed with offline and force.
#[laravel::test(app = crate::app::testing)]
async fn node_remove_without_an_agent_needs_offline(app: Application) {
    let state = state(&app).await;
    online_node(&state).await;
    exec("UPDATE nodes SET platform = 'macos' WHERE name = 'n'").await;
    let (status, res) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.executor_unavailable");
    assert_eq!(node_remove_operations().await, 0);
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["contacted"], false);
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_refuses_singleton_role_held_by_another_node(app: Application) {
    let state = state(&app).await;
    db::insert_node("holder", "10.0.0.30", &[], Utc::now())
        .await
        .unwrap();
    heartbeat("holder").await;
    db::insert_node("candidate", "10.0.0.31", &[], Utc::now())
        .await
        .unwrap();

    for role in ["hub", "websocket"] {
        for holder_status in ["active", "pending", "removing", "failed"] {
            db::set_role("holder", role, holder_status, Utc::now())
                .await
                .unwrap();

            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/candidate/roles",
                Some(json!({"role": role})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{role} ({holder_status}): {res}"
            );
            assert_eq!(res["error"]["code"], "validation.failed");
            assert_eq!(res["error"]["message"], "The request data is invalid.");
            assert_eq!(
                res["error"]["details"]["role"],
                json!([format!(
                    "Role [{role}] is already assigned to node [holder]."
                )])
            );
            assert!(db::list_roles("candidate").await.unwrap().is_empty());
            assert!(
                db::list_operations(
                    &db::OperationFilter {
                        node: Some("candidate"),
                        kind: None,
                        status: None,
                        before: None,
                    },
                    10,
                )
                .await
                .unwrap()
                .is_empty()
            );
        }
        db::delete_role("holder", role).await.unwrap();
    }

    // `nats` is a singleton too, but generic role:add refuses it as protected before the singleton check.
    db::set_role("holder", "nats", "active", Utc::now())
        .await
        .unwrap();
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/candidate/roles",
        Some(json!({"role": "nats"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(
        res["error"]["details"]["role"],
        json!(["Role [nats] is protected from generic mutation."])
    );
    assert!(db::list_roles("candidate").await.unwrap().is_empty());
    db::delete_role("holder", "nats").await.unwrap();

    // Non-singleton roles remain assignable on a second node.
    for role in ["app-dev", "app-prod", "database", "ingress"] {
        db::set_role("holder", role, "active", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/candidate/roles",
            Some(json!({"role": role})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "non-singleton {role}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
        db::delete_role("candidate", role).await.unwrap();
        db::delete_role("holder", role).await.unwrap();
    }
}

#[laravel::test(app = crate::app::testing)]
async fn node_add_refuses_singleton_role_held_by_another_node(app: Application) {
    let state = state(&app).await;
    db::insert_node("holder", "10.0.0.32", &[], Utc::now())
        .await
        .unwrap();
    heartbeat("holder").await;

    for role in orbit_proto::SINGLETON_ROLES {
        // The holder may have recorded the Hub's role under its former name; a request names the public one.
        let public = orbit_proto::ownership_name(role);
        for holder_status in ["active", "pending", "removing", "failed"] {
            db::set_role("holder", role, holder_status, Utc::now())
                .await
                .unwrap();

            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes",
                Some(json!({
                    "name": "joining",
                    "host": "10.0.0.33",
                    "wireguard_ip": "10.44.0.33",
                    "ssh_host_fingerprint": FP,
                    "roles": [public],
                })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{role} ({holder_status}): {res}"
            );
            assert_eq!(res["error"]["code"], "node.role_conflict");
            assert_eq!(
                res["error"]["message"],
                format!("Role [{public}] is already assigned to node [holder].")
            );
            assert!(db::get_node("joining").await.unwrap().is_none());
            assert!(
                db::list_operations(
                    &db::OperationFilter {
                        node: Some("joining"),
                        kind: None,
                        status: None,
                        before: None,
                    },
                    10,
                )
                .await
                .unwrap()
                .is_empty()
            );
        }
        db::delete_role("holder", role).await.unwrap();
    }
}

/// The `dns` adoption migration puts the singleton `dns` role on the one active `vpn` owner and does nothing on any
/// other fleet: none or several active `vpn` owners, or a `dns` row already anywhere.
#[laravel::test(app = crate::app::testing)]
async fn dns_singleton_role_adopts_only_the_sole_active_vpn_owner(app: Application) {
    let _state = state(&app).await;
    async fn adopt() {
        db::transaction(async |tx| orbit_hub_core::app::dns_role_migration::migrate(tx).await)
            .await
            .unwrap();
    }
    async fn dns_rows() -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for node in ["hub", "other"] {
            if let Some(role) = db::get_role(node, "dns").await.unwrap() {
                rows.push((node.to_owned(), role.status));
            }
        }
        rows
    }
    let now = Utc::now();
    for (name, host) in [("hub", "10.0.0.40"), ("other", "10.0.0.41")] {
        db::insert_node(name, host, &[], now).await.unwrap();
    }

    // No `vpn` owner, or only a pending one: nothing to adopt.
    adopt().await;
    assert!(dns_rows().await.is_empty());
    db::set_role("hub", "vpn", "pending", now).await.unwrap();
    adopt().await;
    assert!(dns_rows().await.is_empty());

    // Two active `vpn` rows: ambiguous, so nothing changes.
    db::set_role("hub", "vpn", "active", now).await.unwrap();
    db::set_role("other", "vpn", "active", now).await.unwrap();
    adopt().await;
    assert!(dns_rows().await.is_empty());
    db::delete_role("other", "vpn").await.unwrap();

    // A `dns` row in any status elsewhere keeps the fleet as it is.
    db::set_role("other", "dns", "failed", now).await.unwrap();
    adopt().await;
    assert_eq!(
        dns_rows().await,
        [("other".to_owned(), "failed".to_owned())]
    );
    db::delete_role("other", "dns").await.unwrap();

    // Exactly one active `vpn` owner and no `dns`: it adopts `dns` as active, once.
    adopt().await;
    assert_eq!(dns_rows().await, [("hub".to_owned(), "active".to_owned())]);
    adopt().await;
    assert_eq!(dns_rows().await, [("hub".to_owned(), "active".to_owned())]);
    assert_eq!(db::list_roles("hub").await.unwrap().len(), 2);
}

/// A `node:add` that asks for `dns` records `vpn` next to it (and `vpn` brings `dns`, see `co_locate_dns`).
#[laravel::test(app = crate::app::testing)]
async fn node_add_co_locates_the_dns_singleton_role_with_vpn(app: Application) {
    let state = state(&app).await;
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "hub",
            "host": "10.0.0.50",
            "wireguard_ip": "10.44.0.50",
            "ssh_host_fingerprint": FP,
            "roles": ["dns"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["roles"], json!(["dns", "vpn"]));
    let mut roles: Vec<String> = db::list_roles("hub")
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.role)
        .collect();
    roles.sort();
    assert_eq!(roles, ["dns", "vpn"]);
}

/// The role `node:add` adds next to `dns` or `vpn` is checked for conflicts like a requested one: `database` cannot
/// share a node with `vpn`, so asking for `database` and `dns` is refused and records nothing.
#[laravel::test(app = crate::app::testing)]
async fn node_add_refuses_a_role_conflicting_with_the_co_located_vpn(app: Application) {
    let state = state(&app).await;
    for roles in [json!(["database", "dns"]), json!(["database", "vpn"])] {
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub",
                "host": "10.0.0.51",
                "wireguard_ip": "10.44.0.51",
                "ssh_host_fingerprint": FP,
                "roles": roles,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{roles}: {res}");
        assert_eq!(res["error"]["code"], "node.role_conflict", "{roles}");
        assert_eq!(
            res["error"]["message"], "Role [database] conflicts with requested role [vpn].",
            "{roles}"
        );
        assert!(db::get_node("hub").await.unwrap().is_none(), "{roles}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_and_remove_refuse_immutable_roles_after_enrollment(app: Application) {
    let state = state(&app).await;
    db::insert_node("n1", "10.0.0.34", &[], Utc::now())
        .await
        .unwrap();

    for (i, &role) in orbit_proto::IMMUTABLE_ROLES.iter().enumerate() {
        let protected = json!([format!("Role [{role}] is protected from generic mutation.")]);
        // Generic role:add refuses the role with Orbit's validation.failed message.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n1/roles",
            Some(json!({"role": role})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{role}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed");
        assert_eq!(res["error"]["message"], "The request data is invalid.");
        assert_eq!(res["error"]["details"]["role"], protected, "{role}");
        assert!(db::list_roles("n1").await.unwrap().is_empty());

        // Generic role:remove refuses the role even when the node already holds it.
        db::set_role("n1", role, "active", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/nodes/n1/roles/{role}"),
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{role}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed");
        assert_eq!(res["error"]["details"]["role"], protected, "{role}");
        assert_eq!(
            db::get_role("n1", role).await.unwrap().unwrap().status,
            "active"
        );
        db::delete_role("n1", role).await.unwrap();

        // Enrollment (node:add) still allows the role when no other node holds it. `dns` came with `vpn` on
        // `enrolled-0`, so enrolling it again elsewhere names that node.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": format!("enrolled-{i}"),
                "host": format!("10.0.0.{}", 40 + i),
                "wireguard_ip": format!("10.44.0.{}", 40 + i),
                "ssh_host_fingerprint": FP,
                "roles": [role],
            })),
        )
        .await;
        if role == "dns" {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{role}: {res}");
            assert_eq!(
                res["error"]["message"],
                "Role [dns] is already assigned to node [enrolled-0]."
            );
        } else {
            assert_eq!(status, StatusCode::ACCEPTED, "{role}: {res}");
        }
    }

    let (status, res) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n1/roles/not-a-role",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert!(
        db::list_operations(
            &db::OperationFilter {
                node: Some("n1"),
                kind: None,
                status: None,
                before: None,
            },
            10,
        )
        .await
        .unwrap()
        .is_empty()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn role_operations_enforce_single_operation_per_node_and_claim_busy(app: Application) {
    let state = state(&app).await;
    orbit_hub_core::testing::ensure_node("other").await;
    db::insert_node("busy", "10.0.0.36", &[], Utc::now())
        .await
        .unwrap();
    db::set_role("busy", "database", "active", Utc::now())
        .await
        .unwrap();

    // 1. In-memory node lock refuses both role:add and role:remove with 409 operation.target_busy.
    let held = state
        .locks
        .try_claim([orbit_hub_core::testing::node_lock("busy").await])
        .unwrap();
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/busy/roles",
        Some(json!({"role": "websocket"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
    assert_eq!(
        res["error"]["message"],
        "Another Operation owns this target."
    );

    let (status, res) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/busy/roles/database",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
    drop(held);

    // 2. Durable running node lifecycle/role/converge Operation in SQLite (with empty in-memory
    // node_locks) refuses role:add and role:remove with 409 operation.target_busy across all
    // holding kinds.
    for (op_node, op_kind, op_input) in [
        (
            "busy",
            crate::operations::kind::NODE_ADD,
            json!({"name": "busy", "roles": []}),
        ),
        (
            "busy",
            crate::operations::kind::NODE_REMOVE,
            json!({"offline": false, "force": true}),
        ),
        (
            "busy",
            crate::operations::kind::ROLE_ADD,
            json!({"role": "app-prod"}),
        ),
        (
            "busy",
            crate::operations::kind::ROLE_REMOVE,
            json!({"role": "app-prod", "purge_data": false, "previous": "active"}),
        ),
        (
            "busy",
            crate::operations::relocate::KIND,
            json!({"role": "websocket", "from": "other"}),
        ),
        (
            "other",
            crate::operations::relocate::KIND,
            json!({"role": "websocket", "from": "busy"}),
        ),
        (
            "busy",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        ),
        (
            "*",
            crate::operations::kind::NODE_CONVERGE,
            json!({"nodes": ["other", "busy"], "full": false}),
        ),
    ] {
        let mut running = crate::operations::record(op_node, op_kind, op_input)
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/busy/roles",
            Some(json!({"role": "websocket"})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "{op_kind} on {op_node}: {res}"
        );
        assert_eq!(
            res["error"]["code"], "operation.target_busy",
            "{op_kind} on {op_node}: {res}"
        );
        assert!(db::get_role("busy", "websocket").await.unwrap().is_none());

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/busy/roles/database",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "remove under {op_kind} on {op_node}: {res}"
        );
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert_eq!(
            db::get_role("busy", "database")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );

        running.status = db::Status::Succeeded;
        running.finished_at = Some(Utc::now());
        db::finish_operation(&running).await.unwrap();
    }

    // 3. A non-role Operation (such as firewall.allow) does NOT hold the role convergence lock
    // (Orbit role-add.cases.yaml:13).
    let mut fw = crate::operations::record("busy", "firewall.allow", json!({"rule_id": 1}))
        .await
        .unwrap();
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/busy/roles",
        Some(json!({"role": "websocket"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
    fw.status = db::Status::Succeeded;
    fw.finished_at = Some(Utc::now());
    db::finish_operation(&fw).await.unwrap();

    // 4. A pending or removing role without an active Operation still refuses with 409 node_role.claim_busy.
    for changing in ["pending", "removing"] {
        db::set_role("busy", "websocket", changing, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/busy/roles",
            Some(json!({"role": "websocket"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "add {changing}: {res}");
        assert_eq!(res["error"]["code"], "node_role.claim_busy");
        assert_eq!(res["error"]["details"]["reason"], "claim_active");
        assert_eq!(res["error"]["details"]["status"], changing);

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/busy/roles/websocket",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "remove {changing}: {res}");
        assert_eq!(res["error"]["code"], "node_role.claim_busy");
        assert_eq!(res["error"]["details"]["reason"], "claim_active");
        assert_eq!(res["error"]["details"]["status"], changing);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn role_remove_requires_force_consent_for_every_mutable_role(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "10.0.0.40", &[], Utc::now())
        .await
        .unwrap();

    for role in [
        "hub",
        "app-dev",
        "app-prod",
        "database",
        "websocket",
        "ingress",
    ] {
        db::set_role("n", role, "active", Utc::now()).await.unwrap();
        for body in [None, Some(json!({})), Some(json!({"force": false}))] {
            let (status, res) = call(
                &state,
                Method::DELETE,
                &format!("/api/v1/nodes/n/roles/{role}"),
                body.clone(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{role} {body:?}: {res}"
            );
            assert_eq!(res["error"]["code"], "validation.failed");
            assert_eq!(
                res["error"]["message"],
                "Use --force to remove this node role."
            );
            assert_eq!(
                res["error"]["details"],
                json!({
                    "field": "force",
                    "reason": "destructive_consent_required",
                    "role": role,
                })
            );
            assert_eq!(
                db::get_role("n", role).await.unwrap().unwrap().status,
                "active"
            );
        }
        db::delete_role("n", role).await.unwrap();
    }
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE kind = 'node.role_remove'").await,
        0
    );
}

/// `mail-dev` keeps Caddy on the node, but no web port open to the public.
#[laravel::test(app = crate::app::testing)]
async fn the_last_public_web_role_stays_while_mail_dev_would_be_left_with_public_routes(
    app: Application,
) {
    let state = state(&app).await;
    db::insert_node("n", "10.0.0.41", &[], Utc::now())
        .await
        .unwrap();
    for role in ["ingress", "mail-dev"] {
        db::set_role("n", role, "active", Utc::now()).await.unwrap();
    }
    exec(
        "INSERT INTO routes (domain, publication, node, status, upstream, created_at, updated_at)
          VALUES ('site.test', 'public', (SELECT id FROM nodes WHERE name = 'n'), 'active', 'http://10.0.0.9:80', 't', 't')",
    )
    .await;
    let refused = async |role: &str| {
        db::node_removal::role_refusal("n", role)
            .await
            .unwrap()
            .map(|refusal| refusal.code)
    };

    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/ingress",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "node.has_routes");
    assert_eq!(
        db::get_role("n", "ingress").await.unwrap().unwrap().status,
        "active"
    );
    assert_eq!(refused("mail-dev").await, None, "ingress keeps serving");

    // Another role that admits public visitors keeps the Route reachable.
    db::set_role("n", "websocket", "active", Utc::now())
        .await
        .unwrap();
    assert_eq!(refused("ingress").await, None);
    db::delete_role("n", "websocket").await.unwrap();

    // A private Route needs only Caddy.
    exec("UPDATE routes SET publication = 'private'").await;
    assert_eq!(refused("ingress").await, None);
    db::delete_role("n", "ingress").await.unwrap();
    assert_eq!(refused("mail-dev").await, Some("node.has_routes"));
}

#[laravel::test(app = crate::app::testing)]
async fn role_remove_non_active_caddy_sibling_does_not_bypass_has_routes(app: Application) {
    let state = state(&app).await;
    db::insert_node("n", "10.0.0.41", &[], Utc::now())
        .await
        .unwrap();
    db::set_role("n", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    exec(
        "INSERT INTO routes (domain, publication, node, status, created_at, updated_at)
          VALUES ('site.test', 'public', (SELECT id FROM nodes WHERE name = 'n'), 'active', 't', 't')",
    )
    .await;

    for sibling in ["websocket", "ingress"] {
        for status in ["failed", "pending", "removing"] {
            db::set_role("n", sibling, status, Utc::now())
                .await
                .unwrap();
            let refused = db::node_removal::role_refusal("n", "app-dev")
                .await
                .unwrap();
            assert_eq!(
                refused.map(|r| r.code),
                Some("node.has_routes"),
                "{sibling} ({status}) must not satisfy Caddy requirement"
            );

            let (http_status, body) = call(
                &state,
                Method::DELETE,
                "/api/v1/nodes/n/roles/app-dev",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(
                http_status,
                StatusCode::CONFLICT,
                "{sibling} ({status}): {body}"
            );
            assert_eq!(body["error"]["code"], "node.has_routes");
            assert_eq!(
                db::get_role("n", "app-dev").await.unwrap().unwrap().status,
                "active"
            );
        }
        db::delete_role("n", sibling).await.unwrap();
    }
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE kind = 'node.role_remove'").await,
        0
    );

    // An active sibling Caddy role keeps Caddy on the node, so app-dev may be removed.
    db::set_role("n", "websocket", "active", Utc::now())
        .await
        .unwrap();
    let (http_status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/app-dev",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(http_status, StatusCode::ACCEPTED, "{body}");
    finished(&state, body["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn role_add_and_remove_refuse_non_linux_operator_devices(app: Application) {
    let state = state(&app).await;
    db::insert_node("linux-box", "10.0.0.42", &[], Utc::now())
        .await
        .unwrap();

    for platform in ["macos", "ipados"] {
        let name = format!("dev-{platform}");
        db::insert_node(&name, "10.0.0.43", &[], Utc::now())
            .await
            .unwrap();
        db::node_settings::set_platform(&name, platform)
            .await
            .unwrap();

        for role in ["websocket", "hub", "app-dev"] {
            let (status, res) = call(
                &state,
                Method::POST,
                &format!("/api/v1/nodes/{name}/roles"),
                Some(json!({"role": role})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform} add {role}: {res}"
            );
            assert_eq!(res["error"]["code"], "operation.kind_unavailable");
        }
        assert!(db::list_roles(&name).await.unwrap().is_empty());

        // Even if a role row already exists on an operator device, role:remove refuses with
        // operation.kind_unavailable instead of trying to contact a Linux agent.
        db::set_role(&name, "database", "failed", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/nodes/{name}/roles/database"),
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{platform} remove: {res}"
        );
        assert_eq!(res["error"]["code"], "operation.kind_unavailable");
        db::delete_role(&name, "database").await.unwrap();
    }

    // Because refused role adds on macOS/iPadOS left no failed rows, a Linux node can still
    // claim the singleton websocket role.
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/linux-box/roles",
        Some(json!({"role": "websocket"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;

    // node:add only enrolls Linux nodes: passing a non-Linux platform with roles is refused
    // before any node, role, or Operation is recorded.
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "mac-add",
            "host": "10.0.0.44",
            "wireguard_ip": "10.44.0.44",
            "ssh_host_fingerprint": FP,
            "platform": "macos",
            "roles": ["websocket"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert!(db::get_node("mac-add").await.unwrap().is_none());
}

/// Finding 1 scenario (a): `DELETE /nodes/{node}` with `force: true` (and `offline: true`) is
/// refused with `409 operation.target_busy` while `node.add` or `node.role_add` holds the node,
/// and whenever any of the six per-node Operation kinds is recorded `running` in SQLite.
#[test]
fn node_remove_is_refused_while_node_add_or_role_add_holds_node() {
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-node-lock-a-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        Ok(match kind {
            action::ROLE_ADD => json!({"role": params["role"]}),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;

        // 1. Live `node.add` running on `adding`: `DELETE /nodes/adding` must refuse with 409 operation.target_busy.
        let (status, add_res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": "adding", "host": "10.0.0.40", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP, "roles": ["database"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{add_res}");
        for body in [
            json!({"force": true}),
            json!({"offline": true, "force": true}),
        ] {
            let (status, res) = call(&state, Method::DELETE, "/api/v1/nodes/adding", Some(body)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "operation.target_busy");
            assert_eq!(res["error"]["message"], "Another Operation owns this target.");
        }
        assert!(db::get_node("adding").await.unwrap().is_some());
        assert_eq!(node_remove_operations().await, 0);

        // 2. Live `node.role_add` running on `x` (fake agent holds the receipt): `DELETE /nodes/x {"force":true}`
        // must refuse with `409 operation.target_busy` rather than stopping the agent mid-install.
        db::insert_node("x", "10.0.0.41", &[], Utc::now()).await.unwrap();
        db::record_seal_key("x", &agent.seal_key("x")).await.unwrap();
        crate::presence::test_seen("x", "0.1.0", Utc::now()).await.unwrap();
        agent.hold_kind(action::ROLE_ADD);
        let (status, role_op) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/x/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{role_op}");
        for _ in 0..200 {
            if agent.runs().iter().any(|r| r.kind == action::ROLE_ADD) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(agent.runs().iter().any(|r| r.kind == action::ROLE_ADD));

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/x",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::get_node("x").await.unwrap().is_some());
        assert_eq!(node_remove_operations().await, 0);

        // 3. Durable running SQLite Operations (empty in-memory node_locks) across all 6 holding kinds
        // refuse DELETE /nodes/y, POST /nodes (for name y), and POST /nodes/y/converge with 409 operation.target_busy.
        db::insert_node("y", "10.0.0.45", &[], Utc::now()).await.unwrap();
        db::set_role("y", "database", "active", Utc::now()).await.unwrap();
        db::record_seal_key("y", &agent.seal_key("y")).await.unwrap();
        crate::presence::test_seen("y", "0.1.0", Utc::now()).await.unwrap();
        orbit_hub_core::testing::ensure_node("other").await;
        for (op_node, op_kind, op_input) in [
            ("y", crate::operations::kind::NODE_ADD, json!({"name": "y", "roles": []})),
            ("y", crate::operations::kind::NODE_REMOVE, json!({"offline": false, "force": true})),
            ("y", crate::operations::kind::ROLE_ADD, json!({"role": "app-dev"})),
            ("y", crate::operations::kind::ROLE_REMOVE, json!({"role": "database", "purge_data": false, "previous": "active"})),
            ("y", crate::operations::relocate::KIND, json!({"role": "websocket", "from": "other"})),
            ("other", crate::operations::relocate::KIND, json!({"role": "websocket", "from": "y"})),
            ("y", crate::operations::kind::NODE_CONVERGE, json!({"roles": null, "full": false})),
            ("*", crate::operations::kind::NODE_CONVERGE, json!({"nodes": ["other", "y"], "full": false})),
        ] {
            let mut running = crate::operations::record(op_node, op_kind, op_input)
                .await
                .unwrap();

            let (status, res) = call(
                &state,
                Method::DELETE,
                "/api/v1/nodes/y",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "remove under {op_kind} on {op_node}: {res}");
            assert_eq!(res["error"]["code"], "operation.target_busy");

            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes",
                Some(json!({"name": "y", "host": "10.0.0.45", "wireguard_ip": "10.44.0.45", "ssh_host_fingerprint": FP})),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "add under {op_kind} on {op_node}: {res}");
            assert_eq!(res["error"]["code"], "operation.target_busy");

            let (status, res) = call(&state, Method::POST, "/api/v1/nodes/y/converge", None).await;
            assert_eq!(status, StatusCode::CONFLICT, "converge under {op_kind} on {op_node}: {res}");
            assert_eq!(res["error"]["code"], "operation.target_busy");

            running.status = db::Status::Succeeded;
            running.finished_at = Some(Utc::now());
            db::finish_operation(&running).await.unwrap();
        }
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 1 scenario (b): while `node.remove` runs on a node, `POST /nodes/{node}/roles`
/// (including `hub`) is refused with `409 operation.target_busy` so it cannot slip in and
/// bypass `node.hub_removal_forbidden`.
#[test]
fn role_add_hub_is_refused_during_node_remove() {
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-node-lock-b-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let remove_id = laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        db::insert_node("x", "10.0.0.42", &[], Utc::now())
            .await
            .unwrap();
        db::record_seal_key("x", &agent.seal_key("x"))
            .await
            .unwrap();
        crate::presence::test_seen("x", "0.1.0", Utc::now())
            .await
            .unwrap();

        agent.hold_kind(action::NODE_REMOVE);
        let (status, remove_op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/x",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{remove_op}");
        for _ in 0..200 {
            if agent.runs().iter().any(|r| r.kind == action::NODE_REMOVE) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(agent.runs().iter().any(|r| r.kind == action::NODE_REMOVE));

        // Concurrent role add for `hub` must be refused with 409 operation.target_busy.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/x/roles",
            Some(json!({"role": "hub"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::get_role("x", "hub").await.unwrap().is_none());

        // A second node:remove on `x` is also refused with 409 operation.target_busy.
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/x",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");

        remove_op["data"]["id"].as_str().unwrap().to_owned()
    }));
    // A fresh Hub does not resume the short node.remove: it ends interrupted, the node stays, and its removal
    // claim is released so node:remove runs again.
    agent.hold(false);
    let restarted = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(restarted.scope(async || {
        let state = state(&restarted).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &remove_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error"], crate::operations::interrupt::ERROR);
        assert!(db::get_node("x").await.unwrap().is_some());
        assert!(!db::node_removal::claimed("x").await.unwrap());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 1 scenario (c): during `node.add`, concurrent `POST /nodes/{node}/roles` is refused
/// with `409 operation.target_busy`, and `node.add`'s role loop and `fail_pending_roles` touch
/// only `target.roles` (never installing or clobbering unrelated roles in `node_roles`).
#[test]
fn node_add_fences_role_add_and_only_touches_its_own_target_roles() {
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-node-lock-c-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
        action::ROLE_ADD if params["role"] == "app-prod" => Err("simulated role failure".into()),
        action::ROLE_ADD => Ok(json!({"role": params["role"]})),
        _ => Ok(json!({})),
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;

        // 1. Admission fence: while node.add is running on `n1`, POST /nodes/n1/roles refuses with 409 operation.target_busy.
        let (status, op) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": "n1", "host": "10.0.0.43", "wireguard_ip": "10.44.0.43", "ssh_host_fingerprint": FP, "roles": ["app-dev"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n1/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::get_role("n1", "database").await.unwrap().is_none());

        // 2. Role loop isolation: even if an unrelated `pending` role exists in `node_roles`,
        // `node.add` only installs its own `target.roles` and never touches the foreign role.
        db::set_role("n1", "database", "pending", Utc::now()).await.unwrap();
        while db::get_node("n1").await.unwrap().unwrap().nats_key.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        db::record_seal_key("n1", &agent.seal_key("n1")).await.unwrap();
        crate::presence::test_seen("n1", "0.1.0", Utc::now()).await.unwrap();
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let installed: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::ROLE_ADD && r.node == "n1")
            .map(|r| r.params["role"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(installed, vec!["app-dev"]);
        assert_eq!(db::get_role("n1", "app-dev").await.unwrap().unwrap().status, "active");
        assert_eq!(
            db::get_role("n1", "database").await.unwrap().unwrap().status,
            "pending",
            "node.add must not touch roles outside target.roles"
        );

        // 3. Failure isolation: when `node.add` fails, `fail_pending_roles` only marks its own
        // `target.roles` failed and never clobbers an unrelated `pending` role.
        let (status, op2) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": "n2", "host": "10.0.0.44", "wireguard_ip": "10.44.0.44", "ssh_host_fingerprint": FP, "roles": ["app-prod", "ingress"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op2}");
        db::set_role("n2", "database", "pending", Utc::now()).await.unwrap();
        while db::get_node("n2").await.unwrap().unwrap().nats_key.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        db::record_seal_key("n2", &agent.seal_key("n2")).await.unwrap();
        crate::presence::test_seen("n2", "0.1.0", Utc::now()).await.unwrap();
        let done2 = finished(&state, op2["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done2["status"], "failed", "{done2}");
        assert_eq!(db::get_role("n2", "app-prod").await.unwrap().unwrap().status, "failed");
        assert_eq!(db::get_role("n2", "ingress").await.unwrap().unwrap().status, "failed");
        assert_eq!(
            db::get_role("n2", "database").await.unwrap().unwrap().status,
            "pending",
            "fail_pending_roles must not clobber roles outside target.roles"
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 5: when `websockets::apply_on` fails after `role.add` succeeds (registry failure or
/// non-private host), `apply_role` marks the `websocket` role `failed` (never `active`), so a
/// retry is admitted instead of answering `409 role.exists` and a non-private-host websocket node
/// never poisons `websocket:app:*` with `422`.
#[test]
fn websocket_role_add_listener_failure_leaves_role_failed_and_retryable() {
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = std::env::temp_dir().join(format!("orbit-ws-apply-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    static FAIL_LISTENER: AtomicBool = AtomicBool::new(true);
    FAIL_LISTENER.store(true, Ordering::SeqCst);
    let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
        action::ROLE_ADD => Ok(json!({"role": params["role"]})),
        action::WEBSOCKET_LISTENER => {
            if FAIL_LISTENER.load(Ordering::SeqCst) {
                Err("listener timeout".into())
            } else {
                Ok(json!({
                    "epoch": "e1",
                    "revision": params["snapshot"]["revision"],
                    "listener": {"bridge_address": "10.253.0.1"},
                }))
            }
        }
        _ => Ok(json!({})),
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;

        // 1. Listener setup failure on a private-host node leaves role `failed` and retryable.
        db::insert_node("ws", "10.0.0.50", &[], Utc::now())
            .await
            .unwrap();
        db::record_seal_key("ws", &agent.seal_key("ws"))
            .await
            .unwrap();
        crate::presence::test_seen("ws", "0.1.0", Utc::now())
            .await
            .unwrap();

        let (status, op1) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/ws/roles",
            Some(json!({"role": "websocket"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op1}");
        let done1 = finished(&state, op1["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done1["status"], "failed", "{done1}");
        assert!(
            done1["error"]
                .as_str()
                .unwrap_or_default()
                .contains("websocket listener on ws"),
            "{done1}"
        );
        assert_eq!(
            db::get_role("ws", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed",
            "websocket role must not be marked active when apply_on fails"
        );

        // Retry succeeds once listener setup works (not refused with 409 role.exists).
        FAIL_LISTENER.store(false, Ordering::SeqCst);
        let (status, op2) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/ws/roles",
            Some(json!({"role": "websocket"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op2}");
        let done2 = finished(&state, op2["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done2["status"], "succeeded", "{done2}");
        assert_eq!(
            db::get_role("ws", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert!(
            crate::db::websockets::node_records()
                .await
                .unwrap()
                .iter()
                .any(|r| r.node == "ws")
        );

        // 2. Non-private-host websocket node fails apply_on -> role stays `failed` (not `active`),
        // so `POST /api/v1/websocket-apps` does not fail with 422.
        db::delete_role("ws", "websocket").await.unwrap();
        db::insert_node("ws-pub", "203.0.113.10", &[], Utc::now())
            .await
            .unwrap();
        db::record_seal_key("ws-pub", &agent.seal_key("ws-pub"))
            .await
            .unwrap();
        crate::presence::test_seen("ws-pub", "0.1.0", Utc::now())
            .await
            .unwrap();

        let (status, op3) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/ws-pub/roles",
            Some(json!({"role": "websocket"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op3}");
        let done3 = finished(&state, op3["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done3["status"], "failed", "{done3}");
        assert_eq!(
            db::get_role("ws-pub", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );

        let (status, app_res) = call(
            &state,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{app_res}");
        assert_eq!(app_res["error"]["code"], "websocket.runtime_unavailable");
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 3 (re-enroll): a `node:add` for a `vpn` node that fails during SSH bootstrap before
/// check-in leaves a failed role with no agent. Re-calling `node:add` re-enrolls the existing
/// node in place (updating its host and resetting roles to `pending`) and succeeds once the agent
/// checks in; once checked in, a further `node:add` refuses with `409 node.exists`.
#[test]
fn failed_never_checked_in_vpn_node_can_be_reenrolled() {
    use std::sync::Arc;

    let dir =
        std::env::temp_dir().join(format!("orbit-node-reenroll-vpn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"ok": true})));

    // 1. First node:add fails at SSH bootstrap before check-in.
    let failing_bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap {
        outcome: Some("ssh connection refused".into()),
        ..Default::default()
    });
    let first = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), failing_bootstrap);
    laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let (status, op1) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub",
                "host": "10.0.0.10",
                "wireguard_ip": "10.44.0.10",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op1}");
        let done1 = finished(&state, op1["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done1["status"], "failed", "{done1}");
        let failed_node = db::get_node("hub").await.unwrap().unwrap();
        assert!(!failed_node.has_checked_in());
        // `dns` is enrolled next to `vpn` and fails with it.
        let mut roles: Vec<_> = failed_node
            .roles
            .iter()
            .map(|r| (r.role.as_str(), r.status.as_str()))
            .collect();
        roles.sort_unstable();
        assert_eq!(roles, [("dns", "failed"), ("vpn", "failed")]);
    }));

    // 2. Re-enrolling the never-checked-in vpn node succeeds and updates its host.
    let ok_bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let second = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), ok_bootstrap);
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        let (status, op2) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub",
                "host": "10.0.0.11",
                "wireguard_ip": "10.44.0.11",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op2}");
        let op2_id = op2["data"]["id"].as_str().unwrap().to_owned();
        for _ in 0..500 {
            if db::get_node("hub")
                .await
                .unwrap()
                .is_some_and(|n| n.nats_key.is_some())
            {
                db::record_seal_key("hub", &agent.seal_key("hub"))
                    .await
                    .unwrap();
                crate::presence::test_seen("hub", "0.1.0", Utc::now())
                    .await
                    .unwrap();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let done2 = finished(&state, &op2_id).await;
        assert_eq!(done2["status"], "succeeded", "{done2}");
        let enrolled = db::get_node("hub").await.unwrap().unwrap();
        assert_eq!(enrolled.host, "10.0.0.11");
        assert!(enrolled.has_checked_in());
        assert_eq!(enrolled.roles[0].status, "active");

        // 3. Once the node has checked in, a further node:add refuses with 409 node.exists.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub",
                "host": "10.0.0.11",
                "wireguard_ip": "10.44.0.11",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.exists");
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 3 (cleanup & fleet unblock): a failed never-checked-in `vpn` or `hub` node
/// (including after heartbeat timeout when `nats_key` was stored) can be removed with
/// `offline: true` + `force: true` and does not block another node from taking that singleton
/// role, while an in-flight `pending` enrollment and any checked-in holder still block the fleet
/// and forbid removal.
#[test]
fn failed_never_checked_in_vpn_and_hub_can_be_removed_offline_and_do_not_block_fleet() {
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("orbit-node-unblock-r3-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"ok": true})));
    let gate = Arc::new(tokio::sync::Notify::new());
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap {
        gate: Some(Arc::clone(&gate)),
        ..Default::default()
    });

    let app = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), bootstrap);
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;

        // Seed failed never-checked-in `vpn` and `hub` nodes (simulating bootstrap failure or
        // heartbeat timeout with `nats_key` set, `seal_key`/`version` null).
        db::insert_node("hub-1", "10.0.0.10", &["vpn".into()], Utc::now())
            .await
            .unwrap();
        db::set_nats_key("hub-1", "NFAKEKEYHUB1").await.unwrap();
        db::fail_pending_roles("hub-1", &["vpn".into()])
            .await
            .unwrap();

        db::insert_node("gw-1", "10.0.0.20", &["hub".into()], Utc::now())
            .await
            .unwrap();
        db::fail_pending_roles("gw-1", &["hub".into()])
            .await
            .unwrap();

        // 1. Another node can take `vpn` despite failed never-checked-in `hub-1`.
        let (status, op_hub2) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub-2",
                "host": "10.0.0.12",
                "wireguard_ip": "10.44.0.12",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op_hub2}");

        // While `hub-2`'s enrollment is in flight (`pending`), a third node is still refused.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub-3",
                "host": "10.0.0.13",
                "wireguard_ip": "10.44.0.13",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "node.role_conflict");
        assert_eq!(
            res["error"]["message"],
            "Role [vpn] is already assigned to node [hub-2]."
        );

        // 2. Online removal of `hub-1` refuses `node.unreachable`; `offline + force` succeeds.
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/hub-1",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.unreachable");

        let (status, op_del_hub1) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/hub-1",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op_del_hub1}");
        let done = finished(&state, op_del_hub1["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(db::get_node("hub-1").await.unwrap().is_none());

        // 3. Another node can take `hub` (via node:role:add) despite failed never-checked-in `gw-1`,
        // and `gw-1` can be removed with `offline + force`.
        db::insert_node("gw-2", "10.0.0.22", &[], Utc::now())
            .await
            .unwrap();
        db::record_seal_key("gw-2", &agent.seal_key("gw-2"))
            .await
            .unwrap();
        crate::presence::test_seen("gw-2", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (status, op_gw2) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/gw-2/roles",
            Some(json!({"role": "hub"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op_gw2}");
        let done = finished(&state, op_gw2["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (status, op_del_gw1) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/gw-1",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op_del_gw1}");
        let done = finished(&state, op_del_gw1["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(db::get_node("gw-1").await.unwrap().is_none());

        // 4. Contrast: a checked-in node with a `failed` Hub role (here under its former name) or `vpn` role still forbids
        // offline+force removal and still blocks another node.
        db::set_role("gw-2", orbit_proto::LEGACY_HUB_ROLE, "failed", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/gw-2",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.hub_removal_forbidden");

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "gw-3",
                "host": "10.0.0.23",
                "wireguard_ip": "10.44.0.23",
                "ssh_host_fingerprint": FP,
                "roles": ["hub"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "node.role_conflict");

        // Let hub-2 finish so background tasks settle cleanly before removing the temp dir.
        gate.notify_waiters();
        for _ in 0..500 {
            if db::get_node("hub-2")
                .await
                .unwrap()
                .is_some_and(|n| n.nats_key.is_some())
            {
                db::record_seal_key("hub-2", &agent.seal_key("hub-2"))
                    .await
                    .unwrap();
                crate::presence::test_seen("hub-2", "0.1.0", Utc::now())
                    .await
                    .unwrap();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let done_hub2 = finished(&state, op_hub2["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done_hub2["status"], "succeeded", "{done_hub2}");
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Round-4 Finding 1a: when `node:add` times out waiting for the first heartbeat after SSH
/// bootstrap stored `nats_key`, it revokes `nats_key` so the auth callout refuses that key and
/// heartbeat intake refuses any late check-in (even from a lingering NATS session). By contrast,
/// a `node:add` that fails after check-in (for example, during `role.add`) keeps `nats_key` valid.
#[test]
fn node_add_heartbeat_timeout_revokes_nats_key_and_refuses_late_checkin() {
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("orbit-node-r4-f1a-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);

    // Phase 1: heartbeat timeout (node_add_timeout = 0s) after SSH bootstrap succeeds.
    let bootstrap1 = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let agent1 = crate::bus::fake::Agent::new(|_, _| Ok(json!({"ok": true})));
    let env1 = laravel::config::Env::from_iter([
        ("APP_ENV", "testing".to_owned()),
        ("APP_KEY", key.clone()),
    ]);
    let app1 = crate::app::configure(
        "127.0.0.1:8080",
        env1,
        crate::app::sqlite(path.to_str().unwrap()),
    )
    .with_services({
        let agent = Arc::clone(&agent1);
        let bootstrap = Arc::clone(&bootstrap1);
        move |services| {
            services.singleton(move |_| {
                let agent = Arc::clone(&agent);
                let bootstrap = Arc::clone(&bootstrap);
                async move {
                    let mut state = crate::AppState::offline().await;
                    state.node_add_timeout = TimeDelta::zero();
                    state.bus = Arc::new(
                        crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                            .with_agent(agent),
                    );
                    state.bootstrap = bootstrap;
                    Ok(state)
                }
            });
        }
    })
    .create();

    laravel::testing::__run(app1.scope(async || {
        crate::app::migrate().await.unwrap();
        seed_serving().await.unwrap();
        let state = state(&app1).await;

        let (status, op) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub-1",
                "host": "10.0.0.10",
                "wireguard_ip": "10.44.0.10",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("no heartbeat from node hub-1"),
            "{done}"
        );

        let issued_seed = bootstrap1.seeds.lock().unwrap()[0].clone();
        let issued_pub = nkeys::KeyPair::from_seed(&issued_seed)
            .unwrap()
            .public_key();

        let hub1 = db::get_node("hub-1").await.unwrap().unwrap();
        assert_eq!(
            hub1.nats_key, None,
            "nats_key must be cleared when node.add times out before check-in"
        );
        assert!(!hub1.has_checked_in());
        assert_eq!(hub1.roles[0].status, "failed");
        assert_eq!(db::node_by_nats_key(&issued_pub).await.unwrap(), None);

        // NATS auth callout refuses the revoked key.
        let auth = state
            .nats_keys
            .test_authorize_seed(&state.subject_prefix, &issued_seed)
            .await;
        assert_eq!(auth["nats"]["error"], "nats.node_unknown", "{auth}");
        assert!(auth["nats"].get("jwt").is_none(), "{auth}");

        // Even if a late NodeState arrives on NATS (e.g. from a lingering JWT), intake refuses it.
        let now = Utc::now();
        let late_state: orbit_proto::state::NodeState = serde_json::from_value(json!({
            "node": "hub-1",
            "observed_at": now,
            "roles": {},
            "tools": {},
            "settings": "s",
            "agent": {
                "version": "0.1.0",
                "started_at": now,
                "seal_key": orbit_proto::seal::SealKey::generate().public(),
            },
        }))
        .unwrap();
        crate::presence::test_node_state_put(&state, late_state, Utc::now(), true).await;

        let hub1 = db::get_node("hub-1").await.unwrap().unwrap();
        assert!(
            !hub1.has_checked_in(),
            "late heartbeat must not check in a node whose NATS key was revoked"
        );
        assert_eq!(hub1.seal_key, None);
        assert!(state.presence.newest("hub-1").is_none());

        // hub-1 can still be removed offline+force even with its failed vpn role.
        let (status, del) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/hub-1",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{del}");
        let del_done = finished(&state, del["data"]["id"].as_str().unwrap()).await;
        assert_eq!(del_done["status"], "succeeded", "{del_done}");
        assert!(db::get_node("hub-1").await.unwrap().is_none());
    }));

    // Phase 2 (contrast): when node:add fails AFTER check-in (during role.add), nats_key stays valid.
    let bootstrap2 = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let agent2 = crate::bus::fake::Agent::new(|kind, _| {
        if kind == orbit_proto::action::ROLE_ADD {
            Err("apt install failed".into())
        } else {
            Ok(json!({"ok": true}))
        }
    });
    let app2 =
        crate::app::testing_on_with(&path, &key, Arc::clone(&agent2), Arc::clone(&bootstrap2));
    laravel::testing::__run(app2.scope(async || {
        let state = state(&app2).await;
        let (status, op) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub-2",
                "host": "10.0.0.12",
                "wireguard_ip": "10.44.0.12",
                "ssh_host_fingerprint": FP,
                "roles": ["database"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        for _ in 0..500 {
            if db::get_node("hub-2")
                .await
                .unwrap()
                .is_some_and(|n| n.nats_key.is_some())
            {
                let now = Utc::now();
                let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
                    "node": "hub-2",
                    "observed_at": now,
                    "roles": {},
                    "tools": {},
                    "settings": "s",
                    "agent": {
                        "version": "0.1.0",
                        "started_at": now,
                        "seal_key": agent2.seal_key("hub-2"),
                    },
                }))
                .unwrap();
                crate::presence::test_node_state_put(&state, observed, Utc::now(), true).await;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        let issued_seed = bootstrap2.seeds.lock().unwrap()[0].clone();
        let hub2 = db::get_node("hub-2").await.unwrap().unwrap();
        assert!(hub2.has_checked_in());
        assert!(
            hub2.nats_key.is_some(),
            "post-check-in role.add failure must keep nats_key valid"
        );
        let auth = state
            .nats_keys
            .test_authorize_seed(&state.subject_prefix, &issued_seed)
            .await;
        assert!(auth["nats"].get("jwt").is_some(), "{auth}");
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Round-4 Finding 2a: when `node:role:remove` fails after the agent may have changed the host
/// (such as a `caddy-reload` error after stopping Reverb and deleting sites, a send timeout, or a
/// mid-removal error on `app-dev`/`database`), the role is marked `failed` (never restored to
/// `active`) and any `websocket_nodes` routing record is removed so WebSocket operations and
/// Instance attach stop choosing the node.
#[test]
fn role_remove_partial_failure_marks_role_failed_and_clears_websocket_nodes() {
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("orbit-node-r4-f2a-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        assert_eq!(kind, orbit_proto::action::ROLE_REMOVE);
        match params["role"].as_str() {
            Some("websocket") => Err(
                "script caddy-reload: sh exited with exit status: 1: caddy reload failed".into(),
            ),
            Some("app-dev") => {
                Err("remove instance host orbit-instances: incus.api_failed: DELETE /1.0/storage-pools/orbit-instances".into())
            }
            Some("database") => Err("node db1 did not answer within 1800s".into()),
            other => Err(format!("unexpected role {other:?}").into()),
        }
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;

        // 1. websocket role fails mid-removal (caddy-reload after Reverb stopped):
        // role becomes `failed` and `websocket_nodes` row is deleted.
        db::insert_node("ws1", "10.0.0.10", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("ws1", "websocket", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key("ws1", &agent.seal_key("ws1"))
            .await
            .unwrap();
        crate::presence::test_seen("ws1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let v = db::websockets::version().await.unwrap();
        db::websockets::record_node(&db::websockets::NodeRecord {
            node: "ws1".into(),
            epoch: v.epoch,
            revision: v.revision,
            address: "10.0.0.10".into(),
            bridge_address: Some("10.253.0.1".into()),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        assert_eq!(db::websockets::node_records().await.unwrap().len(), 1);

        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/ws1/roles/websocket",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");

        let role = db::get_role("ws1", "websocket").await.unwrap().unwrap();
        assert_eq!(
            role.status, "failed",
            "partial role removal failure must mark role failed, not restore active"
        );
        let raw_ws_rows: i64 = db::sql("SELECT COUNT(*) FROM websocket_nodes WHERE node = (SELECT id FROM nodes WHERE name = 'ws1')")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            raw_ws_rows, 0,
            "websocket_nodes row must be deleted when websocket role removal fails partway"
        );
        assert!(db::websockets::node_records().await.unwrap().is_empty());
        assert!(
            crate::operations::attach::listener_for(
                "ws1",
                &db::websockets::node_records().await.unwrap()
            )
            .is_none()
        );

        // 2. app-dev fails after Mailpit was removed -> role marked `failed`.
        db::insert_node("dev1", "10.0.0.11", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("dev1", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key("dev1", &agent.seal_key("dev1"))
            .await
            .unwrap();
        crate::presence::test_seen("dev1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/dev1/roles/app-dev",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            db::get_role("dev1", "app-dev")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );

        // 3. database with purge_data times out -> role marked `failed`.
        db::insert_node("db1", "10.0.0.12", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("db1", "database", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key("db1", &agent.seal_key("db1"))
            .await
            .unwrap();
        crate::presence::test_seen("db1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/db1/roles/database",
            Some(json!({"force": true, "purge_data": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            db::get_role("db1", "database")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Round-4 Finding 2b: agent refusals before any host change (`instance.host_busy`,
/// `host.lock_busy`, expired/unopened orders) and pre-contact refusals (`role_refusal`,
/// `require_online`) keep the role's previous status (`active` or `failed`) and preserve its
/// `websocket_nodes` row.
#[test]
fn role_remove_refusal_before_change_keeps_previous_status_and_routing() {
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("orbit-node-r4-f2b-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        assert_eq!(kind, orbit_proto::action::ROLE_REMOVE);
        match params["role"].as_str() {
            Some("app-dev") => Err(
                "instance host orbit-instances free: instance.host_busy: Incus project orbit-instances still holds Instance containers; destroy the Instances first"
                    .into(),
            ),
            Some("app-prod") => Err("order expired before the node ran it".into()),
            Some("websocket") => {
                Err(orbit_proto::ActionError::coded("host.lock_busy", "/var/lib/orbit/agent/roles.lock is held"))
            }
            other => Err(format!("unexpected role {other:?}").into()),
        }
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;

        // 1. `instance.host_busy` from agent keeps `active` active (and `failed` failed).
        db::insert_node("dev1", "10.0.0.10", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("dev1", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key("dev1", &agent.seal_key("dev1"))
            .await
            .unwrap();
        crate::presence::test_seen("dev1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/dev1/roles/app-dev",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            db::get_role("dev1", "app-dev")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active",
            "instance.host_busy refusal must restore active"
        );

        // When previous was `failed`, the same refusal keeps `failed`.
        db::set_role("dev1", "app-dev", "failed", Utc::now())
            .await
            .unwrap();
        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/dev1/roles/app-dev",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            db::get_role("dev1", "app-dev")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );

        // 2. Expired order refused before running keeps `active`.
        db::insert_node("prod1", "10.0.0.11", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("prod1", "app-prod", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key("prod1", &agent.seal_key("prod1"))
            .await
            .unwrap();
        crate::presence::test_seen("prod1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/prod1/roles/app-prod",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            db::get_role("prod1", "app-prod")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );

        // 3. `host.lock_busy` refusal on `websocket` keeps `active` AND keeps `websocket_nodes`.
        db::insert_node("ws1", "10.0.0.12", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("ws1", "websocket", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key("ws1", &agent.seal_key("ws1"))
            .await
            .unwrap();
        crate::presence::test_seen("ws1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let v = db::websockets::version().await.unwrap();
        db::websockets::record_node(&db::websockets::NodeRecord {
            node: "ws1".into(),
            epoch: v.epoch,
            revision: v.revision,
            address: "10.0.0.12".into(),
            bridge_address: None,
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        let (status, op) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/ws1/roles/websocket",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            db::get_role("ws1", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert_eq!(db::websockets::node_records().await.unwrap().len(), 1);
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Round-5 Finding (scenario a): `POST /api/v1/nodes/{node}/credentials` refuses a never-joined
/// node (including a `hub-1` whose key was revoked on heartbeat timeout and superseded by `hub-2`
/// as `vpn` holder), an unkeyed node, and non-Linux operator devices with `409
/// node.agent_rekey_ineligible`, while still allowing re-keying an active checked-in managed Linux
/// node (including a repeat re-key before the next heartbeat if the one-time seed was lost).
#[test]
fn credentials_refuses_superseded_never_joined_and_ineligible_nodes() {
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("orbit-node-r5-a-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);

    let bootstrap1 = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"ok": true})));
    let env1 = laravel::config::Env::from_iter([
        ("APP_ENV", "testing".to_owned()),
        ("APP_KEY", key.clone()),
    ]);
    let app1 = crate::app::configure(
        "127.0.0.1:8080",
        env1,
        crate::app::sqlite(path.to_str().unwrap()),
    )
    .with_services({
        let agent = Arc::clone(&agent);
        let bootstrap = Arc::clone(&bootstrap1);
        move |services| {
            services.singleton(move |_| {
                let agent = Arc::clone(&agent);
                let bootstrap = Arc::clone(&bootstrap);
                async move {
                    let mut state = crate::AppState::offline().await;
                    state.node_add_timeout = TimeDelta::zero();
                    state.bus = Arc::new(
                        crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                            .with_agent(agent),
                    );
                    state.bootstrap = bootstrap;
                    Ok(state)
                }
            });
        }
    })
    .create();

    // 1. hub-1 fails node:add on heartbeat timeout: key revoked, vpn role failed.
    laravel::testing::__run(app1.scope(async || {
        crate::app::migrate().await.unwrap();
        seed_serving().await.unwrap();
        let state = state(&app1).await;
        let (status, op) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub-1",
                "host": "10.0.0.10",
                "wireguard_ip": "10.44.0.10",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
    }));

    // 2. hub-2 enrolls and supersedes hub-1 as vpn holder; hub-1 credentials must be refused.
    let bootstrap2 = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let app2 =
        crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap2));
    laravel::testing::__run(app2.scope(async || {
        let state = state(&app2).await;
        let (status, op) = call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "hub-2",
                "host": "10.0.0.11",
                "wireguard_ip": "10.44.0.11",
                "ssh_host_fingerprint": FP,
                "roles": ["vpn"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        for _ in 0..500 {
            if db::get_node("hub-2")
                .await
                .unwrap()
                .is_some_and(|n| n.nats_key.is_some())
            {
                let now = Utc::now();
                let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
                    "node": "hub-2",
                    "observed_at": now,
                    "roles": {},
                    "tools": {},
                    "settings": "s",
                    "agent": {
                        "version": "0.1.0",
                        "started_at": now,
                        "seal_key": agent.seal_key("hub-2"),
                    },
                }))
                .unwrap();
                crate::presence::test_node_state_put(&state, observed, now, true).await;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let done = finished(&state, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // Scenario (a): superseded never-joined hub-1 is refused with 409 node.agent_rekey_ineligible.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/hub-1/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.agent_rekey_ineligible", "{res}");
        assert!(res.get("credentials").is_none(), "{res}");
        let hub1 = db::get_node("hub-1").await.unwrap().unwrap();
        assert_eq!(hub1.nats_key, None);
        assert!(!hub1.has_checked_in());

        // Never-joined Linux node even with a nats_key set is refused.
        db::insert_node("unjoined", "10.0.0.20", &[], Utc::now())
            .await
            .unwrap();
        let unjoined_key = nkeys::KeyPair::new_user().public_key();
        db::set_nats_key("unjoined", &unjoined_key).await.unwrap();
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/unjoined/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.agent_rekey_ineligible", "{res}");
        assert_eq!(
            db::get_node("unjoined")
                .await
                .unwrap()
                .unwrap()
                .nats_key
                .as_deref(),
            Some(unjoined_key.as_str())
        );

        // Checked-in Linux node without a recorded nats_key verifier is refused.
        db::insert_node("no-verifier", "10.0.0.21", &[], Utc::now())
            .await
            .unwrap();
        crate::presence::test_heartbeat("no-verifier", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/no-verifier/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.agent_rekey_ineligible", "{res}");
        assert_eq!(
            db::get_node("no-verifier").await.unwrap().unwrap().nats_key,
            None
        );

        // Non-Linux operator devices (macos, ipados) are refused even if keyed and checked in.
        for platform in ["macos", "ipados"] {
            let name = format!("dev-{platform}");
            db::insert_node(&name, "10.0.0.22", &[], Utc::now())
                .await
                .unwrap();
            db::node_settings::set_platform(&name, platform)
                .await
                .unwrap();
            let k = nkeys::KeyPair::new_user().public_key();
            db::set_nats_key(&name, &k).await.unwrap();
            crate::presence::test_heartbeat(&name, Utc::now())
                .await
                .unwrap();
            let (status, res) = call(
                &state,
                Method::POST,
                &format!("/api/v1/nodes/{name}/credentials"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{platform}: {res}");
            assert_eq!(res["error"]["code"], "node.agent_rekey_ineligible", "{res}");
            assert_eq!(
                db::get_node(&name)
                    .await
                    .unwrap()
                    .unwrap()
                    .nats_key
                    .as_deref(),
                Some(k.as_str())
            );
        }

        // Normal re-key of checked-in managed Linux node hub-2 still succeeds, and a second
        // re-key before the next heartbeat (operator lost the one-time seed) also succeeds.
        let orig_key = db::get_node("hub-2")
            .await
            .unwrap()
            .unwrap()
            .nats_key
            .unwrap();
        let (status, res1) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/hub-2/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res1}");
        let seed1 = res1["credentials"]["nats_seed"].as_str().unwrap();
        let pub1 = nkeys::KeyPair::from_seed(seed1).unwrap().public_key();
        assert_ne!(pub1, orig_key);
        assert_eq!(res1["data"]["nats_key"], pub1);
        assert_eq!(res1["data"]["seal_key"], Value::Null);

        let (status, res2) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/hub-2/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res2}");
        let seed2 = res2["credentials"]["nats_seed"].as_str().unwrap();
        let pub2 = nkeys::KeyPair::from_seed(seed2).unwrap().public_key();
        assert_ne!(pub2, pub1);
        assert_eq!(res2["data"]["nats_key"], pub2);
        assert_eq!(res2["data"]["seal_key"], Value::Null);
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Round-5 Finding (scenario b): `POST /api/v1/nodes/{node}/credentials` refuses with `409
/// operation.target_busy` while `node.add` (or any other node Operation, live, resumed, or
/// durably running in SQLite) holds the node, preserving `nats_key` and `seal_key` so the running
/// `node.add` finishes cleanly; once it finishes, re-keying succeeds.
#[test]
fn credentials_refuses_while_node_add_or_node_operation_runs() {
    use orbit_proto::action;
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("orbit-node-r5-b-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);

    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"ok": true})));
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let make_app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    let send_heartbeat = async |state: &TestState, agent: &Arc<crate::bus::fake::Agent>| {
        let now = Utc::now();
        let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
            "node": "app-1",
            "observed_at": now,
            "roles": {},
            "tools": {},
            "settings": "s",
            "agent": {
                "version": "0.1.0",
                "started_at": now,
                "seal_key": agent.seal_key("app-1"),
            },
        }))
        .unwrap();
        crate::presence::test_node_state_put(state, observed, now, true).await;
    };

    // 1. Start node.add with node.setup held; call credentials both before check-in and after
    //    check-in while node.setup is in flight.
    let app1 = make_app();
    let (add_id, boot_nats_key, expected_seal_key) =
        laravel::testing::__run(app1.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&app1).await;
            agent.hold_kind(action::NODE_SETUP);

            let (status, op) = call(
                &state,
                Method::POST,
                "/api/v1/nodes",
                Some(json!({
                    "name": "app-1",
                    "host": "10.0.0.30",
                    "wireguard_ip": "10.44.0.30",
                    "ssh_host_fingerprint": FP,
                    "roles": ["database"],
                })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{op}");
            let op_id = op["data"]["id"].as_str().unwrap().to_owned();

            // Wait until SSH bootstrap wrote nats_key.
            let mut nats_key = None;
            for _ in 0..500 {
                if let Some(k) = db::get_node("app-1")
                    .await
                    .unwrap()
                    .and_then(|n| n.nats_key)
                {
                    nats_key = Some(k);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let nats_key = nats_key.expect("bootstrap stores nats_key");

            // Refused with 409 operation.target_busy before check-in while node.add runs.
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/app-1/credentials",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "operation.target_busy", "{res}");
            assert_eq!(
                db::get_node("app-1")
                    .await
                    .unwrap()
                    .unwrap()
                    .nats_key
                    .as_deref(),
                Some(nats_key.as_str())
            );

            // Deliver first heartbeat so app-1 checks in and node.setup runs (held by agent).
            send_heartbeat(&state, &agent).await;
            for _ in 0..500 {
                if agent.runs().iter().any(|r| r.kind == action::NODE_SETUP) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(agent.runs().iter().any(|r| r.kind == action::NODE_SETUP));
            let seal_key = db::node_seal_key("app-1").await.unwrap().unwrap().unwrap();

            // Refused with 409 operation.target_busy mid-run after check-in; seal_key stays intact.
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/app-1/credentials",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "operation.target_busy", "{res}");
            let mid = db::get_node("app-1").await.unwrap().unwrap();
            assert_eq!(mid.nats_key.as_deref(), Some(nats_key.as_str()));
            assert_eq!(mid.seal_key.as_deref(), Some(seal_key.as_str()));

            (op_id, nats_key, seal_key)
        }));

    // 2. Hub restarts before resume (durable SQLite running node.add, empty node_locks) and
    //    after resume while node.setup is still held: credentials still refuses with 409
    //    operation.target_busy and keeps seal_key intact.
    let app2 = make_app();
    laravel::testing::__run(app2.scope(async || {
        let state = state(&app2).await;

        // Before resume (in-memory node_locks is empty, only durable SQLite row exists).
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/app-1/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy", "{res}");

        // After resume while node.setup is still held.
        crate::operations::resume(&state).await.unwrap();
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/app-1/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy", "{res}");
        let mid = db::get_node("app-1").await.unwrap().unwrap();
        assert_eq!(mid.nats_key.as_deref(), Some(boot_nats_key.as_str()));
        assert_eq!(mid.seal_key.as_deref(), Some(expected_seal_key.as_str()));
    }));

    // 3. Release node.setup and finish the resumed node.add: it succeeds without losing seal_key.
    agent.hold(false);
    let app3 = make_app();
    laravel::testing::__run(app3.scope(async || {
        let state = state(&app3).await;
        send_heartbeat(&state, &agent).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &add_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            db::get_role("app-1", "database")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );

        // Durable running Operations across all holding node kinds refuse credentials with 409.
        orbit_hub_core::testing::ensure_node("other").await;
        for (op_node, op_kind, op_input) in [
            ("app-1", crate::operations::kind::NODE_ADD, json!({})),
            ("app-1", crate::operations::kind::NODE_REMOVE, json!({})),
            (
                "app-1",
                crate::operations::kind::ROLE_ADD,
                json!({"role": "app-dev"}),
            ),
            (
                "app-1",
                crate::operations::kind::ROLE_REMOVE,
                json!({"role": "database"}),
            ),
            (
                "app-1",
                crate::operations::relocate::KIND,
                json!({"role": orbit_proto::LEGACY_HUB_ROLE, "from": "other"}),
            ),
            (
                "other",
                crate::operations::relocate::KIND,
                json!({"role": orbit_proto::LEGACY_HUB_ROLE, "from": "app-1"}),
            ),
            ("app-1", crate::operations::kind::NODE_CONVERGE, json!({})),
            (
                "*",
                crate::operations::kind::NODE_CONVERGE,
                json!({"nodes": ["app-1"]}),
            ),
        ] {
            let running = crate::operations::record(op_node, op_kind, op_input)
                .await
                .unwrap();
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/app-1/credentials",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{op_kind}: {res}");
            assert_eq!(res["error"]["code"], "operation.target_busy", "{op_kind}");
            let unchanged = db::get_node("app-1").await.unwrap().unwrap();
            assert_eq!(unchanged.nats_key.as_deref(), Some(boot_nats_key.as_str()));
            assert_eq!(
                unchanged.seal_key.as_deref(),
                Some(expected_seal_key.as_str())
            );
            let mut ended = running;
            ended.status = db::Status::Succeeded;
            ended.finished_at = Some(Utc::now());
            db::finish_operation(&ended).await.unwrap();
        }

        // Once no node Operation runs, normal re-key succeeds.
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/app-1/credentials",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let seed = res["credentials"]["nats_seed"].as_str().unwrap();
        let new_pub = nkeys::KeyPair::from_seed(seed).unwrap().public_key();
        assert_ne!(new_pub, boot_nats_key);
        assert_eq!(res["data"]["nats_key"], new_pub);
        assert_eq!(res["data"]["seal_key"], Value::Null);
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// After `node:remove`, the node's key in `KV_<prefix>_node_state` is purged so `get` returns
/// nothing, and re-adding the node under the same name followed by Hub reseeding does not bring
/// back the removed node's old `seal_key`.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_node_remove_purges_state_key_and_readd_does_not_reseed_old_seal_key(
    app: Application,
) {
    let server = crate::nats_auth::tests::Live::boot().await;
    let base = state(&app).await;
    let mut live = (*base).clone();
    live.nats = server.hub.clone();
    live.presence = crate::presence::Presence::default();
    live.node_states = crate::converge::NodeStates::default();

    let (old_nats_key, _) = crate::nats_auth::issue_node_key();
    db::insert_node("reused", "10.0.0.51", &[], Utc::now())
        .await
        .unwrap();
    db::set_nats_key("reused", &old_nats_key).await.unwrap();

    let wire = &*orbit_hub_core::testing::wire("reused").await;
    let store = crate::presence::bucket(&live.nats, &live.subject_prefix)
        .await
        .unwrap();
    let old_seal_key = orbit_proto::seal::SealKey::generate().public();
    let old_state_bytes = serde_json::to_vec(&json!({
        "node": wire,
        "observed_at": Utc::now(),
        "roles": {},
        "tools": {},
        "settings": "s",
        "agent": {
            "version": "0.1.0",
            "started_at": Utc::now(),
            "seal_key": old_seal_key,
        },
        "boot_id": uuid::Uuid::new_v4(),
        "seq": 1,
    }))
    .unwrap();
    let js = async_nats::jetstream::new(live.nats.clone());
    orbit_proto::kv::put(
        &js,
        orbit_proto::kv::node_state_subject(&live.subject_prefix, wire),
        old_state_bytes,
    )
    .await
    .unwrap();
    assert!(store.get(wire).await.unwrap().is_some());

    // First seed confirms the KV entry carries the old seal key into SQLite.
    crate::presence::start(&live).await.unwrap();
    let seeded = db::get_node("reused").await.unwrap().unwrap();
    assert_eq!(seeded.seal_key.as_deref(), Some(old_seal_key.as_str()));

    // Remove the node; the node-state KV key must be purged.
    orbit_hub_nodes::operations::node_remove(live.clone(), "reused".into(), true)
        .await
        .unwrap();
    assert!(
        store.get(wire).await.unwrap().is_none(),
        "node:remove must purge the node's KV_<prefix>_node_state key"
    );

    // Re-add the node under the same name with a fresh NATS key and reseed Hub before any new
    // agent put arrives; the removed node's old seal key must never come back.
    let (new_nats_key, _) = crate::nats_auth::issue_node_key();
    db::insert_node("reused", "10.0.0.52", &[], Utc::now())
        .await
        .unwrap();
    db::set_nats_key("reused", &new_nats_key).await.unwrap();

    let mut restarted = live.clone();
    restarted.presence = crate::presence::Presence::default();
    restarted.node_states = crate::converge::NodeStates::default();
    crate::presence::start(&restarted).await.unwrap();

    let readded = db::get_node("reused").await.unwrap().unwrap();
    assert_eq!(
        readded.seal_key, None,
        "reseeding Hub after re-adding a removed node must not restore the old seal key"
    );
    assert!(restarted.node_states.latest("reused").is_none());
}

/// Revoking an unjoined node after a failed `node.add` also purges any lingering key in
/// `KV_<prefix>_node_state`.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_unjoined_node_add_revoke_purges_state_key(app: Application) {
    let server = crate::nats_auth::tests::Live::boot().await;
    let base = state(&app).await;
    let mut live = (*base).clone();
    live.nats = server.hub.clone();
    live.presence = crate::presence::Presence::default();
    live.node_states = crate::converge::NodeStates::default();

    let (nats_key, _) = crate::nats_auth::issue_node_key();
    db::insert_node("unjoined", "10.0.0.61", &[], Utc::now())
        .await
        .unwrap();
    db::set_nats_key("unjoined", &nats_key).await.unwrap();

    let wire = &*orbit_hub_core::testing::wire("unjoined").await;
    let store = crate::presence::bucket(&live.nats, &live.subject_prefix)
        .await
        .unwrap();
    let stale_state_bytes = serde_json::to_vec(&json!({
        "node": wire,
        "observed_at": Utc::now(),
        "roles": {},
        "tools": {},
        "settings": "s",
        "boot_id": uuid::Uuid::new_v4(),
        "seq": 1,
    }))
    .unwrap();
    let js = async_nats::jetstream::new(live.nats.clone());
    orbit_proto::kv::put(
        &js,
        orbit_proto::kv::node_state_subject(&live.subject_prefix, wire),
        stale_state_bytes,
    )
    .await
    .unwrap();
    assert!(store.get(wire).await.unwrap().is_some());

    let target = crate::bootstrap::Target {
        name: "unjoined".into(),
        host: "10.0.0.61".into(),
        ssh_port: 22,
        ssh_user: "root".into(),
        ssh_key: "default".into(),
        login_user: "orbit".into(),
        http_port: 80,
        https_port: 443,
        ssh_host_fingerprint: "SHA256:test".into(),
        harden_ssh: false,
        instance_proxy: None,
        roles: Vec::new(),
        settings: orbit_proto::RoleSettings::default(),
    };
    let res = orbit_hub_nodes::operations::node_add(
        live.clone(),
        target,
        Utc::now(),
        Utc::now() + chrono::TimeDelta::seconds(5),
    )
    .await;
    assert!(res.is_err(), "node_add without operation context must fail");
    assert!(
        store.get(wire).await.unwrap().is_none(),
        "unjoined revoke must purge the node's KV_<prefix>_node_state key"
    );
}

/// The next number of a task a fixture inserts with plain SQL, from the counter every create uses.
pub(super) async fn next_task_number(project: i64) -> i64 {
    crate::db::sql(
        "INSERT INTO task_number_counters (project_id, last_number) VALUES (?1, 1)
         ON CONFLICT (project_id) DO UPDATE SET last_number = last_number + 1 RETURNING last_number",
    )
    .unwrap()
    .bind(project)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap()
}
