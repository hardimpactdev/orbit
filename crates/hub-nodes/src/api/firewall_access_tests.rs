//! `node:firewall-access:show` from records and a simulated agent.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::firewall::exposure::{Access, Path, Protocol, Zone};
use orbit_proto::rpc;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::websockets::{Binding, Side, bind, doubt_keeping};
use crate::db::{self, firewall as fdb, held_paths};
use crate::firewall::{exposures::Opening, fake, snapshot};
use crate::operations;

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
    let agent = state.bus.agent().unwrap();
    db::record_seal_key("n1", &agent.seal_key("n1"))
        .await
        .unwrap();
    crate::presence::test_seen("n1", "0.1.0", now)
        .await
        .unwrap();
    // Its first report, and the first snapshot that the Hub gives it.
    agent.keep_firewall("n1", fake::Node::default());
    fake::announce(state, "n1");
    snapshot::deliver(state, "n1").await.unwrap();
    assert!(state.node_states.record(fake::report(state, "n1"), now));
}

/// Everything that a request may not change: what the Hub numbered for the node, its table, what was sent, and the records.
async fn unchanged(state: &TestState) -> impl PartialEq + std::fmt::Debug + use<> {
    let agent = state.bus.agent().unwrap();
    let audits = |run: &crate::bus::fake::Run| run.kind == rpc::kind::FIREWALL_AUDIT;
    let sent = agent.runs().iter().filter(|run| !audits(run)).count();
    let table = agent.firewall("n1", |f| f.held.clone());
    let numbered = db::get_node("n1").await.unwrap().unwrap().firewall;
    let mut rows = Vec::new();
    for count in [
        "SELECT COUNT(*) FROM operations",
        "SELECT COUNT(*) FROM firewall_held_paths",
        "SELECT total_changes()",
    ] {
        let query = db::sql(count).unwrap();
        rows.push(query.scalar::<i64>().await.unwrap());
    }
    (sent, table, numbered, rows)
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
    let data = body["data"].clone();
    let access = json!({
        "current": "legacy", "mode": "enforce", "wanted_revision": 1, "applied_revision": 1, "in_sync": true
    });
    assert_eq!(data["access"], access);
    assert_eq!(data["ssh_ports"], json!([22]));
    assert_eq!(data["unresolved_listeners"], json!([]));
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
    // This agent is from before the grants, so nobody knows whether one is for this flow.
    assert_eq!(items[0]["uncertain"], true);

    // An allow for the whole port widens it.
    rule("allow", "443", "any", None).await;
    let (_, body) = show(&state, "n1").await;
    let rules = body["data"]["rules"].to_string();
    assert!(rules.contains("widens"), "{rules}");

    // The rule gave the port no other consumer and no other reason.
    assert_eq!(body["data"]["exposures"], data["exposures"]);

    // It changed nothing, however often it is asked: nothing was sent, numbered or written.
    let before = unchanged(&state).await;
    for _ in 0..3 {
        let (_, again) = show(&state, "n1").await;
        assert_eq!(again["data"]["closed_flows"], body["data"]["closed_flows"]);
    }
    assert_eq!(unchanged(&state).await, before);
    let node = db::get_node("n1").await.unwrap().unwrap();
    assert_eq!(node.firewall.wanted.map(|wanted| wanted.revision), Some(1));
    assert_eq!(node.firewall.access, Access::Legacy);
}

