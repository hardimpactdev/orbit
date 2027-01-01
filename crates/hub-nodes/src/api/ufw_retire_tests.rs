//! `node:ufw:retire` from records and a simulated agent.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::firewall::Digest;
use orbit_proto::{FIREWALL_UFW_RETIRE_CAPABILITY, action};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, firewall as fdb};
use crate::firewall::{fake, snapshot};
use crate::locks::{Key, ResourceKind};

const RETIRE: &str = "/api/v1/nodes/shared/ufw/retire";
const RULES: &str = "/api/v1/nodes/shared/firewall-rules";

fn app() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// `shared`, where an active `ufw` with these `rules` that are not Orbit's decides.
async fn shared(state: &TestState, rules: &[&str]) {
    let now = Utc::now();
    db::insert_node("shared", "192.0.2.3", &[], now)
        .await
        .unwrap();
    db::set_nats_key("shared", "synthetic-shared")
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    db::record_seal_key("shared", &agent.seal_key("shared"))
        .await
        .unwrap();
    crate::presence::test_come_online(state, "shared", now)
        .await
        .unwrap();
    let rules = rules.iter().map(|&rule| rule.to_owned()).collect();
    let node = fake::Node {
        ufw_rules: rules,
        ..Default::default()
    };
    agent.keep_firewall("shared", node);
    fake::make_retirable(state, "shared").await;
}

fn on<T>(state: &TestState, with: impl FnOnce(&mut fake::Node) -> T) -> T {
    state.bus.agent().unwrap().firewall("shared", with)
}

async fn reports(state: &TestState) {
    let report = fake::report(state, "shared");
    crate::presence::test_report(state, report, Utc::now())
        .await
        .unwrap();
    let turn = Key::new(ResourceKind::FirewallSend, "shared");
    drop(state.locks.claim([turn], None).await.unwrap());
}

async fn retire(state: &TestState, body: Option<Value>) -> (StatusCode, Value) {
    call(state, Method::POST, RETIRE, body).await
}

