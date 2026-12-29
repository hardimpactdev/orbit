//! `node:firewall-access:show` from records and a simulated agent.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::rpc;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{self, firewall as fdb};

/// `10.44.0.12` reached a port that no record names, and `10.44.0.11` one of the node's own Caddy.
fn audit() -> Value {
    let flow = |source: &str, port: u16| {
        json!({
            "source": source, "destination": "10.44.0.10", "port": port, "protocol": "tcp", "interface": "orbit",
            "path": "host", "new_state_packets": 1, "last_seen": "2026-12-28T10:00:00Z"
        })
    };
    let none = json!({"status": "absent", "error_code": null, "truncated": false, "items": null});
    json!({
        "mode": "enforce", "rules": none, "listeners": none, "docker_ports": none, "ufw_rules": none,
        "flows": {
            "status": "ok", "error_code": null, "truncated": false, "full": false,
            "observed_since": "2026-12-01T08:00:00Z",
            "items": [flow("10.44.0.12", 9000), flow("10.44.0.11", 443)]
        }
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
            assert_eq!(kind, rpc::kind::FIREWALL_AUDIT, "a preview is one read");
            Ok(audit())
        });
    })
}

fn failing() -> Application {
    crate::app::testing_with(|state| {
        answered_by(state, |_, _| Err("rpc.failed: no answer".into()));
    })
}

/// The node `n1` with its own Caddy, and the peers that reached it.
async fn fleet(state: &TestState) {
    let now = Utc::now();
    for (name, last) in [("n1", 10), ("dev", 11), ("stranger", 12)] {
        let settings = orbit_proto::RoleSettings::default();
        let address = format!("10.44.0.{last}");
        db::insert_node_with_settings(name, "h", &[], &settings, Some(&address), now)
            .await
            .unwrap();
    }
    db::set_role("n1", "app-prod", "active", now).await.unwrap();
    let seal = state.bus.agent().unwrap().seal_key("n1");
    db::record_seal_key("n1", &seal).await.unwrap();
    crate::presence::test_seen("n1", "0.1.0", now)
        .await
        .unwrap();
}

/// A rule of `n1` that the node holds when it is active.
async fn rule(action: &str, port: &str, source: &str, failed: Option<&str>) -> i64 {
    let new = fdb::NewRule {
        node: "n1",
        action,
        port,
        protocol: "tcp",
        source,
        label: None,
    };
    let id = fdb::insert(&new, Utc::now()).await.unwrap();
    match failed {
        Some(code) => fdb::fail(id, code).await.unwrap(),
        None => {
            db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
                .unwrap()
                .bind(id)
                .statement()
                .await
                .unwrap();
        }
    }
    id
}

async fn show(state: &TestState, node: &str) -> (StatusCode, Value) {
    let path = format!("/api/v1/nodes/{node}/firewall-access");
    call(state, Method::GET, &path, None).await
}