/// `router` missed the configuration without `n1`, which left its Cluster, and a site of `router` still proxies to a name of `n1`.
/// Only strict access keeps that way open, so a legacy node has to show it before it gets that.
#[laravel::test(app = reading)]
async fn a_legacy_node_shows_the_router_that_strict_access_keeps(app: Application) {
    use crate::db::clusters::{self, State};

    let state = state(&app).await;
    fleet(&state).await;
    let now = Utc::now();
    for (name, last) in [("router", 13), ("member", 14)] {
        let settings = orbit_proto::RoleSettings::default();
        let address = format!("10.44.0.{last}");
        db::insert_node_with_settings(name, "h", &[], &settings, Some(&address), now)
            .await
            .unwrap();
        db::set_role(name, "app-prod", "active", now).await.unwrap();
    }
    for (name, last) in [("n1", 10), ("router", 13), ("member", 14)] {
        db::node_settings::set_lan_ip(name, Some([192, 168, 6, last].into()))
            .await
            .unwrap();
    }
    let fields = clusters::Fields {
        name: "production".into(),
        tld: None,
    };
    let cluster = clusters::insert(&fields, now).await.unwrap();
    for member in ["router", "member"] {
        clusters::add_member(cluster, member, now).await.unwrap();
    }
    let active = State::Active;
    clusters::set_router(cluster, Some("router"), Some("active"), None, active, now)
        .await
        .unwrap();
    for (domain, node, publication, upstream) in [
        ("shop.prod", "n1", "private", "http://127.0.0.1:9000"),
        ("live.example.test", "router", "public", "https://shop.prod"),
    ] {
        let new = db::routes::NewRoute {
            domain: domain.into(),
            publication: publication.into(),
            node: node.into(),
            instance_id: None,
            web_root: None,
            upstream: Some(upstream.into()),
        };
        let id = db::routes::insert(&new, now).await.unwrap().unwrap();
        db::routes::set_status(id, "active", now).await.unwrap();
    }
    for node in ["router", "n1"] {
        clusters::router_pending(cluster, node, now).await.unwrap();
    }
    let deny = rule("deny", "443", "192.168.6.13", None).await;

    let look = async |current: &str| {
        let (status, body) = show(&state, "n1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["access"]["current"], current);
        let exposures = body["data"]["exposures"].clone();
        let mut lan = exposures.as_array().unwrap().iter();
        let lan = lan.find(|e| e["name"] == "web-443-tcp-lan").cloned();
        let rules = body["data"]["rules"].as_array().unwrap().iter();
        let ours = rules.filter(|rule| rule["id"] == deny);
        let effects = ours.flat_map(|rule| rule["effects"].as_array().unwrap());
        let blocks = effects.filter(|e| e["exposure"] == "web-443-tcp-lan");
        (lan, blocks.count(), exposures)
    };
    let before = unchanged(&state).await;
    let (lan, blocked, preview) = look("legacy").await;
    let lan = lan.expect("strict access keeps the Router");
    let router = json!([{"node": "router", "address": "192.168.6.13"}]);
    assert_eq!(lan["consumers"], router);
    let kept = json!([{"kind": "record", "name": "proxies kept by router"}]);
    assert_eq!((&lan["reasons"], blocked), (&kept, 1));
    // The node keeps its access, its revision and its table.
    assert_eq!(unchanged(&state).await, before);
    let held = state
        .bus
        .agent()
        .unwrap()
        .firewall("n1", |f| f.held.clone());
    assert_eq!(held.unwrap().access, None, "its table names no access");

    // It is what the node gets when it is strict.
    fdb::set_access("n1", Access::Strict).await.unwrap();
    assert_eq!(look("strict").await.2, preview);
    fdb::set_access("n1", Access::Legacy).await.unwrap();
    clusters::router_settled(cluster, "router").await.unwrap();
    let (lan, blocked, _) = look("legacy").await;
    assert_eq!((lan, blocked), (None, 0));
}

/// The path of a running Operation and that of an unfinished attachment are there with what keeps them, and go with it.
#[laravel::test(app = reading)]
async fn a_running_operation_and_an_unfinished_attachment_show_as_reasons(app: Application) {
    let state = state(&app).await;
    fleet(&state).await;
    let instance =
        orbit_hub_core::testing::instance_on("dev", "shop", "laravel-app", "active").await;
    let opening = |port| Opening {
        node: "n1".into(),
        consumer: Some("dev".into()),
        service: "proof".into(),
        zone: Zone::Wireguard,
        port,
        protocol: Protocol::Tcp,
        path: Path::Host,
        at: None,
    };
    let shown = async || {
        let (status, body) = show(&state, "n1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let exposures = body["data"]["exposures"].as_array().unwrap().clone();
        let ours = exposures
            .into_iter()
            .filter(|e| e["name"].as_str().unwrap().starts_with("proof-"));
        ours.map(|e| {
            (
                e["port"].clone(),
                e["reasons"].clone(),
                e["unfinished"].clone(),
            )
        })
        .collect::<Vec<_>>()
    };
    let op = operations::record("n1", "proof.path", json!({})).await;
    let op = op.unwrap();
    let id = op.id;
    held_paths::hold(id, &[opening(9100)]).await.unwrap();
    let kept = held_paths::begin(id, instance, None, &[], &[opening(9200)]).await;
    let kept = kept.unwrap();
    let running = (
        json!(9100),
        json!([{"kind": "operation", "operation_id": id}]),
        json!(false),
    );
    let unfinished = (
        json!(9200),
        json!([{"kind": "unfinished", "instance_id": instance}]),
        json!(true),
    );
    assert_eq!(shown().await, [running, unfinished.clone()]);
    let ended = operations::run_and_wait(&state, op, |_| async { Ok(json!({})) }).await;
    assert_eq!(ended.unwrap().status, db::Status::Succeeded);
    assert_eq!(shown().await, [unfinished]);
    held_paths::abandon(kept).await.unwrap();
    assert_eq!(shown().await, []);
}

/// Dev's web side has a listener nobody can tell. After an upgrade no path is kept for it; after a move that failed, those to both.
/// Every node that may hold it names the side, whether or not anybody could read its flows.
async fn names_the_side_in_doubt(app: Application, status: &str) {
    let state = state(&app).await;
    fleet(&state).await;
    for (node, role) in [("n1", "websocket"), ("stranger", "websocket")] {
        db::set_role(node, role, "active", Utc::now())
            .await
            .unwrap();
    }
    let instance =
        orbit_hub_core::testing::instance_on("dev", "shop", "laravel-app", "active").await;
    let side = json!([{"instance_id": instance, "side": "web", "node": "dev", "running": false}]);
    let look = async |node: &str| {
        let (status, body) = show(&state, node).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let data = &body["data"];
        let exposures = data["exposures"].as_array().unwrap().iter();
        let reverb = exposures.filter(|e| e["name"].as_str().unwrap().starts_with("reverb-"));
        let reasons: Vec<_> = reverb.map(|e| e["reasons"].clone()).collect();
        let flows = data["closed_flows"]["status"].clone();
        (data["unresolved_listeners"].clone(), reasons, flows)
    };
    let nobody = json!([]);
    assert_eq!(look("n1").await.0, nobody);

    bind(instance, Side::Web, &Binding::Unresolved)
        .await
        .unwrap();
    for node in ["n1", "stranger"] {
        let (unresolved, reasons, flows) = look(node).await;
        assert_eq!((unresolved, reasons), (side.clone(), vec![]), "{node}");
        assert_eq!(flows, if node == "n1" { status } else { "unknown" });
    }
    assert_eq!(look("dev").await.0, nobody, "it has no listener");

    // The move of `n1` to `stranger` got no answer, so both temporary paths stay.
    bind(instance, Side::Web, &Binding::To("n1".into()))
        .await
        .unwrap();
    assert_eq!(look("n1").await.0, nobody);
    let op = operations::record("n1", "proof.moves", json!({})).await;
    let moved = operations::run_and_wait(&state, op.unwrap(), move |_| async move {
        let ways = ["n1", "stranger"].map(|node| Opening {
            node: node.into(),
            consumer: Some("dev".into()),
            service: "reverb".into(),
            zone: Zone::Wireguard,
            port: 8443,
            protocol: Protocol::Tcp,
            path: Path::Host,
            at: None,
        });
        let next = Binding::To("stranger".into());
        doubt_keeping(instance, Side::Web, &next, &ways)
            .await
            .unwrap();
        Err("no answer in time".into())
    });
    assert_eq!(moved.await.unwrap().status, db::Status::Failed);
    let why = json!([{"kind": "unfinished", "instance_id": instance}]);
    for node in ["n1", "stranger"] {
        let (unresolved, reasons, _) = look(node).await;
        assert_eq!(
            (unresolved, reasons),
            (side.clone(), vec![why.clone()]),
            "{node}"
        );
    }
    assert_eq!(look("dev").await.0, nobody);

    // What a deploy or an attachment change records once the node confirmed the listener.
    bind(instance, Side::Web, &Binding::To("stranger".into()))
        .await
        .unwrap();
    for node in ["n1", "stranger"] {
        let (unresolved, reasons, _) = look(node).await;
        assert_eq!((unresolved, reasons), (nobody.clone(), vec![]), "{node}");
    }
}

#[laravel::test(app = reading)]
async fn a_side_in_doubt_shows_when_no_flow_was_seen(app: Application) {
    names_the_side_in_doubt(app, "ok").await;
}

#[laravel::test(app = failing)]
async fn a_side_in_doubt_shows_when_the_audit_is_unreadable(app: Application) {
    names_the_side_in_doubt(app, "unknown").await;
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

// The grant to a node named in the path is checked by the whole Hub: see `a_firewall_preview_needs_a_grant_to_its_node`
// in `crates/hub/src/api/resource_tests/node_access.rs`. The reasons of the exporters and the AI Router are in the tests of
// those extensions (`crates/hub`).

/// `n1` as [`fleet`] leaves it, on record with its WireGuard address and ready for a switch, and the peer `n2` beside it.
async fn switchable(app: &Application) -> TestState {
    let state = state(app).await;
    orbit_hub_core::testing::record_serving().await;
    fleet(&state).await;
    let now = Utc::now();
    let agent = state.bus.agent().unwrap();
    db::insert_node("n2", "10.44.0.20", &[], now).await.unwrap();
    for name in ["n1", "n2"] {
        db::set_nats_key(name, &format!("synthetic-{name}"))
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
        if name == "n2" {
            agent.keep_firewall(name, fake::Node::default());
        }
        fake::announce_switchable(&state, name);
    }
    for name in ["n1", "n2"] {
        snapshot::deliver(&state, name).await.unwrap();
        settled(&state, name);
    }
    state
}

/// The Hub gets the report that `name` sends now.
fn settled(state: &TestState, name: &str) {
    let report = fake::report(state, name);
    state.node_states.record(report, Utc::now());
}

async fn put(state: &TestState, node: &str, body: Value) -> (StatusCode, Value) {
    let path = format!("/api/v1/nodes/{node}/firewall-access");
    call(state, Method::PUT, &path, Some(body)).await
}

/// What a refused request leaves alone: the records of the switch, every table, and what was sent.
async fn untouched(state: &TestState) -> impl PartialEq + std::fmt::Debug + use<> {
    let agent = state.bus.agent().unwrap();
    let mut nodes = Vec::new();
    for name in ["n1", "n2"] {
        let row = db::get_node(name).await.unwrap().unwrap().firewall;
        nodes.push((row, agent.firewall(name, |f| f.held.clone())));
    }
    let operations = db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'firewall.access'");
    let operations = operations.unwrap().scalar::<i64>().await.unwrap();
    let applies = agent
        .runs()
        .iter()
        .filter(|run| run.kind == "firewall.apply")
        .count();
    (nodes, operations, applies)
}

fn switching() -> Application {
    crate::app::testing_with(|state| {
        answered_by(state, |kind, _| {
            panic!("the node answers {kind} from the firewall it keeps")
        });
    })
}

#[laravel::test(app = switching)]
async fn a_switch_is_accepted_and_ends_with_what_the_node_confirmed(app: Application) {
    let state = switchable(&app).await;
    let agent = state.bus.agent().unwrap();
    let other = agent.firewall("n2", |f| f.held.clone());
    for (access, changed) in [("strict", true), ("strict", false), ("legacy", true)] {
        let (status, body) = put(&state, "n1", json!({"access": access})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = &body["data"];
        assert_eq!(
            (&op["kind"], &op["node"]),
            (&json!("firewall.access"), &json!("n1"))
        );
        assert_eq!(op["input"], json!({"access": access}));
        let done = finished(&state, op["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let revision = agent.firewall("n1", |f| f.applied()).unwrap().revision;
        assert_eq!(
            done["result"],
            json!({"node": "n1", "access": access, "changed": changed, "revision": revision})
        );
        settled(&state, "n1");
        let row = db::get_node("n1").await.unwrap().unwrap().firewall;
        assert_eq!(row.access.as_str(), access);
        assert_eq!(agent.firewall("n1", |f| f.access()), row.access);
    }
    assert_eq!(agent.firewall("n2", |f| f.held.clone()), other);

    // One that the node cannot confirm fails with the node's reason, and leaves everything as it was.
    agent.firewall("n1", |f| f.reverts = true);
    let (_, body) = put(&state, "n1", json!({"access": "strict"})).await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        (&done["status"], &done["error_code"]),
        (&json!("failed"), &json!("firewall.unconfirmed"))
    );
    assert_eq!(agent.firewall("n1", |f| f.access()), Access::Legacy);
}

#[laravel::test(app = switching)]
async fn a_switch_refuses_what_is_still_to_resolve_and_changes_nothing(app: Application) {
    use orbit_proto::firewall::{BootUnitState, FirewallState, PolicyMode};

    let state = switchable(&app).await;
    let now = Utc::now();
    db::insert_node("mac", "10.44.0.21", &[], now)
        .await
        .unwrap();
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let agentless = db::insert_node("bare", "10.44.0.22", &[], now).await;
    agentless.unwrap();
    db::sql("UPDATE nodes SET agent = 0 WHERE name = 'bare'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    // The new nodes marked the others, whose peers can dial them.
    for name in ["n1", "n2"] {
        snapshot::deliver(&state, name).await.unwrap();
        settled(&state, name);
    }
    let before = untouched(&state).await;
    let strict = || json!({"access": "strict"});
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;
    for (node, body, status, code) in [
        ("nope", strict(), StatusCode::NOT_FOUND, "not_found"),
        (
            "mac",
            strict(),
            unprocessable,
            "firewall_rule.platform_unsupported",
        ),
        ("bare", strict(), unprocessable, "node.agent_required"),
        ("n1", json!({}), unprocessable, "validation.failed"),
        (
            "n1",
            json!({"access": "open"}),
            unprocessable,
            "validation.failed",
        ),
        (
            "n1",
            json!({"access": true}),
            unprocessable,
            "validation.failed",
        ),
        (
            "n1",
            json!({"access": "strict", "force": true}),
            unprocessable,
            "validation.failed",
        ),
        ("n1", json!(["strict"]), unprocessable, "validation.failed"),
    ] {
        let (got, answer) = put(&state, node, body.clone()).await;
        assert_eq!(
            (got, &answer["error"]["code"]),
            (status, &json!(code)),
            "{node} {body}"
        );
    }

    // The node itself is not ready. The way back is held up by none of it.
    type Change = fn(&mut FirewallState);
    let reports: [(&str, Change); 5] = [
        ("firewall.boot_unit_missing", |f| f.boot = None),
        ("firewall.boot_unit_disabled", |f| {
            f.boot = Some(BootUnitState::Disabled.into())
        }),
        ("firewall.boot_unit_failed", |f| {
            f.boot.as_mut().unwrap().failure = Some("firewall.store_failed: synthetic".into());
        }),
        ("firewall.ufw_active", |f| f.mode = PolicyMode::Coexist),
        ("firewall.not_in_sync", |f| f.in_sync = Some(false)),
    ];
    let n1 = async || db::get_node("n1").await.unwrap().unwrap();
    let refuses = async |code: &str| {
        let (status, answer) = put(&state, "n1", strict()).await;
        assert_eq!(
            (status, &answer["error"]["code"]),
            (StatusCode::CONFLICT, &json!(code))
        );
        let back = snapshot::switch::refuse(&state, &n1().await, Access::Legacy).await;
        assert_eq!(back, Ok(()), "{code}");
        answer
    };
    for (code, change) in reports {
        let mut report = fake::report(&state, "n1");
        change(report.firewall.as_mut().unwrap());
        assert!(state.node_states.record(report, Utc::now()));
        refuses(code).await;
    }
    settled(&state, "n1");
    let failed = rule("allow", "9000", "any", Some("firewall_rule.apply_failed")).await;
    let answer = refuses("firewall.rules_unfinished").await;
    let text = answer["error"]["message"].as_str().unwrap();
    assert!(text.contains(&failed.to_string()), "{text}");
    fdb::delete(failed).await.unwrap();

    // A side of an Instance may have the listener of `n1`, and nobody can tell.
    db::set_role("n1", "websocket", "active", now)
        .await
        .unwrap();
    let instance =
        orbit_hub_core::testing::instance_on("dev", "shop", "laravel-app", "active").await;
    let side = Side::Web;
    bind(instance, side, &Binding::Unresolved).await.unwrap();
    let answer = refuses("firewall.listener_unresolved").await;
    let named = json!([{"instance_id": instance, "side": "web", "node": "dev"}]);
    assert_eq!(answer["error"]["details"]["unresolved_listeners"], named);
    bind(instance, side, &Binding::None).await.unwrap();

    fake::announce(&state, "n1");
    let (_, answer) = put(&state, "n1", strict()).await;
    assert_eq!(answer["error"]["code"], "firewall.agent_outdated");
    fake::announce_switchable(&state, "n1");

    // Another firewall change runs, and it is refused beside a switch as well.
    let running = operations::record("n1", "firewall.allow", json!({"rule_id": 99}))
        .await
        .unwrap();
    for access in ["strict", "legacy"] {
        let (status, answer) = put(&state, "n1", json!({"access": access})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["error"]["code"], "operation.target_busy");
    }
    db::sql("DELETE FROM operations WHERE id = ?1")
        .unwrap()
        .bind(running.id.to_string())
        .statement()
        .await
        .unwrap();
    crate::presence::test_go_offline(&state, "n1", now).await;
    for access in ["strict", "legacy"] {
        let (status, answer) = put(&state, "n1", json!({"access": access})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["error"]["code"], "node.offline");
    }
    assert_eq!(untouched(&state).await, before);
}

/// What refuses strict access never keeps a node from going back.
#[laravel::test(app = switching)]
async fn legacy_is_allowed_with_failed_rules_and_an_unresolved_listener(app: Application) {
    let state = switchable(&app).await;
    let (_, body) = put(&state, "n1", json!({"access": "strict"})).await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    rule("allow", "9000", "any", Some("firewall_rule.apply_failed")).await;
    db::set_role("n1", "websocket", "active", Utc::now())
        .await
        .unwrap();
    let instance =
        orbit_hub_core::testing::instance_on("dev", "shop", "laravel-app", "active").await;
    bind(instance, Side::Web, &Binding::Unresolved)
        .await
        .unwrap();
    let running = operations::record("n1", "firewall.access", json!({"access": "strict"}));
    let running = running.await.unwrap();
    let rule = json!({"action": "deny", "port": "25", "protocol": "tcp"});
    let path = "/api/v1/nodes/n1/firewall-rules";
    let (_, busy) = call(&state, Method::POST, path, Some(rule)).await;
    assert_eq!(busy["error"]["code"], "operation.target_busy");
    db::sql("DELETE FROM operations WHERE id = ?1")
        .unwrap()
        .bind(running.id.to_string())
        .statement()
        .await
        .unwrap();
    let (status, body) = put(&state, "n1", json!({"access": "legacy"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let agent = state.bus.agent().unwrap();
    assert_eq!(agent.firewall("n1", |f| f.access()), Access::Legacy);
}