async fn refused(state: &TestState, body: Option<Value>) -> Value {
    let (status, body) = retire(state, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    body["error"].clone()
}

/// How the retirement of `accepted` rules ended.
async fn retired(state: &TestState, accepted: &Value) -> Value {
    let (status, body) = retire(state, Some(json!({"ufw_rules_sha256": accepted}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let data = &body["data"];
    assert_eq!(
        (&data["kind"], &data["node"]),
        (&json!("firewall.ufw_retire"), &json!("shared"))
    );
    assert_eq!(data["input"], json!({"ufw_rules_sha256": accepted}));
    finished(state, data["id"].as_str().unwrap()).await
}

/// An allow of an external client, which waits while `ufw` decides.
async fn waits(state: &TestState) -> i64 {
    let allow = json!({
        "action": "allow", "port": "8096", "protocol": "tcp", "source": "192.0.2.10", "label": "media player on the LAN",
    });
    let (status, body) = call(state, Method::POST, RULES, Some(allow)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["result"]["outcome"], "waiting");
    body["data"]["input"]["rule_id"].as_i64().unwrap()
}

async fn listed(state: &TestState) -> Vec<Value> {
    let (_, body) = call(
        state,
        Method::GET,
        "/api/v1/firewall-rules?node=shared",
        None,
    )
    .await;
    body["data"][0]["rules"].as_array().unwrap().clone()
}

/// Everything that a refusal may not change.
async fn unchanged(state: &TestState) -> impl PartialEq + std::fmt::Debug + use<> {
    let runs = state.bus.agent().unwrap().runs();
    let orders = [action::FIREWALL_UFW_RETIRE, action::FIREWALL_APPLY];
    let sent = runs
        .iter()
        .filter(|run| orders.contains(&run.kind.as_str()))
        .count();
    let operations = db::sql("SELECT COUNT(*) FROM operations").unwrap();
    let operations = operations.scalar::<i64>().await.unwrap();
    let numbered = db::get_node("shared").await.unwrap().unwrap().firewall;
    let rules = fdb::list(Some("shared")).await.unwrap();
    (
        sent,
        operations,
        numbered,
        rules,
        on(state, |f| f.held.clone()),
    )
}

#[laravel::test(app = app)]
async fn unowned_rules_refuse_with_their_digest(app: Application) {
    let state = state(&app).await;
    let rules = [
        "22/tcp                     ALLOW IN    192.0.2.0/24",
        "443/tcp                    ALLOW IN    Anywhere                   # orbit-alt:web",
        "8096/tcp                   ALLOW IN    192.0.2.10                 # orbit-proxy",
    ];
    shared(&state, &rules).await;
    let allow = waits(&state).await;
    let before = unchanged(&state).await;
    let digest = json!(Digest::of(rules.join("\n").as_bytes()));
    for body in [
        None,
        Some(json!({})),
        Some(json!({"ufw_rules_sha256": null})),
    ] {
        let error = refused(&state, body).await;
        assert_eq!(error["code"], "firewall.ufw_rules_unowned");
        assert_eq!(
            error["details"],
            json!({"rules": rules, "ufw_rules_sha256": digest})
        );
    }
    // The list changed since somebody accepted it, so the digest of the former one accepts nothing.
    let changed = [
        &rules[..],
        &["9000/tcp                   ALLOW IN    Anywhere"],
    ]
    .concat();
    on(&state, |f| {
        f.ufw_rules = changed.iter().map(|&rule| rule.into()).collect()
    });
    let error = refused(&state, Some(json!({"ufw_rules_sha256": digest}))).await;
    assert_eq!(error["code"], "firewall.ufw_rules_unowned");
    assert_eq!(error["details"]["rules"], json!(changed));
    let current = error["details"]["ufw_rules_sha256"].clone();
    assert_ne!(current, digest);
    assert_eq!(unchanged(&state).await, before);

    let ended = retired(&state, &current).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    // Nothing of the accepted list became a rule of Orbit. The exception that somebody entered did.
    let rules = listed(&state).await;
    assert_eq!(rules.len(), 1, "{rules:?}");
    assert_eq!(
        (&rules[0]["id"], &rules[0]["status"]),
        (&json!(allow), &json!("active"))
    );
    assert_eq!(on(&state, |f| f.rules()), [allow.unsigned_abs()]);
}

#[laravel::test(app = app)]
async fn waiting_allows_apply_at_the_retirement_and_an_undo_leaves_them_waiting(app: Application) {
    let state = state(&app).await;
    shared(&state, &[]).await;
    let allow = waits(&state).await;
    let empty = json!(Digest::of(b""));
    on(&state, |f| {
        f.undoes = Some(("firewall.unconfirmed", "no answer within 20 seconds"))
    });
    let ended = retired(&state, &empty).await;
    assert_eq!(
        (&ended["status"], &ended["error_code"]),
        (&json!("failed"), &json!("firewall.unconfirmed"))
    );
    assert_eq!(
        ended["result"],
        json!({"mode": "coexist", "access": "legacy"})
    );
    let rule = &listed(&state).await[0];
    assert_eq!(
        (&rule["status"], &rule["waiting"]),
        (&json!("provisioning"), &json!(true))
    );

    // An empty list needs no digest.
    on(&state, |f| f.undoes = None);
    reports(&state).await;
    let (status, body) = retire(&state, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["input"], json!({"ufw_rules_sha256": empty}));
    let ended = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    assert_eq!(
        (&ended["result"]["mode"], &ended["result"]["access"]),
        (&json!("enforce"), &json!("legacy"))
    );
    let rule = &listed(&state).await[0];
    assert_eq!(
        (&rule["id"], &rule["status"], &rule["waiting"]),
        (&json!(allow), &json!("active"), &json!(false))
    );
    reports(&state).await;
    // Strict access is a step of its own, and no rule stands in its way.
    let path = "/api/v1/nodes/shared/firewall-access";
    let (status, body) = call(&state, Method::PUT, path, Some(json!({"access": "strict"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ended = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    // There is nothing left to retire.
    reports(&state).await;
    assert_eq!(
        refused(&state, None).await["code"],
        "firewall.coexist_required"
    );
}

/// The rules stay as they are from the request on, until the node said how the retirement ended.
#[laravel::test(app = app)]
async fn no_rule_is_created_or_destroyed_during_a_retirement(app: Application) {
    let state = state(&app).await;
    shared(&state, &[]).await;
    let allow = waits(&state).await;
    let agent = state.bus.agent().unwrap();
    let turn = Key::new(ResourceKind::FirewallSend, "shared");
    let turn = state.locks.claim([turn], None).await.unwrap();
    agent.hold_kind(action::FIREWALL_UFW_RETIRE);
    let (_, started) = retire(&state, None).await;
    assert_eq!(started["data"]["status"], "queued", "{started}");
    let rules = listed(&state).await;
    let blocked = async || {
        let destroy = format!("{RULES}/{allow}");
        let create = |action: &str, port: &str| {
            Some(json!({"action": action, "port": port, "protocol": "tcp", "source": "192.0.2.11"}))
        };
        for (method, path, body) in [
            (Method::DELETE, destroy.as_str(), None),
            (Method::POST, RULES, create("allow", "9000")),
            (Method::POST, RULES, create("deny", "9001")),
            (Method::POST, RETIRE, None),
            (
                Method::PUT,
                "/api/v1/nodes/shared/firewall-access",
                Some(json!({"access": "legacy"})),
            ),
        ] {
            let (status, body) = call(&state, method, path, body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{path}: {body}");
            assert_eq!(body["error"]["code"], "operation.target_busy", "{path}");
        }
        assert_eq!(listed(&state).await, rules);
    };
    blocked().await;
    drop(turn);
    agent.wait_for_held_receipt().await;
    agent.hold(false);
    blocked().await;
    let runs = agent.runs();
    let order = runs
        .iter()
        .find(|run| run.kind == action::FIREWALL_UFW_RETIRE)
        .unwrap();
    assert!(state.bus.lose_order_reply(&order.order));
    let ended = finished(&state, started["data"]["id"].as_str().unwrap()).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    reports(&state).await;
    let (status, body) = call(&state, Method::DELETE, &format!("{RULES}/{allow}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let gone = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(gone["result"]["outcome"], "removed", "{gone}");
}

#[laravel::test(app = app)]
async fn a_node_that_cannot_retire_is_refused_before_anything_changes(app: Application) {
    let state = state(&app).await;
    shared(&state, &[]).await;
    let now = Utc::now();
    for (name, address, platform) in [
        ("laptop", "10.44.0.30", "macos"),
        ("box", "10.44.0.31", "linux"),
    ] {
        db::access::insert_operator_node(name, address, platform, now)
            .await
            .unwrap();
    }
    let before = unchanged(&state).await;
    for (node, expected, code) in [
        ("nope", StatusCode::NOT_FOUND, "not_found"),
        (
            "laptop",
            StatusCode::UNPROCESSABLE_ENTITY,
            "firewall_rule.platform_unsupported",
        ),
        (
            "box",
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.agent_required",
        ),
    ] {
        let path = format!("/api/v1/nodes/{node}/ufw/retire");
        let (status, body) = call(&state, Method::POST, &path, None).await;
        assert_eq!((status, &body["error"]["code"]), (expected, &json!(code)));
    }
    for (body, field) in [
        (json!({"ufw_rules_sha256": "abc"}), "ufw_rules_sha256"),
        (
            json!({"ufw_rules_sha256": "AB".repeat(32)}),
            "ufw_rules_sha256",
        ),
        (json!({"ufw_rules_sha256": 7}), "ufw_rules_sha256"),
        (json!({"force": true}), "force"),
        (json!([]), "body"),
    ] {
        let (status, answer) = retire(&state, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["code"], "validation.failed");
        assert!(answer["error"]["details"][field].is_array(), "{answer}");
    }
    on(&state, |f| {
        f.ufw_unreadable = Some("firewall.ufw_unreadable: ufw's output is cut")
    });
    assert_eq!(
        refused(&state, None).await["code"],
        "firewall.ufw_unreadable"
    );
    on(&state, |f| f.ufw_unreadable = None);

    let known = state.node_states.known_roles("shared");
    let mut earlier = known.clone();
    earlier
        .capabilities
        .retain(|name| name != FIREWALL_UFW_RETIRE_CAPABILITY);
    state.node_states.record_known_roles("shared", earlier);
    assert_eq!(
        refused(&state, None).await["code"],
        "firewall.ufw_retire_unsupported"
    );
    state.node_states.record_known_roles("shared", known);

    let turn = snapshot::current(&state, &db::get_node("shared").await.unwrap().unwrap()).await;
    assert!(turn.unwrap(), "the Hub wants nothing else of it");
    state.presence.forget("shared");
    assert_eq!(refused(&state, None).await["code"], "node.offline");
    assert_eq!(unchanged(&state).await, before);
}