#[laravel::test(app = reading)]
async fn a_preview_shows_what_rules_change_and_what_strict_access_closes(app: Application) {
    let state = state(&app).await;
    fleet(&state).await;
    let broad = rule("allow", "3000:4000", "any", None).await;
    let deny = rule("deny", "443", "10.44.0.12", None).await;
    let failed = rule("allow", "9000", "any", Some("firewall_rule.apply_failed")).await;
    let (status, body) = show(&state, "n1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["access"]["current"], "legacy");
    let web = data["exposures"].as_array().unwrap().iter();
    let web = web.map(|e| e["name"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(web.contains(&"web-443-tcp-wireguard"), "{web:?}");
    assert!(!web.iter().any(|name| name.ends_with("-wan")), "{web:?}");

    let rules = data["rules"].as_array().unwrap();
    let effects = |id: i64| &rules.iter().find(|r| r["id"] == id).unwrap()["effects"];
    assert_eq!(effects(broad), &json!([]));
    let blocks = effects(deny).as_array().unwrap();
    assert!(blocks.contains(&json!({"exposure": "web-443-tcp-wireguard", "effect": "blocks"})));
    let unfinished = data["unfinished_rules"].as_array().unwrap();
    assert_eq!(
        (unfinished.len(), &unfinished[0]["id"]),
        (1, &json!(failed))
    );
    assert_eq!(unfinished[0]["error_code"], "firewall_rule.apply_failed");
    // The rule that would admit the stranger failed, so the flow closes.
    let closed = &data["closed_flows"];
    assert_eq!(closed["status"], "ok");
    let items = closed["items"].as_array().unwrap();
    assert_eq!((items.len(), &items[0]["port"]), (1, &json!(9000)));
    assert_eq!(items[0]["source_node"], "stranger");

    // An allow for the whole port widens it.
    rule("allow", "443", "any", None).await;
    let (_, body) = show(&state, "n1").await;
    let rules = body["data"]["rules"].to_string();
    assert!(rules.contains("widens"), "{rules}");

    // It changed nothing: no order went out, and nothing was numbered.
    let kinds = state.bus.agent().unwrap().runs();
    assert!(
        kinds
            .iter()
            .all(|run| run.kind == rpc::kind::FIREWALL_AUDIT)
    );
    let node = db::get_node("n1").await.unwrap().unwrap();
    assert_eq!(node.firewall.wanted, None);
}

#[laravel::test(app = failing)]
async fn an_unreadable_audit_is_unknown_and_never_no_flows(app: Application) {
    let state = state(&app).await;
    fleet(&state).await;
    let unknown = |body: &Value| {
        let closed = &body["data"]["closed_flows"];
        assert_eq!(closed["status"], "unknown", "{body}");
        assert_eq!(closed.get("items"), Some(&Value::Null), "{body}");
        assert_eq!(closed["complete"], false);
        assert!(!body["data"]["exposures"].as_array().unwrap().is_empty());
        closed["error_code"].as_str().unwrap().to_owned()
    };
    let (status, body) = show(&state, "n1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(unknown(&body), "node.offline");
    state.presence.forget("n1");
    let (_, body) = show(&state, "n1").await;
    assert_eq!(unknown(&body), "node.offline");
}

#[laravel::test(app = reading)]
async fn macos_and_agentless_nodes_are_refused(app: Application) {
    let state = state(&app).await;
    let now = Utc::now();
    db::access::insert_operator_node("laptop", "10.44.0.30", "macos", now)
        .await
        .unwrap();
    db::access::insert_operator_node("box", "10.44.0.31", "linux", now)
        .await
        .unwrap();
    for (node, code) in [
        ("laptop", "firewall_rule.platform_unsupported"),
        ("box", "node.agent_required"),
    ] {
        let (status, body) = show(&state, node).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], code);
    }
    let (status, _) = show(&state, "nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A node that left its address behind: the strict node that may still admit it holds the address back.
#[laravel::test(app = reading)]
async fn a_held_address_is_refused_with_the_nodes_still_waiting(app: Application) {
    let state = state(&app).await;
    fleet(&state).await;
    fdb::set_access("n1", orbit_proto::firewall::exposure::Access::Strict)
        .await
        .unwrap();
    assert!(db::node_removal::delete("stranger", false).await.unwrap());
    let add = async |name: &str, address: &str| {
        let body =
            json!({"name": name, "wireguard_ip": address, "agent": false, "platform": "macos"});
        call(&state, Method::POST, "/api/v1/nodes", Some(body)).await
    };
    let (status, body) = add("next", "10.44.0.12").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "node.wireguard_ip_held");
    assert_eq!(body["error"]["details"]["waiting_nodes"], json!(["n1"]));
    // Another free address is available meanwhile.
    let (status, body) = add("next", "10.44.0.13").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn installing() -> Application {
    crate::app::testing_with(|state| answered_by(state, |_, _| Ok(json!({}))))
}

/// `app-dev` sends its containers' mail to the strict `mail-dev` node, which has to admit the new one first.
#[laravel::test(app = installing)]
async fn an_app_dev_role_waits_for_the_strict_mail_node(app: Application) {
    use crate::operations;
    use orbit_hub_core::firewall::{fake, paths};
    use orbit_proto::action;

    let state = state(&app).await;
    fleet(&state).await;
    let agent = state.bus.agent().unwrap();
    db::set_role("n1", "mail-dev", "active", Utc::now())
        .await
        .unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    agent.keep_firewall("n1", fake::Node::default());
    fake::announce_strict(&state, "n1").await;
    let install = async || {
        let input = json!({"role": "app-dev"});
        let op = operations::record("dev", operations::kind::ROLE_ADD, input)
            .await
            .unwrap();
        operations::run_and_wait(&state, op, |s| async move {
            operations::node::install_role(&s, "dev", "app-dev").await
        })
        .await
        .unwrap()
    };
    let sent = || {
        agent
            .runs()
            .iter()
            .filter(|r| r.kind == action::ROLE_ADD)
            .count()
    };
    agent.firewall("n1", |f| f.fails = Some("firewall.apply_failed"));
    let failed = install().await;
    assert_eq!(failed.error_code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(sent(), 0);
    agent.firewall("n1", |f| f.fails = None);
    let done = install().await;
    assert_eq!(done.error, None);
    assert_eq!(sent(), 1);
    let sets = agent
        .firewall("n1", |f| f.held.clone())
        .unwrap()
        .source_sets;
    let dev: std::net::IpAddr = [10, 44, 0, 11].into();
    assert!(sets["mailpit-1025-tcp-wireguard"].contains(&dev));
}

// The grant to a node named in the path is checked by the whole Hub: see `a_firewall_preview_needs_a_grant_to_its_node`
// in `crates/hub/src/api/resource_tests/node_access.rs`.
