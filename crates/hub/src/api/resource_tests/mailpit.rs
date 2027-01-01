use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{RoleSettings, action, state::NodeState};
use serde_json::{Value, json};

use crate::{
    api::tests::{TestState, call, finished, state},
    bus::{Bus, fake::Agent},
    db::{self, routes},
};

/// The one Mailpit Route a node has, if any.
async fn mailpit_on(node: &str) -> Option<routes::Route> {
    let mut all = routes::mailpit_on(node).await.unwrap();
    assert!(all.len() < 2, "{all:?}");
    all.pop()
}

const HOLDER: &str = "10.44.0.17";

/// What a node answers: `dev` reports itself switched once a converge names a target, unless its switch is `pending`.
fn answer(kind: &str, params: &Value) -> Value {
    match kind {
        action::ROLE_REMOVE => json!({"kept_for": ["websocket"]}),
        action::NODE_CONVERGE => {
            let mut state = report(params["mail_target"]["address"].as_str());
            let mut out = json!({"roles": {"app-dev": {"status": "converged"}}});
            if params["mail_target"]["address"] == "10.44.0.99" {
                state.development_mail = None;
                out["mail"] =
                    json!({"status": "pending", "problems": ["instance-1: instance.busy"]});
            }
            out["state"] = json!(state);
            out
        }
        _ => json!({}),
    }
}

fn report(mail: Option<&str>) -> NodeState {
    let mut state: NodeState = serde_json::from_value(json!({
        "node": "dev",
        "observed_at": Utc::now(),
        "roles": {"app-dev": {"planned": "p", "applied": "p", "drift": []}},
        "tools": {},
        "settings": "s",
        "role_settings": RoleSettings::default().digest(),
    }))
    .unwrap();
    state.development_mail = mail.map(|address| format!("{address}:1025"));
    state
}

fn mail_fleet() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| Ok(answer(kind, params)));
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

async fn online(s: &TestState, name: &str, ip: &str, roles: &[&str]) {
    let now = Utc::now();
    let agent = s.bus.agent().unwrap();
    db::insert_node(name, ip, &[], now).await.unwrap();
    db::sql("UPDATE nodes SET wireguard_ip = ?2 WHERE name = ?1")
        .unwrap()
        .bind(name)
        .bind(ip)
        .statement()
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
    s.node_states.record_known_roles(
        name,
        orbit_proto::state::KnownRoles {
            known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
            ..Default::default()
        },
    );
}

