//! Caller identity by WireGuard address, access scopes, and `node:access:add` / `node:access:remove`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::access::{
    self, AccessRemovalHook, HookFuture, Revocation, RevokeFailure, RevokeFailureCode,
    RevokeFuture, RevokeTargetKind, Scope,
};
use crate::api::metrics_node_tests::{self as metrics_node, MetricsNode};
use crate::api::tests::{SERVING_NODE, call, record_serving, state};
use crate::{AppState, db};

const MAC: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 6);

/// A request from `ip`, with no bearer token.
async fn from(
    app: &Application,
    ip: impl Into<IpAddr>,
    method: Method,
    uri: &str,
) -> (StatusCode, Value) {
    record_serving().await;
    let res = app.request(method, uri).with_ip(ip.into()).await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

/// Records an operator node through node:add, as the serving host.
async fn operator(app: &Application, name: &str, ip: &str, platform: &str) -> Value {
    let s = state(app).await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": name, "wireguard_ip": ip, "agent": false, "platform": platform})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"].clone()
}

async fn grant(app: &Application, serving: &str, consumer: &str) -> Value {
    let s = state(app).await;
    let (status, body) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/nodes/{serving}/access/{consumer}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

#[laravel::test(app = crate::app::testing)]
async fn an_unknown_address_is_refused_and_a_bearer_token_does_not_help(app: Application) {
    record_serving().await;
    let res = app
        .request(Method::GET, "/api/v1/hub/status")
        .with_ip(IpAddr::V4(Ipv4Addr::new(10, 44, 0, 99)))
        .token("t")
        .header("x-forwarded-for", crate::api::tests::SERVING_IP.to_string())
        .header(
            "forwarded",
            format!("for={}", crate::api::tests::SERVING_IP),
        )
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    assert_eq!(body["error"]["code"], "peer.identity_unknown");
    // A request whose peer the server does not know is no node either.
    let res = app
        .request(Method::GET, "/api/v1/hub/status")
        .with_ip(Ipv4Addr::UNSPECIFIED)
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    // /health stays open.
    let res = app
        .request(Method::GET, "/health")
        .with_ip(Ipv4Addr::new(10, 44, 0, 99))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
}

fn testing_with_trusted_proxy() -> Application {
    crate::app::testing_builder(|_| {})
        .with_config(|config, _| {
            config.set(access::TrustedProxies::parse("10.44.0.2").expect("valid trusted proxy IP"));
        })
        .create()
}

#[laravel::test(app = testing_with_trusted_proxy)]
async fn trusted_proxy_preserves_forwarded_headers_through_http_kernel(app: Application) {
    record_serving().await;
    let proxy = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 2));

    // A proxied request from the configured trusted proxy keeps X-Forwarded-For and
    // X-Forwarded-Proto through laravel-rust's kernel and authenticates the WireGuard peer.
    let ok = app
        .request(Method::GET, "/api/v1/hub/status")
        .with_ip(proxy)
        .header("host", "gateway.orbit")
        .header("origin", "https://gateway.orbit")
        .header("sec-fetch-site", "same-origin")
        .header("x-forwarded-for", crate::api::tests::SERVING_IP.to_string())
        .header("x-forwarded-proto", "https")
        .await;
    assert_eq!(ok.status(), StatusCode::OK, "{}", ok.text());

    // A request from an untrusted peer still has its forwarded headers stripped and is refused.
    let untrusted = app
        .request(Method::GET, "/api/v1/hub/status")
        .with_ip(IpAddr::V4(Ipv4Addr::new(10, 44, 0, 99)))
        .header("x-forwarded-for", crate::api::tests::SERVING_IP.to_string())
        .header("x-forwarded-proto", "https")
        .await;
    assert_eq!(untrusted.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_str(&untrusted.text()).unwrap();
    assert_eq!(body["error"]["code"], "peer.identity_unknown");
}

