//! `firewall:audit` against offline nodes and a simulated agent.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::rpc;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db;

/// What an agent answers: every section with one status or another.
fn audit() -> Value {
    json!({
        "mode": "enforce",
        "rules": {
            "status": "ok", "error_code": null, "truncated": false,
            "items": [{"chain": "input", "comment": "floor:wireguard-if", "packets": 41}]
        },
        "flows": {
            "status": "ok", "error_code": null, "truncated": false,
            "observed_since": "2026-12-01T08:00:00Z", "full": false,
            "items": [{
                "source": "10.44.0.6", "destination": "10.44.0.5", "port": 15432, "protocol": "tcp",
                "interface": "orbit", "path": "docker", "new_state_packets": 3,
                "last_seen": "2026-12-28T10:00:00Z"
            }]
        },
        "listeners": {
            "status": "ok", "error_code": null, "truncated": true,
            "items": [{"protocol": "udp", "address": "0.0.0.0", "port": 51820, "process": null}]
        },
        "docker_ports": {
            "status": "error", "error_code": "firewall_audit.timed_out", "truncated": false, "items": null
        },
        "ufw_rules": {"status": "absent", "error_code": null, "truncated": false, "items": null}
    })
}

fn answered_by(state: &mut crate::AppState, answer: crate::bus::fake::Answer) {
    let agent = crate::bus::fake::Agent::new(answer);
    state.bus = std::sync::Arc::new(
        crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
    );
}

fn reading() -> Application {
    crate::app::testing_with(|state| {
        answered_by(state, |kind, _| {
            assert_eq!(kind, rpc::kind::FIREWALL_AUDIT, "an audit is one read");
            Ok(audit())
        });
    })
}

fn earlier_agent() -> Application {
    crate::app::testing_with(|state| {
        answered_by(state, |kind, _| {
            Err(format!("rpc.unknown: no call {kind}").into())
        });
    })
}

async fn node(name: &str) {
    db::insert_node(name, "10.0.0.5", &[], Utc::now())
        .await
        .unwrap();
}

async fn online(state: &TestState, name: &str) {
    node(name).await;
    let seal = state.bus.agent().unwrap().seal_key(name);
    db::record_seal_key(name, &seal).await.unwrap();
    crate::presence::test_seen(name, "0.1.0", Utc::now())
        .await
        .unwrap();
}

async fn read(state: &TestState, node: &str) -> (StatusCode, Value) {
    let path = format!("/api/v1/nodes/{node}/firewall-audit");
    call(state, Method::GET, &path, None).await
}

/// A node that cannot be read answers why, and never an audit with nothing in it.
fn assert_unverifiable(status: StatusCode, body: &Value, code: &str, agent: &str) {
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["status"], "unverifiable", "{body}");
    assert_eq!(data["error_code"], code, "{body}");
    assert_eq!(data["agent"]["state"], agent, "{body}");
    assert_eq!(data.get("audit"), Some(&Value::Null), "{body}");
}

#[laravel::test(app = reading)]
async fn an_audit_is_read_live_and_passed_on_whole(app: Application) {
    let state = state(&app).await;
    online(&state, "n1").await;
    for reads in 1..=2 {
        let (status, body) = read(&state, "n1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["data"],
            json!({
                "node": "n1", "agent": {"state": "online", "since": null}, "status": "ok",
                "error_code": null, "audit": audit()
            })
        );
        assert_eq!(state.bus.agent().unwrap().runs().len(), reads);
    }
}

/// What the Hub passes on of the ports and grants is what the agent said: nothing from one that does not know them, null for ports it
/// could not read, and a list that can be empty.
static SAID: std::sync::Mutex<Option<Value>> = std::sync::Mutex::new(None);

fn saying() -> Application {
    crate::app::testing_with(|state| {
        answered_by(state, |_, _| {
            let mut answer = audit();
            let said = SAID.lock().unwrap().clone();
            let members = answer.as_object_mut().unwrap();
            members.extend(said.unwrap().as_object().unwrap().clone());
            Ok(answer)
        });
    })
}

#[laravel::test(app = saying)]
async fn unread_ports_unknown_ports_and_no_ports_stay_apart(app: Application) {
    let state = state(&app).await;
    online(&state, "n1").await;
    let failed = json!({
        "status": "error", "error_code": "firewall_audit.timed_out", "truncated": false, "items": null
    });
    let none = json!({"status": "ok", "error_code": null, "truncated": false, "items": []});
    for said in [
        json!({}),
        json!({"grants": failed, "wireguard_ports": null}),
        json!({"grants": none, "wireguard_ports": []}),
        json!({"grants": none, "wireguard_ports": [51820]}),
    ] {
        *SAID.lock().unwrap() = Some(said.clone());
        let (status, body) = read(&state, "n1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for member in ["grants", "wireguard_ports"] {
            let served = body["data"]["audit"].get(member);
            assert_eq!(served, said.get(member), "{member} of {said}");
        }
    }
}

#[laravel::test(app = reading)]
async fn unsupported_and_offline_nodes_are_unverifiable(app: Application) {
    let state = state(&app).await;
    online(&state, "mac").await;
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let (status, body) = read(&state, "mac").await;
    let unsupported = "firewall_rule.platform_unsupported";
    assert_unverifiable(status, &body, unsupported, "online");

    online(&state, "n1").await;
    state.presence.forget("n1");
    let (status, body) = read(&state, "n1").await;
    let agent = body["data"]["agent"]["state"].as_str().unwrap().to_owned();
    assert_ne!(agent, "online");
    assert_unverifiable(status, &body, "node.offline", &agent);
    assert!(state.bus.agent().unwrap().runs().is_empty());
}

#[laravel::test(app = earlier_agent)]
async fn an_agent_without_the_call_is_unverifiable(app: Application) {
    let state = state(&app).await;
    online(&state, "n1").await;
    let (status, body) = read(&state, "n1").await;
    assert_unverifiable(status, &body, "rpc.unknown", "online");
}

// The grant to a node named in the path is checked by the whole Hub: see `a_firewall_audit_needs_a_grant_to_its_node`
// in `orbit-hub`.
#[laravel::test(app = reading)]
async fn an_unknown_node_is_not_found(app: Application) {
    let state = state(&app).await;
    let (status, body) = read(&state, "nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");
}