async fn run(s: &TestState, method: Method, uri: &str, body: Value) -> Value {
    let (status, reply) = call(s, method, uri, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    done
}

async fn converge_dev(s: &TestState) -> Value {
    run(s, Method::POST, "/api/v1/nodes/dev/converge", json!({})).await["result"]["nodes"]["dev"]
        .clone()
}

/// The Route and ports `dev` got for its own Mailpit before the fleet one.
async fn own_mailpit(s: &TestState, ui_port: u16) -> i64 {
    db::node_settings::set_settings(
        "dev",
        &RoleSettings {
            mailpit_smtp_port: Some(1125),
            mailpit_ui_port: Some(ui_port),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = routes::insert_mailpit(
        &routes::NewRoute {
            domain: format!("mailpit.dev.{}", s.domain_suffix),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: None,
            web_root: None,
            upstream: Some(format!("http://127.0.0.1:{ui_port}")),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    routes::set_status(id, "active", Utc::now()).await.unwrap();
    id
}

fn orders(s: &TestState, kind: &str, node: &str) -> Vec<Value> {
    let agent = s.bus.agent().unwrap();
    agent
        .runs()
        .into_iter()
        .filter(|run| run.kind == kind && run.node == node)
        .map(|run| run.params)
        .collect()
}

#[laravel::test(app = mail_fleet)]
async fn mail_dev_owns_the_private_fleet_route_and_only_one_node_holds_it(app: Application) {
    let s = state(&app).await;
    online(&s, "services", HOLDER, &["websocket"]).await;
    online(&s, "other", "10.44.0.18", &[]).await;
    run(
        &s,
        Method::POST,
        "/api/v1/nodes/services/roles",
        json!({"role": "mail-dev"}),
    )
    .await;
    let route = mailpit_on("services").await.unwrap();
    assert_eq!(route.domain, format!("mailpit.{}", s.domain_suffix));
    assert_eq!(
        (route.status.as_str(), route.publication.as_str()),
        ("active", "private")
    );
    assert_eq!(route.upstream.as_deref(), Some("http://127.0.0.2:8026"));
    // Only WireGuard peers are answered, also where the websocket role opens Caddy's ports to every network.
    let sites = orders(&s, action::ROUTE_CADDY_CONVERGE, "services");
    let network = crate::access::WireGuardNetwork::configured().cidr();
    assert_eq!(sites[0]["sites"][0]["clients"], json!([network]));
    // Outside a Cluster no Router is involved.
    assert!(orders(&s, action::CLUSTER_CADDY_CONFIGURE, "services").is_empty());
    // Installing the holder switches nothing.
    assert!(orders(&s, action::ROLE_ADD, "services")[0]["mail_target"].is_null());

    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/other/roles",
        Some(json!({"role": "mail-dev"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation.failed");
    assert_eq!(
        body["error"]["details"]["role"][0],
        "Role [mail-dev] is already assigned to node [services]."
    );
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/routes/{}", route.id),
        Some(json!({"domain": "other.orbit"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "route.target_conflict");

    // A new app-dev node switches with its install.
    run(
        &s,
        Method::POST,
        "/api/v1/nodes/other/roles",
        json!({"role": "app-dev"}),
    )
    .await;
    assert_eq!(
        orders(&s, action::ROLE_ADD, "other")[0]["mail_target"],
        json!({"address": HOLDER, "port": 1025})
    );
    assert!(mailpit_on("other").await.is_none());

    run(
        &s,
        Method::DELETE,
        "/api/v1/nodes/services/roles/mail-dev",
        json!({"force": true}),
    )
    .await;
    assert!(mailpit_on("services").await.is_none());
    let sites = orders(&s, action::ROUTE_CADDY_CONVERGE, "services");
    assert_eq!(sites.last().unwrap()["sites"], json!([]));
    assert_eq!(
        orbit_hub_core::development_mail::target().await.unwrap(),
        None
    );
}

#[laravel::test(app = mail_fleet)]
async fn a_node_keeps_its_own_mailpit_route_until_it_switched(app: Application) {
    let s = state(&app).await;
    online(&s, "dev", "10.44.0.5", &["app-dev"]).await;
    // The old setting allowed any port, also the one the fleet's Mailpit uses now.
    let own = own_mailpit(&s, 8026).await;
    s.node_states.record_receipt(report(None), Utc::now());

    // No holder: a full converge names no target and leaves the Route and the stored ports.
    run(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/converge",
        json!({"full": true}),
    )
    .await;
    let sent = orders(&s, action::NODE_CONVERGE, "dev");
    assert!(sent[0]["mail_target"].is_null(), "{sent:?}");
    // An agent from before the fleet Mailpit still learns where its own one listens.
    assert_eq!(sent[0]["settings"]["mailpit_smtp_port"], 1125);
    assert_eq!(mailpit_on("dev").await.unwrap().id, own);
    s.node_states.record_receipt(report(None), Utc::now());

    // A holder the node could not fully switch to yet.
    online(&s, "services", "10.44.0.99", &["websocket", "mail-dev"]).await;
    let out = converge_dev(&s).await;
    assert_eq!(out["mail"]["status"], "pending", "{out}");
    assert_eq!(mailpit_on("dev").await.unwrap().id, own);

    db::sql("UPDATE nodes SET wireguard_ip = ?1 WHERE name = 'services'")
        .unwrap()
        .bind(HOLDER)
        .statement()
        .await
        .unwrap();
    converge_dev(&s).await;
    assert_eq!(
        orders(&s, action::NODE_CONVERGE, "dev").last().unwrap()["mail_target"],
        json!({"address": HOLDER, "port": 1025})
    );
    assert!(mailpit_on("dev").await.is_none());
    let sites = orders(&s, action::ROUTE_CADDY_CONVERGE, "dev");
    assert_eq!(sites.last().unwrap()["sites"], json!([]));
    let dev = db::get_node("dev").await.unwrap().unwrap();
    assert_eq!(dev.settings, RoleSettings::default());

    // Again: nothing to send. The node's next full report is in sync.
    let mut settled = report(Some(HOLDER));
    settled.pki = crate::pki::reported("dev").await;
    settled.firewall = Some(orbit_proto::firewall::FirewallState {
        mode: orbit_proto::firewall::PolicyMode::Enforce,
        detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
        transport_ports: Some(s.firewall_ports.transport()),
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
    });
    s.node_states.record_receipt(settled, Utc::now());
    let sent = s.bus.agent().unwrap().runs().len();
    let out = converge_dev(&s).await;
    assert_eq!(out["status"], "unchanged", "{out}");
    let again: Vec<_> = s.bus.agent().unwrap().runs()[sent..]
        .iter()
        .map(|run| run.kind.clone())
        .filter(|kind| kind == action::NODE_CONVERGE || kind == action::ROUTE_CADDY_CONVERGE)
        .collect();
    assert!(again.is_empty(), "{again:?}");

    // A Route left behind after the switch still goes.
    own_mailpit(&s, 8026).await;
    converge_dev(&s).await;
    assert!(mailpit_on("dev").await.is_none());
}

/// An Instance that needs another PHP or Bun minor converges the node's runtimes on its own. That order names no mail
/// target, so the node keeps its Mailpit, Route and ports until a converge that also cleans them up.
#[laravel::test(app = mail_fleet)]
async fn a_runtime_converge_leaves_development_mail_to_an_ordinary_one(app: Application) {
    let s = state(&app).await;
    online(&s, "dev", "10.44.0.5", &["app-dev"]).await;
    online(&s, "services", HOLDER, &["mail-dev"]).await;
    let own = own_mailpit(&s, 8125).await;
    let mut before = report(None);
    before.runtimes = Some("another set".into());
    s.node_states.record_receipt(before, Utc::now());

    let hook = s.hooks.converge_runtimes.unwrap();
    let out = hook(&s, "dev", None).await.unwrap();
    assert_eq!(out["runtimes"], "converged", "{out}");
    let sent = orders(&s, action::NODE_CONVERGE, "dev");
    assert_eq!(sent.len(), 1);
    assert!(sent[0]["runtimes"].is_object());
    assert!(sent[0].get("mail_target").is_none(), "{}", sent[0]);
    assert_eq!(mailpit_on("dev").await.unwrap().id, own);
    let dev = db::get_node("dev").await.unwrap().unwrap();
    assert_eq!(dev.settings.mailpit_ui_port, Some(8125));

    converge_dev(&s).await;
    assert!(mailpit_on("dev").await.is_none());
    let dev = db::get_node("dev").await.unwrap().unwrap();
    assert_eq!(dev.settings, RoleSettings::default());
}

/// A holder that is app-dev too keeps its own Route beside the fleet's until its containers switched.
#[laravel::test(app = mail_fleet)]
async fn a_holder_that_is_app_dev_too_serves_both_routes_until_it_switched(app: Application) {
    let s = state(&app).await;
    online(&s, "dev", HOLDER, &["app-dev"]).await;
    let own = own_mailpit(&s, 8026).await;
    run(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/roles",
        json!({"role": "mail-dev"}),
    )
    .await;
    assert!(orders(&s, action::ROLE_ADD, "dev")[0]["mail_target"].is_null());
    let ids = async || -> Vec<i64> {
        let all = routes::mailpit_on("dev").await.unwrap();
        all.iter().map(|route| route.id).collect()
    };
    let both = ids().await;
    assert_eq!((both.len(), both[0]), (2, own));
    let sites = orders(&s, action::ROUTE_CADDY_CONVERGE, "dev");
    let sites = sites.last().unwrap()["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 2, "{sites:?}");
    // Each reaches its own listener, although the node's UI already had the fleet's port.
    let upstream = |domain: &str| {
        let site = sites.iter().find(|site| site["domain"] == domain).unwrap();
        site["upstream"].clone()
    };
    assert_eq!(upstream("mailpit.dev.orbit"), "http://127.0.0.1:8026");
    assert_eq!(upstream("mailpit.orbit"), "http://127.0.0.2:8026");
    // The node's own Route is served as it was; only the fleet's names its clients.
    assert_eq!(
        sites
            .iter()
            .filter(|site| site["clients"].is_array())
            .count(),
        1
    );

    s.node_states.record_receipt(report(None), Utc::now());
    converge_dev(&s).await;
    assert_eq!(ids().await, [both[1]]);

    // Taking app-dev away leaves the fleet's Route.
    run(
        &s,
        Method::DELETE,
        "/api/v1/nodes/dev/roles/app-dev",
        json!({"force": true}),
    )
    .await;
    assert_eq!(ids().await, [both[1]]);
}

/// The active Route a `mail-dev` holder has, for a fixture whose converge should find nothing to do.
pub(in crate::api) async fn seed_fleet_route(s: &TestState, holder: &str) {
    let id = routes::insert_fleet_mailpit(
        &routes::NewRoute {
            domain: format!("mailpit.{}", s.domain_suffix),
            publication: "private".into(),
            node: holder.into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.2:8026".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    routes::set_status(id, "active", Utc::now()).await.unwrap();
}
