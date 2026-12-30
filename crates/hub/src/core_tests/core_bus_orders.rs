//! What a job makes of its node's answer is the same on both transports: a sealed order over NATS, or a signed one on a real
//! message bus.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_bus_client::{Client, client::Serving};
use orbit_bus_proto::{fleet, order::Order};
use orbit_hub_core::db::databases as ddb;
use orbit_hub_test_support::databases::{create, pg_with_instance};
use orbit_proto::instance_exec::{error_code, failed_step};
use orbit_proto::{ActionError, ActionResult, action, rpc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::tests::{TestState, call, finished, instance_on, state};
use crate::db::instances as idb;
use crate::presence::Transport;
use crate::{
    bus_link, db,
    live_bus::{LiveBus, identity},
};

const LIMIT: Duration = Duration::from_secs(20);

/// The agent of a server on which somebody else has every database but `broken`. It says more than it should.
fn answer(kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind != action::DATABASE_CREATE {
        return Ok(json!({}));
    }
    let (name, password) = (&params["database"], params["password"].as_str().unwrap());
    Err(if name == "broken" {
        // No code of the agent's: it holds the password.
        ActionError::coded(format!("database.{password}"), "it broke")
    } else {
        ActionError::coded(
            "database.name_conflict",
            format!("the server already holds a login or database named {name}, not {password}"),
        )
    })
}

fn app() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(answer);
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A foreign database gives its reservation back and keeps its code, whatever words the order and the code share.
async fn creates(s: &TestState, instance: i64, says: &str) {
    for slug in ["data", "name", "conflict", "database", "broken"] {
        let body = json!({"slug": slug, "server": "pg", "instance_id": instance});
        let done = tokio::time::timeout(LIMIT, create(s, body)).await.unwrap();
        assert_eq!(done["status"], "failed", "{done}");
        let left = ddb::get_database(slug).await.unwrap();
        if slug == "broken" {
            assert_eq!(left.unwrap().status, "failed");
            continue;
        }
        assert_eq!(done["error_code"], "database.name_conflict", "{done}");
        assert!(left.is_none(), "{slug} is somebody else's");
        let error = done["error"].as_str().unwrap();
        assert!(
            error.starts_with(&format!("database.name_conflict: {says}")),
            "{error}"
        );
    }
}

#[laravel::test(app = app)]
async fn a_foreign_database_is_given_back_on_both_transports(app: Application) {
    let s = state(&app).await;
    let instance = pg_with_instance(&s).await;
    creates(&s, instance, "the server already holds").await;
    let agent = s.bus.agent().unwrap().clone();
    let sent = agent.runs().len();
    assert!(sent >= 5);
    ddb::delete_database(ddb::get_database("broken").await.unwrap().unwrap().id)
        .await
        .unwrap();

    let passwords: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let given = Arc::clone(&passwords);
    let _node = on_bus(&s, "db", move |kind, params| {
        given
            .lock()
            .unwrap()
            .extend(params["password"].as_str().map(str::to_owned));
        match answer(kind, params) {
            Ok(output) => ActionResult::success(Uuid::nil(), output),
            Err(error) => ActionResult::failure(Uuid::nil(), error),
        }
    })
    .await;
    // The agent put a password into its words, so none of them stays.
    creates(&s, instance, "node db did not carry out order").await;
    assert_eq!(agent.runs().len(), sent, "all of them went over the bus");
    let passwords = passwords.lock().unwrap().clone();
    assert_eq!(passwords.len(), 5);
    let stored = db::sql(
        "SELECT coalesce(error, '') || coalesce(error_code, '') FROM operations ORDER BY rowid DESC LIMIT 5",
    );
    let stored = stored.unwrap().select().await.unwrap();
    for row in &stored {
        let shown: String = row.try_get(0).unwrap();
        assert!(
            passwords.iter().all(|password| !shown.contains(password)),
            "{shown}"
        );
    }
    let last: String = stored[0].try_get(0).unwrap();
    assert!(last.ends_with("operation.failed"), "{last}");
}

/// The fleet gets a message bus, and `node`, whose agent answers its orders with `answer`, goes on it.
async fn on_bus(
    s: &TestState,
    node: &str,
    answer: impl Fn(&str, &Value) -> ActionResult + Clone + Send + Sync + 'static,
) -> (LiveBus, Client, Serving) {
    let now = Utc::now();
    db::insert_node("holder", "holder", &[], now).await.unwrap();
    for (node, address) in [("holder", "10.44.0.21"), (node, "10.44.0.22")] {
        db::access::set_address(node, Some(address)).await.unwrap();
    }
    db::set_role("holder", "bus", "active", now).await.unwrap();
    let mut bus = LiveBus::down(s, "10.44.0.21").await;
    bus.start().await;
    laravel::task::spawn(bus_link::follow((**s).clone()));
    tokio::time::timeout(LIMIT, async {
        while bus_link::usable(s).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let client = bus.enroll(s, node).await;
    let name = identity(node).await;
    let subject = fleet::to_node(&name, fleet::ORDER);
    let serving = client.serve_calls(&subject, move |request| {
        let now = Utc::now().timestamp();
        let order = Order::verify(&request.payload, hub.as_bytes(), &name, now);
        let answer = answer.clone();
        async move {
            let order = order?;
            let params: Value = serde_json::from_slice(&order.params).unwrap();
            Ok(serde_json::to_vec(&answer(&order.kind, &params))
                .unwrap()
                .into())
        }
    });
    let serving = serving.await.unwrap();
    tokio::time::timeout(LIMIT, async {
        while s.presence.transport(node) != Some(Transport::Bus) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    (bus, client, serving)
}

const COMMAND_SECRET: &str = "synthetic-command-secret";

/// A command that ends in none of the good ways, as the agent tells of it. Its words quote the command, which they never should.
fn ends_badly(_: &str, params: &Value) -> ActionResult {
    let command = params["command"].as_str().unwrap();
    let executed = |exit_code: Option<i32>| {
        json!({
            "exit_code": exit_code, "timed_out": exit_code.is_none(), "truncated": false, "duration_ms": 12,
            "stdout": "step 1 of 3 done\nAPI_TOKEN=synthetic-printed", "stderr": "warning: slow",
        })
    };
    let failed = |code, output| {
        let error = ActionError::coded(code, format!("{command} went wrong"));
        ActionResult::failure_with_output(Uuid::nil(), error, output)
    };
    match params["timeout_seconds"].as_u64() {
        Some(1) => failed(error_code::TIMEOUT, executed(None)),
        seconds => {
            let mut result = failed(
                error_code::FAILED,
                executed((seconds == Some(2)).then_some(0)),
            );
            result.failed_step = Some(failed_step::STOP_UNCONFIRMED.into());
            result
        }
    }
}

/// The caller of a command that ran too long, or of which something may still run, gets its output and is told.
#[laravel::test(app = app)]
async fn a_command_that_ends_badly_on_the_bus_keeps_its_output_and_the_warning(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("dev", "dev", &["app-dev".into()], now)
        .await
        .unwrap();
    let default = instance_on("dev", "shop", "laravel-app", "active").await;
    let project_id = idb::get(default).await.unwrap().unwrap().project_id;
    let task = idb::NewInstance {
        project_id,
        node: "dev".into(),
        worker_node: None,
        name: "task-1-fix".into(),
        branch: Some("task-1-fix".into()),
        root: None,
        domain: None,
        source_instance_id: Some(default),
        environment: serde_json::Map::new(),
    };
    let task = idb::insert(&task, now).await.unwrap().id;
    idb::set_status(task, "active", now).await.unwrap();
    idb::restrict_guest(task, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    let _node = on_bus(&s, "dev", ends_badly).await;

    for (timeout, code, exit_code, says) in [
        (
            1,
            error_code::TIMEOUT,
            Value::Null,
            "ran out of time and was killed",
        ),
        (
            2,
            error_code::FAILED,
            json!(0),
            "processes it started could not be confirmed stopped and may still run",
        ),
        (
            3,
            error_code::FAILED,
            Value::Null,
            "ran out of time, but it could not be confirmed stopped; processes it started may still run",
        ),
    ] {
        let path = format!("/api/v1/instances/{task}/exec");
        let body = json!({"command": format!("deploy --token {COMMAND_SECRET}"), "timeout_seconds": timeout});
        let (status, accepted) = call(&s, Method::POST, &path, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let op = finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
        assert_eq!(op["status"], "failed", "{op}");
        assert_eq!(op["error_code"], code, "{op}");
        assert!(op["error"].as_str().unwrap().contains(says), "{op}");
        assert_eq!(
            op["result"],
            json!({
                "exit_code": exit_code, "timed_out": exit_code.is_null(), "truncated": false, "duration_ms": 12,
                "stdout": "step 1 of 3 done\nAPI_TOKEN=[REDACTED]", "stderr": "warning: slow",
            })
        );
        assert!(!op.to_string().contains("synthetic"), "{op}");
    }
    assert!(
        s.bus.agent().unwrap().runs().is_empty(),
        "all of them went over the bus"
    );
}

/// A node that is on the bus says there that it is its identity, also while its agent still has a name on NATS. Its reports count, in
/// maintenance and in a converge. One that says anything else, also the name, is no report of the node.
#[laravel::test(app = app)]
async fn a_report_on_the_bus_counts_while_the_node_has_a_name_on_nats(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("linux", "linux", &[], now).await.unwrap();
    db::sql("UPDATE nodes SET platform = 'linux', agent = 1")
        .unwrap()
        .statement()
        .await
        .unwrap();
    // What the agent says it is.
    let says: Arc<std::sync::Mutex<String>> = Arc::default();
    let facts = {
        let says = Arc::clone(&says);
        move || {
            json!({
                "node": *says.lock().unwrap(), "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
                "apt_auto_upgrades_disabled": true,
            })
        }
    };
    let converges = facts.clone();
    let (_bus, client, _orders) = on_bus(&s, "linux", move |kind, _| {
        let mut output = json!({"roles": {}});
        if kind == action::NODE_CONVERGE {
            output["state"] = converges();
        }
        ActionResult::success(Uuid::nil(), output)
    })
    .await;
    let id = identity("linux").await;
    let subject = fleet::to_node(&id, fleet::RPC);
    let calls = client.serve_calls(&subject, move |request| {
        let call: Value = serde_json::from_slice(&request.payload).unwrap();
        assert_eq!(call["kind"], rpc::kind::NODE_DOCTOR);
        let answer = json!(rpc::Answer::Ok(facts()));
        async move { Ok(serde_json::to_vec(&answer).unwrap().into()) }
    });
    let _calls = calls.await.unwrap();
    db::node_wire::test_legacy("linux", None).await;

    for (about, own) in [(&*id, true), ("linux", false), ("stranger", false)] {
        *says.lock().unwrap() = about.into();
        for (path, kind) in [("maintenance/run", "maintenance"), ("converge", "converge")] {
            s.node_states.forget("linux");
            let body = (kind == "converge").then(|| json!({}));
            let path = format!("/api/v1/nodes/linux/{path}");
            let (status, accepted) = call(&s, Method::POST, &path, body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
            let done = finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
            let known = s.node_states.latest("linux");
            assert_eq!(known.is_some(), own, "{kind} of {about}: {done}");
            assert!(known.is_none_or(|state| state.node == "linux"));
            if kind == "maintenance" {
                // It verifies the node by that report.
                let status = if own { "succeeded" } else { "failed" };
                let path = "/api/v1/nodes/linux/maintenance/receipts";
                let (_, receipts) = call(&s, Method::GET, path, None).await;
                assert_eq!(done["status"], status, "{about}: {}", receipts["data"][0]);
            }
        }
    }
    assert!(
        s.bus.agent().unwrap().runs().is_empty(),
        "all of it went over the bus"
    );
}