/// Direct WireGuard peers and peers behind the trusted proxy get the same decision: the caller is the socket peer or the
/// last address the trusted proxy forwarded, and a grant reaches only its own node.
#[laravel::test(app = testing_with_trusted_proxy)]
async fn admission_and_node_grants(app: Application) {
    const MINI: &str = "10.44.0.9";
    const NICK: &str = "10.44.0.6";
    const PROXY: &str = "10.44.0.2";
    const STRANGER: &str = "10.44.0.99";
    const SABRE: &str = "/api/v1/nodes/sabre";
    const SHARK: &str = "/api/v1/nodes/shark";
    const HUB: &str = "/api/v1/hub/status";
    const UNKNOWN: Option<(&str, Option<&str>)> = Some(("peer.identity_unknown", None));
    const fn needs(node: &'static str) -> Option<(&'static str, Option<&'static str>)> {
        Some(("node_access.required", Some(node)))
    }

    operator(&app, "mini", MINI, "macos").await;
    operator(&app, "nick", NICK, "macos").await;
    for (node, host) in [("sabre", "10.44.0.10"), ("shark", "10.44.0.11")] {
        db::insert_node(node, host, &[], Utc::now()).await.unwrap();
    }
    grant(&app, "sabre", "mini").await;
    let serving = crate::api::tests::SERVING_IP.to_string();
    let prepended = format!("{serving}, {MINI}");

    for (peer, forwarded_for, uri, refused) in [
        (MINI, None, SABRE, None),
        (MINI, None, SHARK, needs("shark")),
        (MINI, None, HUB, needs(SERVING_NODE)),
        (NICK, None, SABRE, needs("sabre")),
        (STRANGER, None, SABRE, UNKNOWN),
        // Only the proxy's forwarded address counts.
        (MINI, Some(serving.as_str()), HUB, needs(SERVING_NODE)),
        (STRANGER, Some(serving.as_str()), HUB, UNKNOWN),
        (STRANGER, Some(MINI), SABRE, UNKNOWN),
        (PROXY, Some(serving.as_str()), HUB, None),
        (PROXY, Some(MINI), SABRE, None),
        (PROXY, Some(MINI), SHARK, needs("shark")),
        (PROXY, Some(NICK), SABRE, needs("sabre")),
        (PROXY, Some(STRANGER), SABRE, UNKNOWN),
        (PROXY, Some(prepended.as_str()), HUB, needs(SERVING_NODE)),
        (PROXY, None, SABRE, UNKNOWN),
    ] {
        let mut request = app
            .request(Method::GET, uri)
            .with_ip(peer.parse::<IpAddr>().unwrap())
            .header("forwarded", format!("for={serving}"));
        if let Some(address) = forwarded_for {
            request = request
                .header("host", "hub.orbit")
                .header("x-forwarded-for", address)
                .header("x-forwarded-proto", "https");
        }
        let response = request.await;
        let case = format!("{peer} for {forwarded_for:?} {uri}: {}", response.text());
        let body: Value = serde_json::from_str(&response.text()).unwrap();
        let Some((code, node)) = refused else {
            assert_eq!(response.status(), StatusCode::OK, "{case}");
            continue;
        };
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
        assert_eq!(body["error"]["code"], code, "{case}");
        assert_eq!(
            body["error"]["details"]["serving_node"]["name"].as_str(),
            node,
            "{case}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn the_serving_host_reaches_everything_without_a_grant(app: Application) {
    let (status, body) = from(
        &app,
        crate::api::tests::SERVING_IP,
        Method::GET,
        "/api/v1/hub/status",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Routes match by HTTP method: `HEAD` reaches a `GET` route, through the node access check too, and answers no body,
/// while a method the route does not register is refused.
#[laravel::test(app = crate::app::testing)]
async fn head_reaches_a_get_route_and_an_unregistered_method_does_not(app: Application) {
    record_serving().await;
    let serving = crate::api::tests::SERVING_IP;
    for uri in ["/health", "/api/v1/hub/status"] {
        let res = app.request(Method::HEAD, uri).with_ip(serving).await;
        assert_eq!(res.status(), StatusCode::OK, "HEAD {uri}");
        assert_eq!(res.text(), "", "HEAD {uri}");
    }
    let (status, _) = from(&app, serving, Method::POST, "/health").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = from(&app, serving, Method::DELETE, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[laravel::test(app = crate::app::testing)]
async fn an_operator_node_needs_a_grant_to_the_hub_node(app: Application) {
    let mac = operator(&app, "nick", "10.44.0.6", "macos").await;
    assert_eq!(mac["agent"], json!({"state": "agentless", "since": null}));
    assert_eq!(mac["wireguard_ip"], "10.44.0.6");
    assert_eq!(mac["platform"], "macos");
    let (status, body) = from(&app, MAC, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "node_access.required");
    assert_eq!(body["error"]["details"]["consumer_node"]["name"], "nick");
    assert_eq!(
        body["error"]["details"]["serving_node"]["name"],
        SERVING_NODE
    );
    let added = grant(&app, SERVING_NODE, "nick").await;
    assert_eq!(added["already_exists"], false);
    let (status, _) = from(&app, MAC, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::OK);
    // A grant to the Hub node reaches every node.
    db::insert_node("sabre", "10.44.0.10", &[], Utc::now())
        .await
        .unwrap();
    let (status, _) = from(&app, MAC, Method::GET, "/api/v1/nodes/sabre").await;
    assert_eq!(status, StatusCode::OK);
    // An IPv4 address the server sees as IPv6 is the same caller.
    let mapped = IpAddr::V6(MAC.to_ipv6_mapped());
    let (status, _) = from(&app, mapped, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::OK);
}

#[laravel::test(app = metrics_node::app)]
async fn a_grant_to_one_node_reaches_that_node_and_lists_only(app: Application) {
    operator(&app, "mini", "10.44.0.9", "macos").await;
    db::insert_node("sabre", "10.44.0.10", &[], Utc::now())
        .await
        .unwrap();
    db::insert_node("shark", "10.44.0.11", &[], Utc::now())
        .await
        .unwrap();
    let mini = Ipv4Addr::new(10, 44, 0, 9);
    let (status, _) = from(&app, mini, Method::GET, "/api/v1/nodes").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no grant reaches no collection"
    );
    grant(&app, "sabre", "mini").await;
    let (_, list) = from(&app, mini, Method::GET, "/api/v1/nodes").await;
    let listed = list["data"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|node| node["name"] == "sabre" && node["drift"].is_object())
    );
    assert!(
        listed
            .iter()
            .any(|node| node["name"] == "shark" && node.get("drift").is_none())
    );
    for (uri, expected) in [
        ("/api/v1/nodes", StatusCode::OK),
        ("/api/v1/nodes/sabre", StatusCode::OK),
        ("/api/v1/nodes/shark", StatusCode::FORBIDDEN),
        ("/api/v1/nodes/nope", StatusCode::FORBIDDEN),
        ("/api/v1/hub/status", StatusCode::FORBIDDEN),
    ] {
        let (status, body) = from(&app, mini, Method::GET, uri).await;
        assert_eq!(status, expected, "{uri}: {body}");
    }
    let (_, body) = from(&app, mini, Method::GET, "/api/v1/nodes/shark").await;
    assert_eq!(body["error"]["details"]["serving_node"]["name"], "shark");
    // A grant to one serving node cannot widen the caller's authority.
    let (status, _) = from(&app, mini, Method::PUT, "/api/v1/nodes/shark/access/mini").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let response = app
        .post("/api/v1/nodes/sabre/roles")
        .with_ip(mini)
        .json(json!({"role": "hub"}))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.text().contains("node_access.required"));
    // It reads an Instance there, and runs no command in it.
    let status = crate::db::instances::status::ACTIVE;
    let id = orbit_hub_test_support::instance_on("sabre", "shop", "laravel-app", status).await;
    let uri = format!("/api/v1/instances/{id}");
    assert_eq!(from(&app, mini, Method::GET, &uri).await.0, StatusCode::OK);
    let response = app
        .post(format!("{uri}/exec"))
        .with_ip(mini)
        .json(json!({"command": "true"}))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.text().contains("node_access.required"));

    // It gets no Tasks report either, not of all Projects and not of the one there. Another node computes that report, and
    // nothing of a refused request reaches it, also while the caller has access to that very node.
    let s = state(&app).await;
    for slug in ["ai-router", "tasks"] {
        let uri = format!("/api/v1/extensions/{slug}/enable");
        assert_eq!(call(&s, Method::POST, &uri, None).await.0, StatusCode::OK);
    }
    let metrics = MetricsNode::start(&app, &s).await;
    let project = crate::db::instances::get(id)
        .await
        .unwrap()
        .unwrap()
        .project_id;
    let asked = || metrics.asked("metrics.task_report").len();
    let reports = [
        "/api/v1/task-insights".to_owned(),
        format!("/api/v1/task-insights?project_id={project}"),
    ];
    for reached in ["sabre", metrics_node::NODE] {
        grant(&app, reached, "mini").await;
        for uri in &reports {
            let (status, body) = from(&app, mini, Method::GET, uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["error"]["code"], "node_access.required");
            assert!(body.get("data").is_none(), "{body}");
        }
        let (status, body) =
            from(&app, Ipv4Addr::new(10, 44, 0, 99), Method::GET, &reports[0]).await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (StatusCode::FORBIDDEN, &json!("peer.identity_unknown"))
        );
        assert_eq!(asked(), 0);
    }
    // With access to the Hub it reads both, and the node is asked for what the caller asked.
    grant(&app, SERVING_NODE, "mini").await;
    for (uri, expected) in reports.iter().zip([Value::Null, json!(project)]) {
        let (status, body) = from(&app, mini, Method::GET, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let question = metrics.asked("metrics.task_report").pop().unwrap();
        assert_eq!(question["project_id"], expected);
    }
    assert_eq!(asked(), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn a_grant_to_one_node_cannot_replace_its_wireguard_key_or_remove_it(app: Application) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let s = state(&app).await;
    operator(&app, "mini", "10.44.0.9", "macos").await;
    operator(&app, "ipad", "10.44.0.12", "ipados").await;
    active_node("sabre", "10.44.0.10", "app-dev").await;
    grant(&app, "ipad", "mini").await;
    grant(&app, "sabre", "mini").await;
    let mini = Ipv4Addr::new(10, 44, 0, 9);
    let key = STANDARD.encode([7u8; 32]);
    let scoped = |method: Method, uri: &'static str, input: Value| {
        app.request(method, uri).with_ip(mini).json(input)
    };

    // The grant still reaches the node's own settings.
    let allowed = scoped(
        Method::PATCH,
        "/api/v1/nodes/ipad",
        json!({"settings": {"caddy_http_port": 8480}}),
    )
    .await;
    assert_eq!(allowed.status(), StatusCode::OK, "{}", allowed.text());

    for (method, uri, input) in [
        (
            Method::PATCH,
            "/api/v1/nodes/ipad",
            json!({"wireguard_public_key": key}),
        ),
        (
            Method::DELETE,
            "/api/v1/nodes/ipad",
            json!({"offline": true, "force": true}),
        ),
        (
            Method::DELETE,
            "/api/v1/nodes/sabre/roles/app-dev",
            json!({"force": true}),
        ),
    ] {
        let refused = scoped(method.clone(), uri, input).await;
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri}: {}",
            refused.text()
        );
        let body: Value = refused.json();
        assert_eq!(body["error"]["code"], "node_access.required", "{uri}");
        assert_eq!(
            body["error"]["details"]["serving_node"]["name"], SERVING_NODE,
            "{uri} names the Hub node"
        );
    }
    let ipad = db::get_node("ipad").await.unwrap().unwrap();
    assert!(ipad.wireguard_public_key.is_none());
    let role = db::get_role("sabre", "app-dev").await.unwrap().unwrap();
    assert_eq!(role.status, "active");
    assert!(
        db::sql("SELECT id FROM operations")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .is_none(),
        "a refused caller starts no Operation"
    );

    // Hub authority does both.
    let (status, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/ipad",
        Some(json!({"wireguard_public_key": key})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["wireguard_public_key"], key);
    let (status, body) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/ipad",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "node.remove");
}

async fn active_node(node: &str, host: &str, role: &str) {
    let now = Utc::now();
    db::insert_node(node, host, &[role.into()], now)
        .await
        .unwrap();
    db::set_role(node, role, "active", now).await.unwrap();
}

async fn scoped_instance(app: &Application) -> i64 {
    operator(app, "nick", "10.44.0.6", "macos").await;
    active_node("sabre", "10.44.0.10", "app-dev").await;
    grant(app, "sabre", "nick").await;
    crate::api::tests::instance_on(
        "sabre",
        "shop",
        "laravel-app",
        db::instances::status::ACTIVE,
    )
    .await
}

async fn requires_target_grant(
    app: &Application,
    node: &str,
    method: Method,
    uri: &str,
    input: Value,
) {
    let request = || {
        app.request(method.clone(), uri)
            .with_ip(MAC)
            .json(input.clone())
    };
    let before = crate::api::tests::operation_count().await;
    let refused = request().await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "{uri}: {}",
        refused.text()
    );
    let body: Value = serde_json::from_str(&refused.text()).unwrap();
    assert_eq!(body["error"]["code"], "node_access.required");
    assert_eq!(body["error"]["details"]["serving_node"]["name"], node);
    assert_eq!(crate::api::tests::operation_count().await, before, "{uri}");

    grant(app, node, "nick").await;
    crate::presence::test_seen("sabre", "0.1.0", Utc::now())
        .await
        .unwrap();
    let allowed = request().await;
    assert_eq!(
        allowed.status(),
        StatusCode::ACCEPTED,
        "{uri}: {}",
        allowed.text()
    );
    let body: Value = serde_json::from_str(&allowed.text()).unwrap();
    crate::api::tests::settle(&state(app).await, &body["data"]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn database_attach_requires_a_grant_to_the_server_node(app: Application) {
    use crate::db::databases as ddb;

    let instance = scoped_instance(&app).await;
    active_node("db-prod", "10.44.0.11", "database").await;
    let now = Utc::now();
    let server = ddb::upsert_server("pg", "pgsql", "db-prod", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    ddb::set_server_active(server, "10.44.0.11", None, now)
        .await
        .unwrap();
    let database = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "prod-db",
            driver: "pgsql",
            server_id: server,
            database: "prod",
            locale: None,
            username: "prod",
            password: "db-test-secret",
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

    requires_target_grant(
        &app,
        "db-prod",
        Method::PUT,
        &format!("/api/v1/instances/{instance}/database-connections/prod-db"),
        json!({}),
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn websocket_attach_requires_a_grant_to_the_listener_node(app: Application) {
    use crate::db::websockets as wdb;

    let instance = scoped_instance(&app).await;
    active_node("ws-prod", "10.44.0.12", "websocket").await;
    let now = Utc::now();
    let version = wdb::create("prod-app", "prod", "test-key", "ws-test-secret", now)
        .await
        .unwrap()
        .unwrap();
    wdb::record_node(&wdb::NodeRecord {
        node: "ws-prod".into(),
        epoch: version.epoch,
        revision: version.revision,
        address: "10.44.0.12".into(),
        bridge_address: None,
        applied_at: now,
    })
    .await
    .unwrap();

    requires_target_grant(
        &app,
        "ws-prod",
        Method::PUT,
        &format!("/api/v1/instances/{instance}/websocket-apps/prod-app"),
        json!({}),
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn instance_clone_requires_a_grant_to_the_destination_node(app: Application) {
    let instance = scoped_instance(&app).await;
    active_node("shark", "10.44.0.13", "app-prod").await;
    requires_target_grant(
        &app,
        "shark",
        Method::POST,
        &format!("/api/v1/instances/{instance}/clone"),
        json!({"node": "shark", "name": "production", "domain": "shop.orbit"}),
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn node_enrollment_requires_an_explicit_unicast_address_in_the_fleet(app: Application) {
    let s = state(&app).await;
    for agent in [true, false] {
        for address in [
            None,
            Some("192.168.6.40"),
            Some("127.0.0.1"),
            Some("169.254.1.2"),
            Some("255.255.255.255"),
            Some("10.44.0.255"),
            Some("::1"),
            Some("fe80::1"),
        ] {
            let mut input = json!({"name": "test", "agent": agent});
            if agent {
                input["host"] = json!("10.44.0.40");
                input["ssh_host_fingerprint"] = json!(crate::api::tests::FP);
            }
            if let Some(address) = address {
                input["wireguard_ip"] = json!(address);
            }
            let (status, body) = call(&s, Method::POST, "/api/v1/nodes", Some(input.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{input}: {body}");
            assert!(
                body["error"]["details"]["wireguard_ip"].is_array(),
                "{input}: {body}"
            );
        }
    }
    assert!(db::get_node("test").await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn invalid_legacy_addresses_cannot_identify_callers(app: Application) {
    state(&app).await;
    for (name, address) in [
        ("lan", "192.168.6.40"),
        ("loopback", "127.0.0.1"),
        ("link-local", "169.254.1.2"),
        ("broadcast", "10.44.0.255"),
    ] {
        let ip: IpAddr = address.parse().unwrap();
        db::access::insert_operator_node(name, address, "linux", Utc::now())
            .await
            .unwrap();
        grant(&app, SERVING_NODE, name).await;
        let (status, body) = from(&app, ip, Method::GET, "/api/v1/hub/status").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{address}: {body}");
        assert_eq!(body["error"]["code"], "peer.identity_unknown");
        let response = app
            .post("/mcp")
            .with_ip(ip)
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{address}: {}",
            response.text()
        );
        assert!(
            response.text().contains("peer.identity_unknown"),
            "{address}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_with_an_active_hub_role_has_no_control_plane_authority(app: Application) {
    db::insert_node("gw", "10.44.0.2", &["gateway".into()], Utc::now())
        .await
        .unwrap();
    db::access::insert_operator_node("polar", "10.44.0.8", "linux", Utc::now())
        .await
        .unwrap();
    sqlx_set_wireguard("gw", "10.44.0.2").await;
    let gw = Ipv4Addr::new(10, 44, 0, 2);
    let (status, _) = from(&app, gw, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a pending Hub role is no authority"
    );
    db::set_role("gw", "gateway", "active", Utc::now())
        .await
        .unwrap();
    let (status, _) = from(&app, gw, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an active Hub role is no authority"
    );
    // Grants still name the serving host, never the `gateway` role holder.
    let s = state(&app).await;
    assert!(!access::has_control_plane_authority(&s, "gw").await.unwrap());
    assert_eq!(
        access::hub_node(&s).await.unwrap().as_deref(),
        Some(SERVING_NODE)
    );
    grant(&app, "gw", "polar").await;
    let polar = Ipv4Addr::new(10, 44, 0, 8);
    let (status, _) = from(&app, polar, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    grant(&app, SERVING_NODE, "polar").await;
    let (status, _) = from(&app, polar, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::OK);
}

async fn sqlx_set_wireguard(node: &str, ip: &str) {
    db::sql("UPDATE nodes SET wireguard_ip = ?2 WHERE name = ?1")
        .unwrap()
        .bind(node)
        .bind(ip)
        .statement()
        .await
        .unwrap();
}

#[test]
fn scopes_follow_the_matched_route_and_its_parameters() {
    let node = [("node".into(), "sabre".into())];
    let instance = [("instance".into(), "7".into())];
    let scope = access::scope;
    assert_eq!(scope(&Method::GET, "/api/v1/nodes", &[]), Scope::Collection);
    assert_eq!(
        scope(&Method::GET, "/api/v1/instances", &[]),
        Scope::Collection
    );
    assert_eq!(scope(&Method::POST, "/api/v1/instances", &[]), Scope::Hub);
    assert_eq!(scope(&Method::GET, "/api/v1/hub/status", &[]), Scope::Hub);
    assert_eq!(
        scope(&Method::GET, "/api/v1/nodes/{node}", &node),
        Scope::Node("sabre".into())
    );
    assert_eq!(
        scope(&Method::PATCH, "/api/v1/nodes/{node}", &node),
        Scope::Node("sabre".into())
    );
    for (method, route) in [
        (Method::DELETE, "/api/v1/nodes/{node}"),
        (Method::DELETE, "/api/v1/nodes/{node}/roles/{role}"),
        (Method::PUT, "/api/v1/nodes/{node}/access/{consumer}"),
        (Method::POST, "/api/v1/nodes/{node}/credentials"),
        (Method::PATCH, "/api/v1/nodes/{node}/settings"),
        (Method::POST, "/api/v1/nodes/converge"),
        (Method::POST, "/api/v1/nodes/{node}/roles"),
        (Method::POST, "/api/v1/nodes/{node}/roles/{role}/relocate"),
    ] {
        assert_eq!(scope(&method, route, &node), Scope::Hub, "{route}");
    }
    assert_eq!(
        scope(&Method::GET, "/api/v1/instances/{instance}", &instance),
        Scope::Instance(7)
    );
    assert_eq!(
        scope(
            &Method::POST,
            "/api/v1/instances/{instance}/transfer",
            &instance
        ),
        Scope::Hub
    );
    // A grant to the Instance's node does not run commands in it.
    assert_eq!(
        scope(
            &Method::POST,
            "/api/v1/instances/{instance}/exec",
            &instance
        ),
        Scope::Hub
    );
    assert_eq!(
        scope(&Method::GET, "/api/v1/instances/{instance}", &[]),
        Scope::Hub
    );
    // Listing and creating Conn profiles is fleet administration; a device reaches its own through the extension.
    for method in [Method::GET, Method::POST] {
        assert_eq!(scope(&method, "/api/v1/conn/profiles", &[]), Scope::Hub);
    }
    for (method, route) in [
        (Method::GET, "/api/v1/conn/me"),
        (Method::PUT, "/api/v1/conn/me/profile"),
        (Method::GET, "/api/v1/conn/profiles/{profile}/settings"),
        (Method::PATCH, "/api/v1/conn/profiles/{profile}/settings"),
    ] {
        assert_eq!(scope(&method, route, &[]), Scope::Collection, "{route}");
    }
    // Thread filings act on one Conn environment, never on any grant (`Scope::Collection`).
    let environment = [
        ("environment".into(), "env-1".into()),
        ("thread".into(), "t1".into()),
    ];
    for (method, route) in [
        (
            Method::GET,
            "/api/v1/conn/environments/{environment}/thread-filings",
        ),
        (
            Method::PUT,
            "/api/v1/conn/environments/{environment}/thread-filings/{thread}",
        ),
        (
            Method::DELETE,
            "/api/v1/conn/environments/{environment}/thread-filings/{thread}",
        ),
    ] {
        assert_eq!(
            scope(&method, route, &environment),
            Scope::Conn("env-1".into()),
            "{route}"
        );
        assert_eq!(scope(&method, route, &[]), Scope::Hub, "{route}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn an_instance_is_served_by_its_node(app: Application) {
    operator(&app, "nick", "10.44.0.6", "macos").await;
    db::insert_node("sabre", "10.44.0.10", &[], Utc::now())
        .await
        .unwrap();
    let id = crate::api::tests::instance_on("sabre", "shop", "laravel-app", "active").await;
    let uri = format!("/api/v1/instances/{id}");
    let (status, _) = from(&app, MAC, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    grant(&app, "sabre", "nick").await;
    let (status, body) = from(&app, MAC, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[laravel::test(app = crate::app::testing)]
async fn grants_add_and_remove_idempotently(app: Application) {
    let s = state(&app).await;
    operator(&app, "nick", "10.44.0.6", "macos").await;
    let first = grant(&app, SERVING_NODE, "nick").await;
    assert_eq!(
        first,
        json!({"consumer_node": {"name": "nick"}, "serving_node": {"name": SERVING_NODE}, "already_exists": false})
    );
    assert_eq!(
        grant(&app, SERVING_NODE, "nick").await["already_exists"],
        true
    );
    let (_, shown) = call(&s, Method::GET, "/api/v1/nodes/nick", None).await;
    assert_eq!(
        shown["data"]["access"],
        json!({"can_access": [SERVING_NODE], "accessible_by": []})
    );
    let uri = format!("/api/v1/nodes/{SERVING_NODE}/access/nick");
    let (status, body) = call(&s, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["already_absent"], false);
    assert_eq!(
        body["data"]["self_lockout"], false,
        "the serving host removed it, not nick"
    );
    let (_, body) = call(&s, Method::DELETE, &uri, None).await;
    assert_eq!(body["data"]["already_absent"], true);
    let (status, body) = call(&s, Method::PUT, "/api/v1/nodes/nope/access/nick", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _) = call(&s, Method::DELETE, "/api/v1/nodes/nick/access/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A removed node takes its grants with it.
    grant(&app, SERVING_NODE, "nick").await;
    db::node_removal::delete("nick", true).await.unwrap();
    assert!(!db::access::has_grant("nick", SERVING_NODE).await.unwrap());
}

#[laravel::test(app = crate::app::testing)]
async fn removing_your_own_grant_to_the_hub_node_reports_self_lockout(app: Application) {
    operator(&app, "nick", "10.44.0.6", "macos").await;
    grant(&app, SERVING_NODE, "nick").await;
    let uri = format!("/api/v1/nodes/{SERVING_NODE}/access/nick");
    let (status, body) = from(&app, MAC, Method::DELETE, &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["self_lockout"], true);
    let (status, _) = from(&app, MAC, Method::GET, "/api/v1/hub/status").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// What the recording hook saw, and how it should answer.
#[derive(Default)]
struct Seen {
    removed: Vec<(String, String)>,
    revoked: Vec<(String, String)>,
    revoked_identities: Vec<String>,
    fail_removed: bool,
    fail_revoke: bool,
}

/// Records for the one application it was built with, so tests in one process never share it.
struct Recording(Arc<Mutex<Seen>>);

impl AccessRemovalHook for Recording {
    fn removed<'a>(&'a self, consumer: &'a str, serving: &'a str) -> HookFuture<'a> {
        Box::pin(async move {
            // Inside the transaction the grant is already gone.
            assert!(crate::locks::in_transaction());
            assert!(!db::access::has_grant(consumer, serving).await?);
            let mut seen = self.0.lock().unwrap();
            seen.removed.push((consumer.into(), serving.into()));
            if seen.fail_removed {
                return Err(laravel::Error::msg("hook refused"));
            }
            Ok(())
        })
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        consumer: &'a str,
        change: Revocation<'a>,
    ) -> RevokeFuture<'a> {
        Box::pin(async move {
            assert!(!crate::locks::in_transaction());
            let Revocation::Grant { serving } = change else {
                assert!(
                    state
                        .locks
                        .held(&crate::locks::Locks::node_access_key(consumer))
                );
                self.0
                    .lock()
                    .unwrap()
                    .revoked_identities
                    .push(consumer.into());
                return Ok(());
            };
            for node in [consumer, serving] {
                let key = crate::locks::Key::new(crate::locks::ResourceKind::NodeAccess, node);
                assert!(state.locks.held(&key), "re-grants must wait for the revoke");
            }
            assert!(!db::access::has_grant(consumer, serving).await.unwrap());
            self.0
                .lock()
                .unwrap()
                .revoked
                .push((consumer.into(), serving.into()));
            Ok(())
        })
    }
}

/// Fails every revocation while its application's [`Seen::fail_revoke`] is set.
struct FailingRevoke(Arc<Mutex<Seen>>);

impl AccessRemovalHook for FailingRevoke {
    fn removed<'a>(&'a self, _: &'a str, _: &'a str) -> HookFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        _: &'a AppState,
        node: &'a str,
        change: Revocation<'a>,
    ) -> RevokeFuture<'a> {
        Box::pin(async move {
            if self.0.lock().unwrap().fail_revoke {
                let serving = match change {
                    Revocation::Grant { serving } => serving,
                    _ => node,
                };
                Err(vec![RevokeFailure::new(
                    RevokeTargetKind::Nats,
                    serving,
                    None,
                    RevokeFailureCode::Unreachable,
                )])
            } else {
                Ok(())
            }
        })
    }
}

/// The one failure [`FailingRevoke`] reports, for a revocation of `serving`'s credentials.
fn failing_revoke(serving: &str) -> serde_json::Value {
    json!([RevokeFailure::new(
        RevokeTargetKind::Nats,
        serving,
        None,
        RevokeFailureCode::Unreachable,
    )])
}

/// A Hub with the recording hooks. A test resolves its own `Mutex<Seen>` from it.
fn hooked() -> Application {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let recorder = Arc::clone(&seen);
    crate::app::testing_builder(move |s| {
        s.access_hooks = Arc::new(vec![
            Arc::new(FailingRevoke(Arc::clone(&recorder))),
            Arc::new(Recording(Arc::clone(&recorder))),
        ]);
    })
    .with_services(move |services| {
        services.instance_as(seen);
    })
    .create()
}

/// Two Hubs in one process, as when tests run in parallel: neither sees the other's failure flag or records.
#[tokio::test]
async fn each_hooked_hub_has_its_own_recorder() {
    let (failing, working) = (hooked(), hooked());
    let failing_seen = failing.resolve::<Mutex<Seen>>().await;
    let working_seen = working.resolve::<Mutex<Seen>>().await;
    failing_seen.lock().unwrap().fail_revoke = true;
    for (app, node, expected) in [
        (&failing, "nick", StatusCode::BAD_GATEWAY),
        (&working, "pad", StatusCode::OK),
    ] {
        app.scope(async || {
            let s = state(app).await;
            operator(app, node, "10.44.0.6", "macos").await;
            let (status, body) = call(
                &s,
                Method::PATCH,
                &format!("/api/v1/nodes/{node}"),
                Some(json!({"wireguard_ip": "10.44.0.36"})),
            )
            .await;
            assert_eq!(status, expected, "{body}");
        })
        .await;
    }
    assert_eq!(failing_seen.lock().unwrap().revoked_identities, ["nick"]);
    assert_eq!(working_seen.lock().unwrap().revoked_identities, ["pad"]);
}

#[laravel::test(app = hooked)]
async fn a_removal_runs_its_hooks_in_the_transaction_and_revokes_after(app: Application) {
    let seen = app.resolve::<Mutex<Seen>>().await;
    let s = state(&app).await;
    operator(&app, "nick", "10.44.0.6", "macos").await;
    db::insert_node("sabre", "10.44.0.10", &[], Utc::now())
        .await
        .unwrap();
    grant(&app, "sabre", "nick").await;
    let uri = "/api/v1/nodes/sabre/access/nick";
    let pair = ("nick".to_owned(), "sabre".to_owned());

    // A hook that fails in the transaction rolls the removal back.
    seen.lock().unwrap().fail_removed = true;
    let (status, _) = call(&s, Method::DELETE, uri, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(db::access::has_grant("nick", "sabre").await.unwrap());
    assert!(seen.lock().unwrap().revoked.is_empty());

    // A failed revoke answers 502, and the grant stays deleted.
    {
        let mut seen = seen.lock().unwrap();
        seen.fail_removed = false;
        seen.fail_revoke = true;
    }
    let (status, body) = call(&s, Method::DELETE, uri, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["code"], "node_access.revoke_failed");
    // The grant's two nodes sit next to the hooks' failures; neither replaces the other.
    assert_eq!(
        body["error"]["details"],
        json!({
            "consumer_node": {"name": "nick"},
            "serving_node": {"name": "sabre"},
            "failures": failing_revoke("sabre"),
        })
    );
    assert!(!db::access::has_grant("nick", "sabre").await.unwrap());

    // A repeat that fails again for the already absent grant still names the failed target.
    let (status, body) = call(&s, Method::DELETE, uri, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        body["error"]["details"]["failures"],
        failing_revoke("sabre")
    );

    // Running it again revokes again, though the grant is absent; `removed` does not run for an absent grant.
    seen.lock().unwrap().fail_revoke = false;
    let (status, body) = call(&s, Method::DELETE, uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["already_absent"], true);
    // A failed hook must leave the old identity in place for PATCH, re-enrollment and removal.
    for (method, uri, request) in [
        (
            Method::PATCH,
            "/api/v1/nodes/nick",
            json!({"name": "new-nick", "wireguard_ip": "10.44.0.36"}),
        ),
        (
            Method::POST,
            "/api/v1/nodes",
            json!({"name": "sabre", "host": "ssh.example.org", "wireguard_ip": "10.44.0.37", "ssh_host_fingerprint": crate::api::tests::FP}),
        ),
        (
            Method::DELETE,
            "/api/v1/nodes/nick",
            json!({"offline": true, "force": true}),
        ),
    ] {
        seen.lock().unwrap().fail_revoke = true;
        // Re-enrolling sabre revokes sabre's identity; the rest revoke nick's.
        let revoked = if method == Method::POST {
            "sabre"
        } else {
            "nick"
        };
        let (status, body) = call(&s, method, uri, Some(request)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"]["code"], "node_access.revoke_failed");
        assert_eq!(
            body["error"]["details"],
            json!({"failures": failing_revoke(revoked)}),
            "{body}"
        );
        assert!(db::get_node("new-nick").await.unwrap().is_none());
        assert_eq!(
            db::get_node("nick")
                .await
                .unwrap()
                .unwrap()
                .wireguard_ip
                .as_deref(),
            Some("10.44.0.6")
        );
        assert_ne!(
            db::get_node("sabre")
                .await
                .unwrap()
                .unwrap()
                .wireguard_ip
                .as_deref(),
            Some("10.44.0.37")
        );
    }
    // Another name alone leaves who the node is as it was, so it asks nobody to revoke anything.
    seen.lock().unwrap().fail_revoke = true;
    for (node, name) in [("nick", "new-nick"), ("new-nick", "nick")] {
        let uri = format!("/api/v1/nodes/{node}");
        let (status, body) = call(&s, Method::PATCH, &uri, Some(json!({"name": name}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["name"], name);
    }
    // The failed removal released its claim, so the node takes records again until a repeat claims it.
    assert!(!db::node_removal::claimed("nick").await.unwrap());
    seen.lock().unwrap().fail_revoke = false;
    let (status, body) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/nick",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.removed, vec![pair.clone(), pair.clone()]);
    assert_eq!(seen.revoked, vec![pair.clone(), pair.clone(), pair]);
    assert_eq!(seen.revoked_identities, ["nick", "sabre", "nick", "nick"]);
}

/// Whether the agent of node `beast` refuses the orders of [`terminal_hub`].
static BEAST_REFUSES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const AGENT_SECRET: &str = "synthetic-terminal-secret";

/// A Hub with its real hooks, whose agents answer every order, but `beast` only while it is told to.
fn terminal_hub() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new_with_node(|node, _, _| {
            if node == "beast" && BEAST_REFUSES.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(orbit_proto::ActionError::coded(
                    "terminal.failed",
                    AGENT_SECRET,
                ));
            }
            Ok(json!({"dropped": 1}))
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// A Terminal node that cannot be told fails the revocation. The grant stays deleted, an identity stays as it was, the
/// other hosts are told, and the same request finishes the work once the node answers.
#[laravel::test(app = terminal_hub)]
async fn a_terminal_node_that_cannot_be_told_fails_the_removal_until_a_repeat(app: Application) {
    use crate::api::remote_control_tests::{drops_since, linux_node, terminal_agent_online};
    use std::sync::atomic::Ordering;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    operator(&app, "nick", "10.44.0.6", "macos").await;
    for (name, ip) in [
        ("beast", "10.44.0.2"),
        ("shark", "10.44.0.3"),
        ("new", "10.44.0.4"),
    ] {
        linux_node(name, ip, true).await;
    }
    terminal_agent_online("beast").await;
    terminal_agent_online("shark").await;
    let all = |host: &str, ip: &str| (host.to_owned(), json!({"peer_ip": ip}));
    let terminal = |host: &str| {
        [(
            host.to_owned(),
            json!({"peer_ip": "10.44.0.6", "scope": "terminal"}),
        )]
    };
    let failure = |host: &str, code: RevokeFailureCode| {
        json!(RevokeFailure::new(
            RevokeTargetKind::RemoteControl,
            host,
            None,
            code
        ))
    };
    // Sends a request that must fail for exactly `failures`, and answers what the agents were told.
    let refused = async |method: Method, uri: &str, body: Option<Value>, failures: Vec<Value>| {
        let before = agent.runs().len();
        let (status, reply) = call(&s, method, uri, body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
        assert_eq!(reply["error"]["code"], "node_access.revoke_failed");
        assert_eq!(reply["error"]["details"]["failures"], json!(failures));
        assert!(!reply.to_string().contains(AGENT_SECRET), "{reply}");
        drops_since(agent, before)
    };
    let done = async |method: Method, uri: &str, body: Option<Value>, expected: StatusCode| {
        let before = agent.runs().len();
        let (status, reply) = call(&s, method, uri, body).await;
        assert_eq!(status, expected, "{reply}");
        (reply, drops_since(agent, before))
    };

    // An online node whose agent refuses, one that went offline, and one that never connected.
    for (host, code, told) in [
        ("beast", RevokeFailureCode::Rejected, true),
        ("shark", RevokeFailureCode::Unreachable, false),
        ("new", RevokeFailureCode::Unreachable, false),
    ] {
        grant(&app, host, "nick").await;
        BEAST_REFUSES.store(host == "beast", Ordering::SeqCst);
        if host == "shark" {
            crate::presence::test_go_offline(&s, host, Utc::now()).await;
        }
        let uri = format!("/api/v1/nodes/{host}/access/nick");
        let expected = if told {
            terminal(host).to_vec()
        } else {
            vec![]
        };
        for _ in 0..2 {
            let sent = refused(Method::DELETE, &uri, None, vec![failure(host, code)]).await;
            assert_eq!(sent, expected, "{host}");
            assert!(!db::access::has_grant("nick", host).await.unwrap());
        }
        BEAST_REFUSES.store(false, Ordering::SeqCst);
        terminal_agent_online(host).await;
        let (reply, sent) = done(Method::DELETE, &uri, None, StatusCode::OK).await;
        assert_eq!(reply["data"]["already_absent"], true);
        assert_eq!(sent, terminal(host));
        assert!(!db::access::has_grant("nick", host).await.unwrap());
    }

    let address = async || {
        let nick = db::get_node("nick").await.unwrap();
        nick.expect("nick stays").wireguard_ip.unwrap()
    };
    let gone = || vec![failure("shark", RevokeFailureCode::Unreachable)];
    let uri = "/api/v1/nodes/nick";

    crate::presence::test_go_offline(&s, "shark", Utc::now()).await;
    let moved = Some(json!({"wireguard_ip": "10.44.0.36"}));
    let sent = refused(Method::PATCH, uri, moved.clone(), gone()).await;
    assert_eq!(sent, ["beast", "new"].map(|host| all(host, "10.44.0.6")));
    assert_eq!(address().await, "10.44.0.6");
    terminal_agent_online("shark").await;
    let (_, sent) = done(Method::PATCH, uri, moved, StatusCode::OK).await;
    let hosts = ["beast", "new", "shark"];
    assert_eq!(sent, hosts.map(|host| all(host, "10.44.0.6")));
    assert_eq!(address().await, "10.44.0.36");

    crate::presence::test_go_offline(&s, "shark", Utc::now()).await;
    let forced = Some(json!({"offline": true, "force": true}));
    let sent = refused(Method::DELETE, uri, forced.clone(), gone()).await;
    assert_eq!(sent, ["beast", "new"].map(|host| all(host, "10.44.0.36")));
    assert_eq!(address().await, "10.44.0.36");
    terminal_agent_online("shark").await;
    let (_, sent) = done(Method::DELETE, uri, forced, StatusCode::ACCEPTED).await;
    assert_eq!(sent, hosts.map(|host| all(host, "10.44.0.36")));
}

#[laravel::test(app = crate::app::testing)]
async fn node_list_and_show_distinguish_operator_nodes_from_offline_agents(app: Application) {
    let s = state(&app).await;
    operator(&app, "nick", "10.44.0.6", "macos").await;
    operator(&app, "remote", "10.44.0.9", "linux").await;
    db::insert_node("managed", "10.44.0.10", &[], Utc::now())
        .await
        .unwrap();

    let (status, list) = call(&s, Method::GET, "/api/v1/nodes", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    for (name, health, agent_state) in [
        ("nick", "agentless", "agentless"),
        ("remote", "agentless", "agentless"),
        ("managed", "offline", "not_seen"),
    ] {
        let agent = json!({"state": agent_state, "since": null});
        let listed = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["name"] == name)
            .expect(name);
        assert_eq!(listed["health"], health, "node:list for {name}");
        assert_eq!(listed["agent"], agent, "node:list for {name}");
        assert_eq!(listed["online"], false, "node:list for {name}");

        let (status, show) = call(&s, Method::GET, &format!("/api/v1/nodes/{name}"), None).await;
        assert_eq!(status, StatusCode::OK, "{show}");
        assert_eq!(show["data"]["health"], health, "node:show for {name}");
        assert_eq!(show["data"]["agent"], agent, "node:show for {name}");
        assert_eq!(show["data"]["online"], false, "node:show for {name}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn an_operator_node_is_a_record_only(app: Application) {
    let s = state(&app).await;
    operator(&app, "nick", "10.44.0.6", "macos").await;
    assert!(
        db::tools::list("nick").await.unwrap().is_empty(),
        "no agent Tool"
    );
    let (_, ops) = call(&s, Method::GET, "/api/v1/operations", None).await;
    assert_eq!(ops["data"], json!([]), "no Operation");
    let add = |body: Value| {
        let s = s.clone();
        async move { call(&s, Method::POST, "/api/v1/nodes", Some(body)).await }
    };
    let (status, body) =
        add(json!({"name": "mini", "wireguard_ip": "10.44.0.6", "agent": false})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "node.wireguard_ip_taken");
    let (status, body) =
        add(json!({"name": "nick", "wireguard_ip": "10.44.0.9", "agent": false})).await;
    assert_eq!(body["error"]["code"], "node.exists", "{status}");
    for refused in [
        json!({"name": "a", "agent": false}),
        json!({"name": "a", "wireguard_ip": "nope", "agent": false}),
        json!({"name": "a", "wireguard_ip": "0.0.0.0", "agent": false}),
        json!({"name": "a", "wireguard_ip": "10.44.0.20", "agent": false, "roles": ["app-dev"]}),
        json!({"name": "a", "wireguard_ip": "10.44.0.20", "agent": false, "platform": "windows"}),
        json!({"name": "a", "wireguard_ip": "10.44.0.20", "agent": false, "host": "10.44.0.21"}),
        json!({"name": "a", "host": "10.44.0.20", "ssh_host_fingerprint": crate::api::tests::FP, "platform": "macos"}),
    ] {
        let (status, body) = add(refused.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{refused}: {body}"
        );
    }
    // An agent node may not take an operator node's address either.
    let (status, body) =
        add(json!({"name": "b", "host": "10.44.0.6", "wireguard_ip": "10.44.0.6", "ssh_host_fingerprint": crate::api::tests::FP}))
            .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "node.wireguard_ip_taken");
    // No roles, no converge.
    let (status, _) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/nick/roles",
        Some(json!({"role": "app-dev"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/nick/converge",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::app::testing)]
async fn the_serving_host_must_match_its_record() {
    record_serving().await;
    let new_host = orbit_hub_core::Serving {
        node: "another-host".into(),
        address: Ipv4Addr::new(10, 44, 0, 29).into(),
    };
    access::record_serving(&new_host).await.unwrap();
    access::record_serving(&new_host).await.unwrap();
    let node = db::get_node("another-host").await.unwrap().unwrap();
    assert!(!node.agent);
    assert_eq!(node.wireguard_ip.as_deref(), Some("10.44.0.29"));
    let other = orbit_hub_core::Serving {
        node: "elsewhere".into(),
        address: crate::api::tests::SERVING_IP.into(),
    };
    assert!(
        access::record_serving(&other).await.is_err(),
        "the address is the serving host's"
    );
    let moved = orbit_hub_core::Serving {
        node: SERVING_NODE.into(),
        address: IpAddr::V4(Ipv4Addr::new(10, 44, 0, 253)),
    };
    assert!(
        access::record_serving(&moved).await.is_err(),
        "the node has another address"
    );
    let mapped = orbit_hub_core::Serving {
        node: SERVING_NODE.into(),
        address: IpAddr::V6(Ipv6Addr::LOCALHOST),
    };
    assert!(access::record_serving(&mapped).await.is_err());
}

#[laravel::test(app = crate::app::testing)]
async fn legacy_nodes_can_recover_their_wireguard_identity(app: Application) {
    for (name, previous, address) in [
        ("missing", None, Ipv4Addr::new(10, 44, 0, 27)),
        ("outside", Some("192.168.2.4"), Ipv4Addr::new(10, 44, 0, 28)),
    ] {
        db::insert_node(name, "ssh.example.org", &[], Utc::now())
            .await
            .unwrap();
        db::access::set_address(name, previous).await.unwrap();
        access::record_serving(&orbit_hub_core::Serving {
            node: name.into(),
            address: address.into(),
        })
        .await
        .unwrap();
        let recovered = db::get_node(name).await.unwrap().unwrap();
        assert_eq!(recovered.wireguard_ip, Some(address.to_string()));
        assert_eq!(recovered.host, "ssh.example.org");
    }

    db::access::insert_operator_node("lan", "10.44.0.29", "macos", Utc::now())
        .await
        .unwrap();
    let s = state(&app).await;
    let uri = "/api/v1/nodes/lan";
    operator(&app, "nick", "10.44.0.6", "macos").await;
    grant(&app, "lan", "nick").await;
    let refused = app
        .request(Method::PATCH, uri)
        .with_ip(MAC)
        .json(json!({"wireguard_ip": "10.44.0.30"}))
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let (status, invalid) = call(
        &s,
        Method::PATCH,
        uri,
        Some(json!({"wireguard_ip": "192.168.3.4"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    let (status, updated) = call(
        &s,
        Method::PATCH,
        uri,
        Some(json!({"wireguard_ip": "10.44.0.30"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["wireguard_ip"], "10.44.0.30");
    assert_eq!(updated["data"]["host"], "10.44.0.30");
    let caller = access::wireguard_caller(Ipv4Addr::new(10, 44, 0, 30).into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(caller.node, "lan");
}

#[laravel::test(app = crate::app::testing)]
async fn mcp_identifies_its_caller_the_same_way(app: Application) {
    let rpc = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    record_serving().await;
    let res = app
        .request(Method::POST, "/mcp")
        .with_ip(Ipv4Addr::new(10, 44, 0, 99))
        .json(rpc.clone())
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(res.text().contains("peer.identity_unknown"));
    operator(&app, "nick", "10.44.0.6", "macos").await;
    let res = app
        .request(Method::POST, "/mcp")
        .with_ip(MAC)
        .json(rpc.clone())
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(res.text().contains("node_access.required"));
    grant(&app, SERVING_NODE, "nick").await;
    let res = app
        .request(Method::POST, "/mcp")
        .with_ip(MAC)
        .json(rpc)
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    assert!(
        body["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("peer.identity_unknown")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn an_activity_names_the_calling_node(app: Application) {
    operator(&app, "nick", "10.44.0.6", "macos").await;
    grant(&app, SERVING_NODE, "nick").await;
    let caller: Option<String> = db::sql(
        "SELECT caller_node FROM activities WHERE path = '/api/v1/nodes/hub-host/access/nick' ORDER BY id DESC LIMIT 1",
    )
    .unwrap()
    .scalar::<Option<String>>()
    .await
    .unwrap()
    .flatten();
    assert_eq!(caller.as_deref(), Some(SERVING_NODE));
}

#[laravel::test(app = crate::app::testing)]
async fn a_rebound_dns_name_cannot_use_the_peer_identity(app: Application) {
    let s = state(&app).await;
    let app = &s.app;
    // The browser treats the rebound name as the page's own origin, so a read carries no Origin.
    for host in ["attacker.example:8080", "gateway.orbit.attacker.example"] {
        let response = app
            .get("/api/v1/nodes")
            .header("host", host)
            .header("sec-fetch-site", "same-origin")
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host}");
        assert!(
            response.text().contains("peer.origin_forbidden"),
            "{host}: {}",
            response.text()
        );
    }
    let node = json!({"name": "rebound", "agent": false, "wireguard_ip": "10.44.0.36"});
    let response = app
        .post("/api/v1/nodes")
        .header("host", "attacker.example:8080")
        .header("origin", "http://attacker.example:8080")
        .header("sec-fetch-site", "same-origin")
        .json(node)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(db::get_node("rebound").await.unwrap().is_none());
    let response = app
        .get("/api/v1/nodes")
        .header("host", "gateway.orbit")
        .header("sec-fetch-site", "same-origin")
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
}

#[laravel::test(app = crate::app::testing)]
async fn cross_origin_browser_requests_cannot_use_the_peer_identity(app: Application) {
    let s = state(&app).await;
    let app = &s.app;
    let path = "/api/v1/nodes";
    let node = json!({"name": "browser", "agent": false, "wireguard_ip": "10.44.0.35"});
    for (origin, fetch_site) in [
        ("https://different.example", "cross-site"),
        ("https://different.example", "same-origin"),
        ("null", "same-origin"),
        ("https://127.0.0.1:8080", "same-origin"),
        ("http://127.0.0.1:8080", "same-site"),
    ] {
        let response = app
            .post(path)
            .header("origin", origin)
            .header("x-forwarded-host", "different.example")
            .header("x-forwarded-proto", "https")
            .header("sec-fetch-site", fetch_site)
            .json(node.clone())
            .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{}",
            response.text()
        );
        assert!(
            response.text().contains("peer.origin_forbidden"),
            "{}",
            response.text()
        );
    }
    assert!(db::get_node("browser").await.unwrap().is_none());
    let response = app
        .post(path)
        .header("origin", "http://127.0.0.1:8080")
        .header("sec-fetch-site", "same-origin")
        .json(node)
        .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn serving_host_identity_cannot_be_removed_or_renamed(app: Application) {
    let s = state(&app).await;
    let path = format!("/api/v1/nodes/{SERVING_NODE}");
    for (method, body) in [
        (Method::PATCH, json!({"name": "renamed"})),
        (Method::DELETE, json!({"offline": true, "force": true})),
    ] {
        let (status, body) = call(&s, method, &path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.serving_host");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn agent_enrollment_uses_the_explicit_wireguard_address(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "dev",
            "host": "ssh.example.org",
            "wireguard_ip": "::ffff:10.44.0.36",
            "ssh_host_fingerprint": crate::api::tests::FP,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    let (status, node) = call(&s, Method::GET, "/api/v1/nodes/dev", None).await;
    assert_eq!(status, StatusCode::OK, "{node}");
    assert_eq!(node["data"]["host"], "ssh.example.org");
    assert_eq!(node["data"]["wireguard_ip"], "10.44.0.36");
    let (status, body) = from(&app, [10, 44, 0, 36], Method::GET, "/api/v1/nodes").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "node_access.required");
    grant(&app, SERVING_NODE, "dev").await;
    let (status, body) = from(&app, [10, 44, 0, 36], Method::GET, "/api/v1/nodes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[laravel::test(app = crate::app::testing)]
async fn only_hub_authority_renames_a_node_or_changes_its_platform(app: Application) {
    let s = state(&app).await;
    operator(&app, "nick", "10.44.0.6", "macos").await;
    operator(&app, "pad", "10.44.0.17", "linux").await;
    // nick reaches pad, and itself, but not the Hub.
    grant(&app, "pad", "nick").await;
    for (uri, body) in [
        ("/api/v1/nodes/pad", json!({"platform": "macos"})),
        ("/api/v1/nodes/pad", json!({"name": "pad-2"})),
        ("/api/v1/nodes/nick", json!({"name": "nick-2"})),
        ("/api/v1/nodes/nick", json!({"platform": "linux"})),
    ] {
        let response = app
            .request(Method::PATCH, uri)
            .with_ip(IpAddr::V4(MAC))
            .json(body.clone())
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri} {body}");
        assert_eq!(response.json()["error"]["code"], "node_access.required");
    }
    let pad = db::get_node("pad").await.unwrap().unwrap();
    assert_eq!(pad.platform, "linux");
    assert!(db::get_node("pad-2").await.unwrap().is_none());
    // Sending the stored value is no change, so a grant is enough.
    let response = app
        .request(Method::PATCH, "/api/v1/nodes/pad")
        .with_ip(IpAddr::V4(MAC))
        .json(json!({"platform": "linux", "name": "pad"}))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    // Hub authority still changes both.
    let (status, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/pad",
        Some(json!({"platform": "macos"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["platform"], "macos");
}

#[laravel::test(app = hooked)]
async fn rotating_a_wireguard_key_revokes_the_node_identity(app: Application) {
    let seen = app.resolve::<Mutex<Seen>>().await;
    let s = state(&app).await;
    operator(&app, "nick", "10.44.0.6", "macos").await;
    let key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    // A failed revocation keeps the old key.
    seen.lock().unwrap().fail_revoke = true;
    let body = json!({"wireguard_public_key": key});
    let (status, refused) = call(&s, Method::PATCH, "/api/v1/nodes/nick", Some(body.clone())).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(refused["error"]["code"], "node_access.revoke_failed");
    assert_eq!(
        refused["error"]["details"],
        json!({"failures": failing_revoke("nick")})
    );
    assert_ne!(
        db::get_node("nick")
            .await
            .unwrap()
            .unwrap()
            .wireguard_public_key
            .as_deref(),
        Some(key)
    );

    seen.lock().unwrap().fail_revoke = false;
    let (status, body) = call(&s, Method::PATCH, "/api/v1/nodes/nick", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        db::get_node("nick")
            .await
            .unwrap()
            .unwrap()
            .wireguard_public_key
            .as_deref(),
        Some(key)
    );
    // The same key again is no change and revokes nothing more.
    let (status, _) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/nick",
        Some(json!({"wireguard_public_key": key})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.revoked_identities, ["nick", "nick"]);
}

#[laravel::test(app = crate::app::testing)]
async fn a_firewall_preview_needs_a_grant_to_its_node(app: Application) {
    let now = Utc::now();
    for (node, address) in [("sabre", "10.0.0.7"), ("shark", "10.0.0.8")] {
        db::insert_node(node, address, &[], now).await.unwrap();
    }
    operator(&app, "nick", &MAC.to_string(), "macos").await;
    grant(&app, "sabre", "nick").await;
    let read = async |from_ip: Ipv4Addr, node: &str| {
        let path = format!("/api/v1/nodes/{node}/firewall-access");
        from(&app, from_ip, Method::GET, &path).await
    };
    for (node, serving) in [("shark", "shark"), ("nope", SERVING_NODE)] {
        let (status, body) = read(MAC, node).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{node}: {body}");
        assert_eq!(body["error"]["code"], "node_access.required");
        assert_eq!(body["error"]["details"]["serving_node"]["name"], serving);
    }
    let (status, body) = read(Ipv4Addr::new(10, 44, 0, 99), "sabre").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.identity_unknown");
    let (status, body) = read(MAC, "sabre").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["closed_flows"]["error_code"], "node.offline");
}

#[laravel::test(app = crate::app::testing)]
async fn a_firewall_audit_needs_a_grant_to_its_node(app: Application) {
    let now = Utc::now();
    for (node, address) in [("sabre", "10.0.0.7"), ("shark", "10.0.0.8")] {
        db::insert_node(node, address, &[], now).await.unwrap();
    }
    operator(&app, "nick", &MAC.to_string(), "macos").await;
    grant(&app, "sabre", "nick").await;
    let read = async |node: &str| {
        let path = format!("/api/v1/nodes/{node}/firewall-audit");
        from(&app, MAC, Method::GET, &path).await
    };
    // Only a caller with access to the Hub learns that a node does not exist.
    for (node, serving) in [("shark", "shark"), ("nope", SERVING_NODE)] {
        let (status, body) = read(node).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{node}: {body}");
        assert_eq!(body["error"]["code"], "node_access.required");
        assert_eq!(body["error"]["details"]["serving_node"]["name"], serving);
    }
    let (status, body) = from(
        &app,
        Ipv4Addr::new(10, 44, 0, 99),
        Method::GET,
        "/api/v1/nodes/sabre/firewall-audit",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.identity_unknown");

    // The grant is enough. This node never checked in, so there is nothing to read.
    let (status, body) = read("sabre").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "unverifiable", "{body}");
    assert_eq!(body["data"]["error_code"], "node.offline");
    assert_eq!(body["data"].get("audit"), Some(&Value::Null));
}
