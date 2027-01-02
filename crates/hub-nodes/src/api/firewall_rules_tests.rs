//! Firewall-rule handler tests using offline nodes and simulated agent receipts.

use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{action, rpc};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, firewall as fdb};
use crate::firewall::fake::{self, Node, announce};
use crate::operations;

async fn node(name: &str, roles: &[&str]) {
    let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, "10.0.0.5", &roles, Utc::now())
        .await
        .unwrap();
    for r in &roles {
        db::set_role(name, r, "active", Utc::now()).await.unwrap();
    }
}

async fn create(state: &TestState, node: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::POST,
        &format!("/api/v1/nodes/{node}/firewall-rules"),
        Some(body),
    )
    .await
}

async fn list(state: &TestState, query: &str) -> (StatusCode, Value) {
    call(
        state,
        Method::GET,
        &format!("/api/v1/firewall-rules{query}"),
        None,
    )
    .await
}

#[laravel::test(app = crate::app::testing)]
async fn create_sends_the_rule_in_canonical_form_and_records_it(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    let (status, body) = create(
        &state,
        "n1",
        json!({"action": "allow", "port": "08080:08080", "source": "192.0.2.99/24", "label": " office "}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "firewall.allow");
    let input = &body["data"]["input"];
    assert_eq!(input["port"], "8080");
    assert_eq!(input["source"], "192.0.2.0/24");
    assert_eq!(input["protocol"], "any");
    assert_eq!(input["label"], "office");
    let id = input["rule_id"].as_i64().unwrap();

    // The node never connected: the rule fails with the Operation's code.
    let op = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed");
    assert!(
        op["error"].as_str().unwrap().starts_with("node.offline: "),
        "{op}"
    );
    let rule = fdb::get("n1", id).await.unwrap().unwrap();
    assert_eq!(rule.status, "failed");
    assert_eq!(rule.error_code.as_deref(), Some("node.offline"));
    assert_eq!(rule.drift, "unverifiable");
    assert_eq!(rule.label.as_deref(), Some("office"));
}

fn firewall_agent() -> Application {
    crate::app::testing_with(|state| {
        state.firewall_ports = configured_ports();
        let holds = std::sync::Mutex::new(None::<orbit_proto::firewall::Snapshot>);
        let agent = crate::bus::fake::Agent::new(move |kind, params| match kind {
            action::FIREWALL_APPLY => {
                let take = || {
                    let sent = serde_json::from_value(params["snapshot"].clone()).unwrap();
                    *holds.lock().unwrap() = Some(sent);
                    json!({"changed": true, "table": "orbit_firewall", "rules": 1})
                };
                let rules = params["snapshot"]["rules"].as_array().unwrap();
                match rules.iter().find(|rule| rule["id"] == params["adds"]) {
                    Some(rule) if rule["action"] == "allow" => match rule["port"].as_str() {
                        Some("443") if rule["protocol"] == "tcp" => Ok(json!({"protected": true})),
                        Some("5432") => Ok(take()),
                        _ => Err(orbit_proto::ActionError::coded(
                            "firewall.allow_unavailable",
                            "the external firewall controls inbound access",
                        )),
                    },
                    _ => Ok(take()),
                }
            }
            rpc::kind::FIREWALL_LIST => Ok(
                json!({"table": "orbit_firewall", "present": true, "in_sync": true,
                    "rules": holds.lock().unwrap().as_ref().map(|held| held.rules.clone()).unwrap_or_default(),
                    "applied": holds.lock().unwrap().as_ref().map(|held| held.applied()), "live": [
                    {"direction": "in", "destination": "any", "source_port": "any", "action": "deny", "protocol": "tcp", "port": "9001", "source": "any", "comment": "orbit:rule-1"},
                    {"direction": "in", "destination": "any", "source_port": "any", "action": "deny", "protocol": "tcp", "port": "9012", "source": "any", "comment": "orbit:rule-2"},
                    {"direction": "in", "destination": "any", "source_port": "any", "action": "deny", "protocol": "udp", "port": "9004", "source": "any", "comment": "operator-rule"}
                ]}),
            ),
            _ => panic!("unexpected action {kind}"),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

async fn online_firewall_node(state: &TestState, name: &str) {
    node(name, &[]).await;
    let seal = state.bus.agent().unwrap().seal_key(name);
    db::record_seal_key(name, &seal).await.unwrap();
    crate::presence::test_seen(name, "0.1.0", Utc::now())
        .await
        .unwrap();
    announce(state, name);
}

#[laravel::test(app = firewall_agent)]
async fn a_shared_host_allow_refusal_is_stored_on_the_operation_and_rule(app: Application) {
    let state = state(&app).await;
    online_firewall_node(&state, "shared").await;
    let (status, res) = create(&state, "shared", json!({"action": "allow", "port": "9001"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let result = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(result["status"], "failed");
    let code = result["error_code"].as_str().unwrap();
    assert_eq!(code, "firewall_rule.allow_unavailable");
    assert!(result["error"].as_str().unwrap().starts_with(code));

    let (_, res) = list(&state, "?node=shared").await;
    let rule = &res["data"][0]["rules"][0];
    assert_eq!(rule["status"], "failed");
    assert_eq!(rule["error_code"], code);
    assert_eq!(rule["drift"], "unverifiable");
}

#[laravel::test(app = firewall_agent)]
async fn live_firewall_reads_require_a_grant_to_the_requested_node(app: Application) {
    let state = state(&app).await;
    node("sabre", &[]).await;
    online_firewall_node(&state, "shark").await;
    let ip = std::net::Ipv4Addr::new(10, 44, 0, 6);
    let now = Utc::now();
    db::access::insert_operator_node("nick", &ip.to_string(), "macos", now)
        .await
        .unwrap();
    db::access::add_grant("nick", "sabre", now).await.unwrap();
    let agent = state.bus.agent().unwrap();
    let request = || {
        app.get("/api/v1/firewall-rules?node=shark&live=true")
            .with_ip(ip)
    };
    let refused = request().await;
    let body: Value = serde_json::from_str(&refused.text()).unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "node_access.required");
    assert_eq!(body["error"]["details"]["serving_node"]["name"], "shark");
    assert!(agent.runs().is_empty());

    db::access::add_grant("nick", "shark", now).await.unwrap();
    let allowed = request().await;
    assert_eq!(allowed.status(), StatusCode::OK, "{}", allowed.text());
    let body: Value = serde_json::from_str(&allowed.text()).unwrap();
    assert_eq!(body["data"][0]["live"]["status"], "present");
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.runs()[0].kind, rpc::kind::FIREWALL_LIST);
}

#[laravel::test(app = firewall_agent)]
async fn live_drift_is_stored_and_survives_an_unverifiable_read(app: Application) {
    let state = state(&app).await;
    online_firewall_node(&state, "n1").await;
    for (port, drift) in [
        ("9001", "in_sync"),
        ("9002", "changed_on_node"),
        ("9003", "missing_on_node"),
    ] {
        let (status, res) = create(
            &state,
            "n1",
            json!({
                "action": "deny", "port": port, "protocol": "tcp",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["drift"], drift, "{done}");
    }
    let (status, res) = list(&state, "?node=n1&live=true").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let runs = state.bus.agent().unwrap().runs();
    let reads: Vec<_> = runs
        .iter()
        .filter(|run| run.kind == rpc::kind::FIREWALL_LIST)
        .collect();
    assert_eq!(
        reads.len(),
        7,
        "one read before each new number, one after each mutation and one live list"
    );
    assert!(reads.iter().all(|run| run.order.starts_with("rpc-")));
    let live = &res["data"][0];
    assert_eq!(live["live"]["unmatched"][0]["drift"], "unmanaged_on_node");
    assert_eq!(live["live"]["unmatched"][0]["comment"], "operator-rule");
    let stored = &live["rules"];

    let (status, removed) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n1/firewall-rules/3",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{removed}");
    let done = finished(&state, removed["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["outcome"], "removed");
    let (status, after) = list(&state, "?node=n1").await;
    assert_eq!(status, StatusCode::OK, "{after}");
    let remaining = &after["data"][0]["rules"];
    assert_eq!(remaining.as_array().unwrap().len(), 2);
    for (i, rule) in remaining.as_array().unwrap().iter().enumerate() {
        assert_eq!(rule["drift"], stored[i]["drift"]);
        assert!(rule["drift_at"].is_string());
    }
    state.presence.forget("n1");
    let (_, offline) = list(&state, "?node=n1&live=true").await;
    assert_eq!(offline["data"][0]["live"]["status"], "unverifiable");
    assert_eq!(offline["data"][0]["live"]["possibly_outdated"], true);
    assert_eq!(&offline["data"][0]["rules"], remaining);
}

#[laravel::test(app = crate::app::testing)]
async fn create_validates_every_field(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    for body in [
        json!({"port": "443"}),
        json!({"action": "block", "port": "443"}),
        json!({"action": "allow"}),
        json!({"action": "allow", "port": "70000"}),
        json!({"action": "allow", "port": "10:9"}),
        json!({"action": "allow", "port": "443", "protocol": "icmp"}),
        json!({"action": "allow", "port": "443", "source": "10.0.0.1/"}),
        json!({"action": "allow", "port": "443", "label": "x".repeat(256)}),
        json!({"action": "allow", "port": "443", "label": 9}),
        json!({"action": "allow", "port": "443", "comment": "x"}),
    ] {
        let (status, res) = create(&state, "n1", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed");
    }
    let (status, res) = create(&state, "nope", json!({"action": "allow", "port": "1"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    assert!(fdb::list(None).await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn a_deny_never_covers_a_protected_port(app: Application) {
    let state = state(&app).await;
    node("gw", &["hub"]).await;
    node("n1", &[]).await;
    for (node, port) in [
        ("gw", "22"),
        ("gw", "20:30"),
        ("gw", "51820"),
        ("gw", "51819:51821"),
        ("gw", "4222"),
    ] {
        let (status, res) = create(&state, node, json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{port}: {res}");
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    assert!(fdb::list(None).await.unwrap().is_empty());
    // The SSH port from node:add and the Caddy HTTP/HTTPS ports stored in nodes.settings.
    let now = Utc::now();
    db::insert_node_with_settings(
        "web",
        "10.0.0.10",
        &["app-dev".into()],
        &orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8443),
            ..Default::default()
        },
        None,
        now,
    )
    .await
    .unwrap();
    db::set_role("web", "app-dev", "active", now).await.unwrap();
    operations::record(
        "web",
        "node.add",
        json!({"ssh_port": 2222, "http_port": 8480, "https_port": 8443}),
    )
    .await
    .unwrap();
    for port in ["2222", "8443", "8480"] {
        let (status, res) = create(&state, "web", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{port}: {res}");
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    // NATS is the Hub node's port only.
    let (status, res) = create(&state, "n1", json!({"action": "deny", "port": "4222"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
}

fn configured_ports() -> crate::firewall::HubPorts {
    crate::firewall::HubPorts::from_config(
        "[::1]:8452",
        "nats://[::1]:4252",
        "tls://nats.example:4253",
        Some("wss://nats.example"),
        51821,
    )
    .unwrap()
}

fn configured_hub() -> Application {
    crate::app::testing_with(|state| state.firewall_ports = configured_ports())
}

#[laravel::test(app = configured_hub)]
async fn configured_service_ports_are_managed_and_block_denies(app: Application) {
    let state = state(&app).await;
    node("gw", &["hub"]).await;
    node("broker", &["nats"]).await;
    node("ingress", &["ingress"]).await;
    node("vpn", &["vpn", "dns"]).await;
    node("reverb", &["websocket"]).await;
    node("dev", &["app-dev"]).await;
    node("mail", &["mail-dev"]).await;
    let (status, res) = call(
        &state,
        Method::PATCH,
        "/api/v1/nodes/ingress",
        Some(json!({"settings": {"caddy_http_port": 8081, "caddy_https_port": 8444}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    type ManagedPort = (&'static str, &'static str, &'static str);
    let expected: &[(&str, &[ManagedPort])] = &[
        (
            "gw",
            &[
                ("hub-api", "8452", "tcp"),
                ("bulk-hub", "4461", "tcp"),
                ("bulk", "4460", "tcp"),
                ("nats", "4252", "tcp"),
                ("nats-agent", "4253", "tcp"),
                ("nats-ws", "443", "tcp"),
            ],
        ),
        (
            "broker",
            &[
                ("nats", "4252", "tcp"),
                ("nats-agent", "4253", "tcp"),
                ("nats-ws", "443", "tcp"),
            ],
        ),
        (
            "ingress",
            &[
                ("http", "80", "tcp"),
                ("https", "443", "tcp"),
                ("http", "8081", "tcp"),
                ("https", "8444", "tcp"),
            ],
        ),
        (
            "vpn",
            &[
                ("wireguard-hub", "51821", "udp"),
                ("private-dns", "53", "any"),
            ],
        ),
        ("reverb", &[("reverb", "8443", "tcp")]),
        (
            "mail",
            &[
                ("http", "80", "tcp"),
                ("https", "443", "tcp"),
                ("mailpit-smtp", "1025", "tcp"),
                ("mailpit-ui", "8026", "tcp"),
            ],
        ),
    ];
    for (node, ports) in expected {
        let (status, res) = list(&state, &format!("?node={node}&managed=true")).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let entries = res["data"][0]["managed"].as_array().unwrap();
        for (name, port, protocol) in *ports {
            assert!(
                entries.iter().any(|entry| {
                    entry["name"] == *name
                        && entry["port"] == *port
                        && entry["protocol"] == *protocol
                }),
                "{node}: missing {name} {port} in {entries:?}"
            );
            let (status, res) = create(
                &state,
                node,
                json!({
                    "action": "deny", "port": port, "protocol": "udp", "source": "192.0.2.1",
                }),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{node}:{port} {res}"
            );
            assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
        }
    }
    for (node, port) in [("gw", "4251:4254"), ("gw", "8451:8453"), ("dev", "51821")] {
        let (status, res) = create(&state, node, json!({"action": "deny", "port": port})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{node}:{port} {res}"
        );
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    assert!(fdb::list(None).await.unwrap().is_empty());
    assert_eq!(crate::api::tests::operation_count().await, 0);

    for (node, port) in [
        ("gw", "4222"),
        ("gw", "8080"),
        // The broker node never protects the Hub API or application HTTP.
        ("broker", "8452"),
        ("broker", "80"),
        ("dev", "4252"),
        ("dev", "1025"),
    ] {
        let (status, res) = create(&state, node, json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{node}:{port} {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }
}

#[laravel::test(app = crate::app::testing)]
async fn protected_caddy_ports_follow_updated_and_cleared_node_settings(app: Application) {
    let state = state(&app).await;
    let initial = orbit_proto::RoleSettings {
        caddy_http_port: Some(8480),
        caddy_https_port: Some(8443),
        ..Default::default()
    };
    let now = Utc::now();
    db::insert_node_with_settings(
        "web-fw",
        "10.0.0.50",
        &["app-dev".into()],
        &initial,
        None,
        now,
    )
    .await
    .unwrap();
    db::set_role("web-fw", "app-dev", "active", now)
        .await
        .unwrap();
    let mut enrollment = operations::record(
        "web-fw",
        "node.add",
        json!({"ssh_port": 2222, "http_port": 8480, "https_port": 8443}),
    )
    .await
    .unwrap();
    enrollment.status = db::Status::Succeeded;
    enrollment.finished_at = Some(now);
    db::finish_operation(&enrollment).await.unwrap();

    // Update Caddy ports via node:update; protected ports must immediately switch to 8888/8844.
    let (status, res) = call(
        &state,
        Method::PATCH,
        "/api/v1/nodes/web-fw",
        Some(json!({"settings": {"caddy_http_port": 8888, "caddy_https_port": 8844}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for port in ["2222", "8888", "8844"] {
        let (status, res) = create(&state, "web-fw", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{port}: {res}");
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    // The old node:add ports (8480, 8443) are no longer protected and may be denied.
    for port in ["8480", "8443"] {
        let (status, res) = create(&state, "web-fw", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{port}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }

    // Clear Caddy ports back to defaults (80/443); protected ports must switch to 80/443 and NOT
    // fall back to node:add's 8480/8443.
    let (status, res) = call(
        &state,
        Method::PATCH,
        "/api/v1/nodes/web-fw",
        Some(json!({"settings": {"caddy_http_port": null, "caddy_https_port": null}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for port in ["2222", "80", "443"] {
        let (status, res) = create(&state, "web-fw", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{port}: {res}");
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    for port in ["8888", "8844"] {
        let (status, res) = create(&state, "web-fw", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{port}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }
}

#[laravel::test(app = firewall_agent)]
async fn an_allow_inside_orbits_own_access_records_no_rule(app: Application) {
    let state = state(&app).await;
    online_firewall_node(&state, "web").await;
    let now = Utc::now();
    for role in ["app-dev", "hub", "database", "vpn", "nats"] {
        db::set_role("web", role, "active", now).await.unwrap();
    }
    let _server = db::databases::upsert_server("pg", "pgsql", "web", "18", 5432, now)
        .await
        .unwrap();

    let (status, res) = create(
        &state,
        "web",
        json!({"action": "allow", "port": "443", "protocol": "tcp", "source": "10.0.0.0/8"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded");
    assert_eq!(
        done["result"],
        json!({"rule_id": null, "outcome": "rule_exists", "protected": true})
    );
    assert!(fdb::list(None).await.unwrap().is_empty());

    for (port, protocol, outcome) in [
        ("5432", "tcp", "succeeded"),
        ("80", "udp", "failed"),
        ("53", "udp", "failed"),
        ("8452", "tcp", "failed"),
        ("22", "tcp", "failed"),
    ] {
        let (status, res) = create(
            &state,
            "web",
            json!({
                "action": "allow", "port": port, "protocol": protocol, "source": "203.0.113.10"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], outcome, "{done}");
    }
    let runs = state.bus.agent().unwrap().runs();
    let orders: Vec<_> = runs
        .iter()
        .filter(|run| run.kind == action::FIREWALL_APPLY && !run.params["adds"].is_null())
        .collect();
    assert_eq!(orders.len(), 6);
    for order in orders {
        assert!(order.params.get("ports").is_none());
        assert!(order.params.get("transport_ports").is_none());
    }

    // A range past SSH is an ordinary allow: no skip and no refusal (proof case range-beyond-protected-port).
    let (status, res) = create(&state, "web", json!({"action": "allow", "port": "20:30"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["status"], "running");
    assert!(res["data"]["input"]["rule_id"].is_i64());
    finished(&state, res["data"]["id"].as_str().unwrap()).await;

    // Protected access does not get past another firewall change on the node (busy-protected-port).
    operations::record("web", "firewall.allow", json!({"rule_id": 99}))
        .await
        .unwrap();
    let (status, res) = create(&state, "web", json!({"action": "allow", "port": "22"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
}

#[laravel::test(app = crate::app::testing)]
async fn one_rule_per_identity_and_one_change_per_node(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    let (_, first) = create(
        &state,
        "n1",
        json!({"action": "allow", "port": "5432", "protocol": "tcp"}),
    )
    .await;
    let id = first["data"]["input"]["rule_id"].as_i64().unwrap();
    finished(&state, first["data"]["id"].as_str().unwrap()).await;

    let (status, res) = create(
        &state,
        "n1",
        json!({"action": "deny", "port": "5432", "protocol": "tcp"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "firewall_rule.conflict");
    let (status, res) = create(&state, "n1", json!({"action": "allow", "port": "5432"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "firewall_rule.overlap");
    // The other creation order and the other action overlap too (protocol-overlap).
    let (_, res) = create(&state, "n1", json!({"action": "deny", "port": "6000"})).await;
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
    let (status, res) = create(
        &state,
        "n1",
        json!({"action": "deny", "port": "6000", "protocol": "udp"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "firewall_rule.overlap");
    // A refusal records no rule and no Operation.
    let ops = db::list_operations(
        &db::OperationFilter {
            node: Some("n1"),
            kind: None,
            status: None,
            before: None,
        },
        50,
    )
    .await
    .unwrap()
    .len();
    let (status, _) = create(
        &state,
        "n1",
        json!({"action": "deny", "port": "5432", "protocol": "tcp"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(fdb::list(Some("n1")).await.unwrap().len(), 2);
    assert_eq!(
        db::list_operations(
            &db::OperationFilter {
                node: Some("n1"),
                kind: None,
                status: None,
                before: None
            },
            50
        )
        .await
        .unwrap()
        .len(),
        ops
    );

    // The same identity and action reuses the rule; a new label replaces the old one.
    let (status, res) = create(
        &state,
        "n1",
        json!({"action": "allow", "port": "5432", "protocol": "tcp", "label": "db"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["rule_id"], id);
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(fdb::list(Some("n1")).await.unwrap().len(), 2);

    // While a firewall Operation runs on the node, another change waits.
    operations::record("n1", "firewall.deny", json!({"rule_id": 99}))
        .await
        .unwrap();
    let (status, res) = create(&state, "n1", json!({"action": "deny", "port": "8443"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
    let (status, res) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/nodes/n1/firewall-rules/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(
        fdb::get("n1", id).await.unwrap().unwrap().status,
        "failed",
        "a refused destroy leaves the rule as it was"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn destroy_names_one_rule_of_the_node(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    node("n2", &[]).await;
    let (_, res) = create(&state, "n2", json!({"action": "deny", "port": "8443"})).await;
    let other = res["data"]["input"]["rule_id"].as_i64().unwrap();
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
    for id in [other.to_string(), "0".into(), "abc".into(), "999".into()] {
        let (status, res) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/nodes/n1/firewall-rules/{id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {res}");
        assert_eq!(res["error"]["code"], "firewall_rule.not_found");
    }
    let (status, res) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/nodes/n2/firewall-rules/{other}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "firewall.remove");
    assert_eq!(res["data"]["input"]["port"], "8443");
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed");
    // The removal failed, so the record stays, failed with its code.
    let rule = fdb::get("n2", other).await.unwrap().unwrap();
    assert_eq!(rule.status, "failed");
    assert_eq!(rule.error_code.as_deref(), Some("node.offline"));
}

#[laravel::test(app = crate::app::testing)]
async fn firewall_rules_need_a_linux_node(app: Application) {
    let state = state(&app).await;
    node("mac", &[]).await;
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let (status, res) = create(&state, "mac", json!({"action": "allow", "port": "22"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "firewall_rule.platform_unsupported");
}

#[laravel::test(app = crate::app::testing)]
async fn list_groups_rules_by_node_in_table_order_with_their_drift(app: Application) {
    let state = state(&app).await;
    node("a", &["hub"]).await;
    node("b", &[]).await;
    for body in [
        json!({"action": "deny", "port": "5432", "protocol": "tcp"}),
        json!({"action": "allow", "port": "5432", "protocol": "tcp", "source": "10.0.0.0/8"}),
    ] {
        let (_, res) = create(&state, "a", body).await;
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }
    let (status, res) = list(&state, "").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let nodes: Vec<&str> = res["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node"].as_str().unwrap())
        .collect();
    assert_eq!(nodes, ["a", "b", crate::api::tests::SERVING_NODE]);
    let rules = &res["data"][0]["rules"];
    // The narrower source is checked first.
    assert_eq!(rules[0]["source"], "10.0.0.0/8");
    assert_eq!(rules[1]["source"], "any");
    assert_eq!(rules[0]["drift"], "unverifiable");
    assert_eq!(res["data"][1]["rules"], json!([]));
    assert_eq!(res["data"][2]["rules"], json!([]));
    assert!(res["data"][0].get("managed").is_none());

    for flag in ["managed", "live"] {
        let (status, res) = list(&state, &format!("?{flag}=true")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{res}");
        assert!(res["error"]["details"][flag].is_array(), "{res}");
    }
    let (status, res) = list(&state, "?node=a&managed=true&live=true").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let managed: Vec<&str> = res["data"][0]["managed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        managed,
        [
            "ssh",
            "wireguard",
            "bulk",
            "http",
            "https",
            "nats",
            "hub-api",
            "bulk-hub"
        ]
    );
    assert_eq!(res["data"][0]["agent"]["state"], "not_seen");
    assert_eq!(res["data"][0]["live"]["possibly_outdated"], true);
    assert_eq!(res["data"][0]["live"]["error_code"], "node.offline");
    let (status, _) = list(&state, "?node=zz").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn hub_serving_host_and_local_wireguard_port_refuse_denies(app: Application) {
    use std::collections::BTreeMap;
    use std::num::NonZeroU16;

    let state = state(&app).await;
    node("gw", &["hub"]).await;
    node("plain", &[]).await;

    // Both a node with the `hub` role and the serving host (even with no roles) protect HTTP/HTTPS.
    for target in ["gw", crate::api::tests::SERVING_NODE] {
        let (status, res) = list(&state, &format!("?node={target}&managed=true")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {res}");
        let entries = res["data"][0]["managed"].as_array().unwrap();
        for (name, port) in [("http", "80"), ("https", "443"), ("hub-api", "8080")] {
            assert!(
                entries
                    .iter()
                    .any(|e| e["name"] == name && e["port"] == port && e["protocol"] == "tcp"),
                "{target}: missing {name} {port} in {entries:?}"
            );
        }
        for body in [
            json!({"action": "deny", "port": "443", "protocol": "tcp", "source": "any"}),
            json!({"action": "deny", "port": "80", "protocol": "tcp", "source": "any"}),
            json!({"action": "deny", "port": "443", "protocol": "any", "source": "10.0.0.1"}),
            json!({"action": "deny", "port": "443", "protocol": "udp", "source": "192.0.2.1"}),
            json!({"action": "deny", "port": "1:1000", "protocol": "any"}),
            json!({"action": "deny", "port": "400:500", "protocol": "tcp", "source": "10.0.0.0/8"}),
        ] {
            let (status, res) = create(&state, target, body.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{target} {body}: {res}"
            );
            assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
        }
    }

    // An ordinary node without `hub` or web roles can still deny 443 and 80.
    for body in [
        json!({"action": "deny", "port": "443", "protocol": "tcp"}),
        json!({"action": "deny", "port": "80", "protocol": "any"}),
    ] {
        let (status, res) = create(&state, "plain", body.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }

    // A local WireGuard ListenPort reported in NodeState is listed in `managed` and refuses denies
    // on both the serving host and ordinary nodes.
    let report_wg = |node_name: &str, port: u16| orbit_proto::state::NodeState {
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
        node: node_name.to_owned(),
        observed_at: Utc::now(),
        roles: BTreeMap::new(),
        tools: BTreeMap::new(),
        tool_names: BTreeMap::new(),
        tool_updates: BTreeMap::new(),
        tool_updates_checked_at: None,
        packages: Default::default(),
        settings: "s".into(),
        reserved: BTreeMap::new(),
        apt_repositories: BTreeMap::new(),
        role_settings: None,
        pki: None,
        runtimes: None,
        development_mail: None,
        conn_server: None,
        conn_server_observation: None,
        bridge_address: None,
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
            wireguard_listen_port: NonZeroU16::new(port),
            applied: None,
        }),
        instance_power: BTreeMap::new(),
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
        seq: 1,
        extra_capabilities: Vec::new(),
        apple_signing_team_id: None,
        apple_signing_targets: Vec::new(),
        app_install_targets: Vec::new(),
        ios_delivery_targets: Default::default(),
    };
    state.node_states.record(
        report_wg(crate::api::tests::SERVING_NODE, 34106),
        Utc::now(),
    );
    state
        .node_states
        .record(report_wg("plain", 34106), Utc::now());

    for target in [crate::api::tests::SERVING_NODE, "plain"] {
        let (status, res) = list(&state, &format!("?node={target}&managed=true")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {res}");
        let entries = res["data"][0]["managed"].as_array().unwrap();
        let wg: Vec<&str> = entries
            .iter()
            .filter(|e| e["name"] == "wireguard" && e["protocol"] == "udp")
            .map(|e| e["port"].as_str().unwrap())
            .collect();
        assert_eq!(wg, ["51820", "34106"], "{target}: {entries:?}");

        for body in [
            json!({"action": "deny", "port": "34106", "protocol": "udp", "source": "any"}),
            json!({"action": "deny", "port": "34106", "protocol": "any", "source": "10.0.0.1"}),
            json!({"action": "deny", "port": "34000:35000", "protocol": "any"}),
        ] {
            let (status, res) = create(&state, target, body.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{target} {body}: {res}"
            );
            assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
        }
    }

    // A non-overlapping port beside the local WireGuard ListenPort is still admitted.
    announce(&state, "plain");
    let (status, res) = create(
        &state,
        "plain",
        json!({"action": "deny", "port": "34107", "protocol": "udp"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn the_debug_route_no_longer_sends_firewall_actions(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    for kind in [
        "firewall.allow",
        "firewall.deny",
        "firewall.remove",
        "firewall.list",
    ] {
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n1/actions",
            Some(json!({"kind": kind, "params": {}})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}: {res}");
    }
}

fn snapshot_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A connected node that keeps its firewall from snapshots.
async fn snapshot_node(state: &TestState, name: &str) {
    state
        .bus
        .agent()
        .unwrap()
        .keep_firewall(name, Node::default());
    online_firewall_node(state, name).await;
}

async fn destroy(state: &TestState, node: &str, id: i64) -> Value {
    let uri = format!("/api/v1/nodes/{node}/firewall-rules/{id}");
    let (status, res) = call(state, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(state, res["data"]["id"].as_str().unwrap()).await
}

#[laravel::test(app = snapshot_agent)]
async fn a_rule_change_travels_in_the_nodes_whole_snapshot(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "n1").await;
    let agent = state.bus.agent().unwrap();
    let mut ids = Vec::new();
    for port in ["9001", "9002"] {
        let body = json!({"action": "deny", "port": port, "protocol": "tcp"});
        let (_, res) = create(&state, "n1", body).await;
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["outcome"], "applied");
        assert_eq!(done["result"]["drift"], "in_sync");
        assert_eq!(
            done["result"]["revision"],
            json!(
                db::get_node("n1")
                    .await
                    .unwrap()
                    .unwrap()
                    .firewall
                    .wanted
                    .unwrap()
                    .revision
            )
        );
        ids.push(done["result"]["rule_id"].as_i64().unwrap());
    }
    let held: Vec<u64> = ids.iter().map(|id| id.unsigned_abs()).collect();
    assert_eq!(agent.firewall("n1", |f| f.rules()), held);

    let repeat = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    let (_, res) = create(&state, "n1", repeat).await;
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["result"]["outcome"], "rule_exists");

    assert_eq!(
        destroy(&state, "n1", ids[0]).await["result"]["outcome"],
        "removed"
    );
    assert_eq!(agent.firewall("n1", |f| f.rules()), held[1..]);
    // A rule the node refused was never there to remove.
    agent.firewall("n1", |f| f.refuses = Some("firewall.allow_unavailable"));
    let (_, res) = create(&state, "n1", json!({"action": "allow", "port": "9003"})).await;
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error_code"], "firewall_rule.allow_unavailable");
    let refused = res["data"]["input"]["rule_id"].as_i64().unwrap();
    let gone = destroy(&state, "n1", refused).await;
    assert_eq!(gone["result"]["outcome"], "rule_absent", "{gone}");
}

#[laravel::test(app = snapshot_agent)]
async fn a_change_for_an_agent_without_snapshots_is_refused_before_it_is_recorded(
    app: Application,
) {
    let state = state(&app).await;
    snapshot_node(&state, "n1").await;
    let body = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    let (_, res) = create(&state, "n1", body.clone()).await;
    let id = res["data"]["input"]["rule_id"].as_i64().unwrap();
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
    state
        .node_states
        .record_known_roles("n1", Default::default());

    let recorded = crate::api::tests::operation_count().await;
    let rules = fdb::list(None).await.unwrap();
    let other = json!({"action": "deny", "port": "9002"});
    let uri = format!("/api/v1/nodes/n1/firewall-rules/{id}");
    for (status, res) in [
        create(&state, "n1", other).await,
        call(&state, Method::DELETE, &uri, None).await,
    ] {
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "firewall_rule.snapshot_unsupported");
    }
    assert_eq!(crate::api::tests::operation_count().await, recorded);
    assert_eq!(fdb::list(None).await.unwrap(), rules);
}

/// The Hub's own resume, for the firewall Operations this crate runs.
fn resumable(state: &crate::AppState, op: &db::Operation) -> Option<operations::Resumed> {
    let job: operations::Job = Box::pin(operations::firewall::resume(state.clone(), op.clone()));
    Some(job.into())
}

/// The Hub as it starts again: nothing its former process held in memory survives, not even what the nodes reported.
fn restarted(state: &TestState) -> crate::AppState {
    crate::AppState {
        firewall_attempts: Default::default(),
        grants_tried: Default::default(),
        locks: Default::default(),
        operation_runs: Default::default(),
        ..(**state).clone()
    }
}

/// Has the node carry out what `request` starts, and keep its answer. Answers the Operation.
async fn unanswered(
    state: &TestState,
    request: impl Future<Output = (StatusCode, Value)>,
) -> Value {
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let (status, res) = request.await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    agent.hold(false);
    res["data"].clone()
}

fn lose_answer(state: &TestState) {
    let runs = state.bus.agent().unwrap().runs();
    let sent = runs
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    assert!(state.bus.lose_order_reply(&sent.order));
}

/// How often the node was sent a change.
fn changes(state: &TestState) -> usize {
    let runs = state.bus.agent().unwrap().runs();
    runs.iter()
        .filter(|run| !run.params["adds"].is_null())
        .count()
}

/// The node's agent connects to `hub` and reports.
async fn returns(hub: &crate::AppState, node: &str) {
    let conn = crate::presence::ConnId::new("test", 7);
    crate::presence::test_connect(hub, node, conn, Utc::now()).await;
    announce(hub, node);
    crate::presence::test_report(hub, fake::report(hub, node), Utc::now())
        .await
        .unwrap();
}

/// A `deny` whose answer the Hub is still waiting for when it stops. Answers the Hub as it starts again, the Operation
/// and the rule.
async fn interrupted(state: &TestState) -> (crate::AppState, String, i64) {
    let body = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    let op = unanswered(state, create(state, "n1", body)).await;
    (
        restarted(state),
        op["id"].as_str().unwrap().to_owned(),
        op["input"]["rule_id"].as_i64().unwrap(),
    )
}

/// The agent is away when the Hub starts again, so nothing says yet what became of the change. The Operation waits for the
/// node's first report, whatever that says.
#[laravel::test(app = snapshot_agent)]
async fn an_interrupted_change_waits_for_an_absent_node_and_is_never_replayed(app: Application) {
    for applied in [true, false] {
        let state = state(&app).await;
        let name = if applied { "holds" } else { "older" };
        snapshot_node(&state, name).await;
        let agent = state.bus.agent().unwrap();
        let before = agent.firewall(name, |f| f.clone());
        let body = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
        let op = unanswered(&state, create(&state, name, body)).await;
        let id = op["id"].as_str().unwrap();
        let rule = op["input"]["rule_id"].as_i64().unwrap();
        if !applied {
            agent.keep_firewall(name, before);
        }
        let sent = changes(&state);
        crate::presence::test_go_offline(&state, name, Utc::now()).await;
        let hub = crate::AppState {
            node_states: crate::converge::NodeStates::with_transport_ports(
                state.firewall_ports.transport(),
            ),
            ..restarted(&state)
        };
        orbit_hub_core::operations::resume(&hub, resumable)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let waits = db::get_operation(id.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waits.status, db::Status::Running, "{name}");
        let record = fdb::get(name, rule).await.unwrap().unwrap();
        assert_eq!(record.status, "provisioning");

        returns(&hub, name).await;
        let done = finished(&state, id).await;
        let record = fdb::get(name, rule).await.unwrap().unwrap();
        let ends = (record.status.as_str(), record.held);
        if applied {
            assert_eq!(done["status"], "succeeded", "{done}");
            assert_eq!(ends, ("active", Some(true)));
        } else {
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(done["error_code"], "operation.interrupted");
            assert_eq!(ends, ("failed", Some(false)));
        }
        assert_eq!(changes(&state), sent, "the change is not sent again");
    }
}

/// One outage takes both the receipt and the readback.
#[laravel::test(app = snapshot_agent)]
async fn a_change_lost_in_an_outage_ends_with_the_nodes_next_report(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "n1").await;
    let agent = state.bus.agent().unwrap();
    let body = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    let op = unanswered(&state, create(&state, "n1", body)).await;
    let id = op["id"].as_str().unwrap();
    agent.firewall("n1", |f| f.unreadable = true);
    lose_answer(&state);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let waits = db::get_operation(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waits.status, db::Status::Running);
    agent.firewall("n1", |f| f.unreadable = false);
    returns(&state, "n1").await;
    let done = finished(&state, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["outcome"], "applied");
    assert_eq!(changes(&state), 1);
}

/// An Operation has one result, however the Hub learned it.
#[laravel::test(app = snapshot_agent)]
async fn a_recovered_change_answers_like_any_other(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let deny = || json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    for restart in [false, true] {
        for case in ["applied", "rule_exists", "removed", "rule_absent"] {
            let name = format!("{}{restart}", case.replace('_', "-"));
            snapshot_node(&state, &name).await;
            // Another rule, so that a count is never just the change's own.
            let other = json!({"action": "deny", "port": "9009", "protocol": "tcp"});
            let (_, res) = create(&state, &name, other).await;
            finished(&state, res["data"]["id"].as_str().unwrap()).await;
            if case != "applied" {
                agent.firewall(&name, |f| {
                    f.refuses = (case == "rule_absent").then_some("firewall.protected_port");
                });
                let (_, res) = create(&state, &name, deny()).await;
                finished(&state, res["data"]["id"].as_str().unwrap()).await;
                agent.firewall(&name, |f| f.refuses = None);
            }
            let rule = fdb::on_port(&name, "9001", "any").await.unwrap();
            let op = match case {
                "applied" | "rule_exists" => {
                    unanswered(&state, create(&state, &name, deny())).await
                }
                _ => {
                    let uri = format!("/api/v1/nodes/{name}/firewall-rules/{}", rule[0].id);
                    unanswered(&state, call(&state, Method::DELETE, &uri, None)).await
                }
            };
            if restart {
                let hub = restarted(&state);
                orbit_hub_core::operations::resume(&hub, resumable)
                    .await
                    .unwrap();
            } else {
                lose_answer(&state);
            }
            let done = finished(&state, op["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{name}: {done}");
            let node = db::get_node(&name).await.unwrap().unwrap();
            let mut expected = json!({
                "rule_id": op["input"]["rule_id"],
                "outcome": case,
                "table": "orbit_firewall",
                "rules": if matches!(case, "applied" | "rule_exists") { 2 } else { 1 },
                "revision": node.firewall.wanted.unwrap().revision,
            });
            if matches!(case, "applied" | "rule_exists") {
                expected["drift"] = json!("in_sync");
            }
            assert_eq!(done["result"], expected, "{name}");
        }
    }
}

#[laravel::test(app = snapshot_agent)]
async fn a_change_cancelled_in_the_queue_ends_its_rule(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "n1").await;
    let agent = state.bus.agent().unwrap();
    let body = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    let (_, res) = create(&state, "n1", body).await;
    let held = res["data"]["input"]["rule_id"].as_i64().unwrap();
    finished(&state, res["data"]["id"].as_str().unwrap()).await;

    // A converge holds the node's queue until its receipt.
    agent.hold_kind(action::NODE_CONVERGE);
    let hub = (*state).clone();
    let converge = laravel::task::spawn(async move {
        operations::send_action(&hub, "n1", action::NODE_CONVERGE, json!({"roles": []})).await
    });
    agent.wait_for_held_receipt().await;
    let sent = changes(&state);
    let orders = agent.runs().len();
    let cancelled = async |res: Value| {
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let uri = format!("/api/v1/operations/{id}/cancel");
        let (status, body) = call(&state, Method::POST, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "cancelled", "{done}");
        assert_eq!(done["error_code"], "operation.cancelled");
    };
    let (_, res) = create(&state, "n1", json!({"action": "allow", "port": "9002"})).await;
    let added = res["data"]["input"]["rule_id"].as_i64().unwrap();
    cancelled(res).await;
    let uri = format!("/api/v1/nodes/n1/firewall-rules/{held}");
    let (_, res) = call(&state, Method::DELETE, &uri, None).await;
    cancelled(res).await;
    for (rule, on_node) in [(added, false), (held, true)] {
        let record = fdb::get("n1", rule).await.unwrap().unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.error_code.as_deref(), Some("operation.cancelled"));
        assert_eq!(record.held, Some(on_node));
    }
    assert_eq!((changes(&state), agent.runs().len()), (sent, orders));

    state.bus.release_held();
    converge.await.unwrap().unwrap();
    crate::firewall::snapshot::deliver(&state, "n1")
        .await
        .unwrap();
    let rules = agent.firewall("n1", |f| f.rules());
    assert_eq!(rules, [held.unsigned_abs()]);
}

/// Two members of a Cluster without a Router, and no VPN the Hub manages: nothing but the Cluster change itself can
/// close what one member opened to the other.
#[laravel::test(app = snapshot_agent)]
async fn a_former_cluster_member_loses_its_lan_access_without_a_vpn(app: Application) {
    use crate::db::clusters;
    use crate::locks::{Key, ResourceKind};
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    for (name, lan) in [("a", 10), ("b", 11)] {
        snapshot_node(&state, name).await;
        db::node_settings::set_lan_ip(name, Some([192, 168, 6, lan].into()))
            .await
            .unwrap();
    }
    let fields = clusters::Fields {
        name: "Pair".into(),
        tld: None,
    };
    let cluster = clusters::insert(&fields, Utc::now()).await.unwrap();
    let report = async |name: &str| {
        crate::presence::test_report(&state, fake::report(&state, name), Utc::now())
            .await
            .unwrap();
        let queue = Key::new(ResourceKind::FirewallSend, name);
        drop(state.locks.claim([queue], None).await.unwrap());
    };
    let firewall = async || {
        let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/a", None).await;
        let items = shown["data"]["drift"]["items"].as_array().unwrap().clone();
        let item = items.into_iter().find(|item| item["family"] == "firewall");
        let item = item.unwrap();
        (item["matches"] == true, item["drift"].clone())
    };
    for name in ["a", "b"] {
        clusters::add_member(cluster, name, Utc::now())
            .await
            .unwrap();
    }
    for name in ["a", "b", "a"] {
        report(name).await;
    }
    assert!(db::vpn::settings().await.unwrap().is_none());
    let peers = |name: &str| {
        agent.firewall(name, |f| {
            let held = f.held.as_ref().unwrap();
            held.cluster_lan
                .iter()
                .map(|allow| allow.source.to_string())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(peers("a"), ["192.168.6.11"]);
    assert!(firewall().await.0);
    let connection = state.presence.connection("a");

    // Even before the Hub could number anything, a's table no longer counts as in sync.
    let queue = Key::new(ResourceKind::FirewallSend, "a");
    let busy = state.locks.claim([queue], None).await.unwrap();
    let uri = format!("/api/v1/clusters/{cluster}/nodes/b");
    let body = Some(json!({"force": true}));
    let (status, res) = call(&state, Method::DELETE, &uri, body).await;
    assert!(status.is_success(), "{res}");
    assert_eq!(
        firewall().await,
        (false, json!(["firewall.revision_mismatch"]))
    );
    drop(busy);
    report("a").await;
    assert!(peers("a").is_empty(), "{:?}", peers("a"));
    assert!(peers("b").is_empty(), "{:?}", peers("b"));
    assert_eq!(state.presence.connection("a"), connection);
    report("a").await;
    assert!(firewall().await.0);
}

#[laravel::test(app = snapshot_agent)]
async fn hub_restart_after_the_node_applied_but_before_the_answer_marks_the_rule_active(
    app: Application,
) {
    let state = state(&app).await;
    snapshot_node(&state, "n1").await;
    let (hub, op, rule) = interrupted(&state).await;
    let sent = state.bus.agent().unwrap().runs().len();
    orbit_hub_core::operations::resume(&hub, resumable)
        .await
        .unwrap();
    let done = finished(&state, &op).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["outcome"], "applied");
    let record = fdb::get("n1", rule).await.unwrap().unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        ("active", Some(true))
    );
    let runs = state.bus.agent().unwrap().runs();
    assert!(
        runs[sent..].iter().all(|run| run.params["adds"].is_null()),
        "the change is not sent again"
    );
}

#[laravel::test(app = snapshot_agent)]
async fn hub_restart_before_the_node_applied_leaves_the_rule_out(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "n1").await;
    let agent = state.bus.agent().unwrap();
    let (hub, op, rule) = interrupted(&state).await;
    // The order never reached the node's table.
    agent.keep_firewall("n1", Node::default());
    orbit_hub_core::operations::resume(&hub, resumable)
        .await
        .unwrap();
    let done = finished(&state, &op).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "operation.interrupted");
    let record = fdb::get("n1", rule).await.unwrap().unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        ("failed", Some(false))
    );
    assert!(agent.firewall("n1", |f| f.rules()).is_empty());
    let report = fake::report(&hub, "n1");
    assert_eq!(
        report.firewall.unwrap().applied,
        db::get_node("n1").await.unwrap().unwrap().firewall.wanted
    );
}

/// Says whether an active `ufw` decides on `node`, and has the node report it to `hub`.
async fn ufw_decides(hub: &crate::AppState, node: &str, decides: bool) {
    let agent = hub.bus.agent().unwrap();
    agent.firewall(node, |f| f.coexists = decides);
    returns(hub, node).await;
    // The report starts a delivery of its own.
    let queue = crate::locks::Key::new(crate::locks::ResourceKind::FirewallSend, node);
    drop(hub.locks.claim([queue], None).await.unwrap());
}

/// The Hub as it starts again, with nothing that a node reported before.
fn started_again(state: &TestState) -> crate::AppState {
    crate::AppState {
        node_states: crate::converge::NodeStates::with_transport_ports(
            state.firewall_ports.transport(),
        ),
        ..restarted(state)
    }
}

/// A LAN client of a service that is not Orbit's.
fn lan_client() -> Value {
    json!({
        "action": "allow", "port": "8096", "protocol": "tcp", "source": "192.0.2.10", "label": "media player on the LAN"
    })
}

/// Creates an allow that waits, and answers its id.
async fn waits(state: &TestState, node: &str, body: Value) -> i64 {
    let runs = state.bus.agent().unwrap().runs().len();
    let (status, res) = create(state, node, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let id = res["data"]["input"]["rule_id"].as_i64().unwrap();
    let done = finished(state, res["data"]["id"].as_str().unwrap()).await;
    for op in [&res["data"], &done] {
        assert_eq!(op["kind"], "firewall.allow");
        assert_eq!(op["status"], "succeeded", "{op}");
        assert_eq!(op["result"], json!({"rule_id": id, "outcome": "waiting"}));
    }
    assert_eq!(
        state.bus.agent().unwrap().runs().len(),
        runs,
        "the node is neither ordered nor asked anything"
    );
    still_waits(node, id).await;
    id
}

async fn still_waits(node: &str, id: i64) {
    let rule = fdb::get(node, id).await.unwrap().unwrap();
    assert_eq!(
        (rule.status.as_str(), rule.waiting, rule.held),
        ("provisioning", true, Some(false))
    );
    assert_eq!((rule.error_code, rule.drift_at), (None, None));
    assert_eq!(rule.drift, "unverifiable");
}

/// The rules of `node` as the list shows them, by id.
async fn listed(state: &TestState, query: &str) -> std::collections::BTreeMap<i64, Value> {
    let (status, res) = list(state, query).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let rules = res["data"][0]["rules"].as_array().unwrap().clone();
    let by_id = rules.into_iter().map(|r| (r["id"].as_i64().unwrap(), r));
    by_id.collect()
}

/// The ids of the rules in every snapshot that `node` was sent since `from`, alone or with an order that configures it.
fn sent_rules(state: &TestState, from: usize) -> Vec<Vec<i64>> {
    let runs = state.bus.agent().unwrap().runs();
    let keys = ["snapshot", orbit_proto::firewall::SNAPSHOT_PARAM];
    let snapshots = runs[from..]
        .iter()
        .flat_map(|run| keys.map(|key| &run.params[key]));
    let ids = |s: &Value| {
        let rules = s["rules"].as_array().unwrap().iter();
        rules.map(|rule| rule["id"].as_i64().unwrap()).collect()
    };
    snapshots.filter(|s| s.is_object()).map(ids).collect()
}

#[laravel::test(app = snapshot_agent)]
async fn allow_on_a_coexist_node_waits(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "shared").await;
    ufw_decides(&state, "shared", true).await;
    let agent = state.bus.agent().unwrap();
    let before = agent.firewall("shared", |f| f.held.clone());
    let from = agent.runs().len();
    let id = waits(&state, "shared", lan_client()).await;
    assert_eq!(agent.firewall("shared", |f| f.held.clone()), before);

    // Its identity counts like that of any other rule.
    for (action, protocol, code) in [
        ("deny", "tcp", "firewall_rule.conflict"),
        ("allow", "any", "firewall_rule.overlap"),
    ] {
        let mut other = lan_client();
        other["action"] = json!(action);
        other["protocol"] = json!(protocol);
        let (status, res) = create(&state, "shared", other).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], code);
    }
    let mut renamed = lan_client();
    renamed["label"] = json!("television");
    assert_eq!(waits(&state, "shared", renamed).await, id);

    // A deny is applied as before, and a converge goes through. Neither takes the waiting rule along.
    let deny = json!({"action": "deny", "port": "9001", "protocol": "tcp"});
    let (_, res) = create(&state, "shared", deny).await;
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["outcome"], "applied");
    let denied = done["result"]["rule_id"].as_i64().unwrap();
    operations::send_action(
        &state,
        "shared",
        action::NODE_CONVERGE,
        json!({"roles": []}),
    )
    .await
    .unwrap();
    crate::firewall::snapshot::deliver(&state, "shared")
        .await
        .unwrap();
    let sent = sent_rules(&state, from);
    assert!(sent.len() >= 2, "{sent:?}");
    assert!(sent.iter().all(|rules| *rules == [denied]), "{sent:?}");
    let node = db::get_node("shared").await.unwrap().unwrap();
    assert!(
        crate::firewall::snapshot::current(&state, &node)
            .await
            .unwrap()
    );

    // The table is read, and the waiting rule is not missed there.
    let rules = listed(&state, "?node=shared&live=true").await;
    assert_eq!(rules[&id]["waiting"], true);
    assert_eq!(rules[&id]["status"], "provisioning");
    assert_eq!(rules[&id]["label"], "television");
    assert_eq!(rules[&denied]["waiting"], false);
    assert_eq!(rules[&denied]["drift"], "in_sync");
    still_waits("shared", id).await;
}

#[laravel::test(app = snapshot_agent)]
async fn a_waiting_allow_outlives_a_restart_and_never_applies_by_itself(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "shared").await;
    ufw_decides(&state, "shared", true).await;
    let id = waits(&state, "shared", lan_client()).await;
    let from = state.bus.agent().unwrap().runs().len();

    let hub = started_again(&state);
    orbit_hub_core::operations::resume(&hub, resumable)
        .await
        .unwrap();
    still_waits("shared", id).await;
    // The node comes back as it was, and later without `ufw`.
    for decides in [true, false] {
        for hub in [&hub, &*state] {
            ufw_decides(hub, "shared", decides).await;
            crate::firewall::snapshot::deliver(hub, "shared")
                .await
                .unwrap();
            still_waits("shared", id).await;
        }
    }
    let sent = sent_rules(&state, from);
    assert!(sent.iter().all(Vec::is_empty), "{sent:?}");
    assert_eq!(changes(&state), 0);

    // Somebody has to ask again.
    let (_, res) = create(&state, "shared", lan_client()).await;
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["result"]["outcome"], "applied", "{done}");
    assert_eq!(done["result"]["rule_id"], id);
    let rule = fdb::get("shared", id).await.unwrap().unwrap();
    assert_eq!(
        (rule.status.as_str(), rule.waiting, rule.held),
        ("active", false, Some(true))
    );
    assert_eq!(changes(&state), 1);
    let held = state.bus.agent().unwrap().firewall("shared", |f| f.rules());
    assert_eq!(held, [id.unsigned_abs()]);
}

#[laravel::test(app = snapshot_agent)]
async fn a_waiting_allow_is_destroyed_while_its_node_is_away(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "shared").await;
    ufw_decides(&state, "shared", true).await;
    let id = waits(&state, "shared", lan_client()).await;
    crate::presence::test_go_offline(&state, "shared", Utc::now()).await;
    // Nothing is known of the node any more, not even what its agent takes.
    state.node_states.forget("shared");
    let runs = state.bus.agent().unwrap().runs().len();
    let gone = destroy(&state, "shared", id).await;
    assert_eq!(gone["kind"], "firewall.remove");
    assert_eq!(gone["status"], "succeeded", "{gone}");
    let result = json!({"rule_id": id, "outcome": "rule_absent"});
    assert_eq!(gone["result"], result);
    assert!(fdb::get("shared", id).await.unwrap().is_none());
    assert_eq!(state.bus.agent().unwrap().runs().len(), runs);
}

/// Without a report nobody knows who decides on the node: it is asked, and its own refusal stands until somebody repeats the create.
#[laravel::test(app = snapshot_agent)]
async fn an_allow_waits_only_once_the_mode_is_known(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "shared").await;
    let agent = state.bus.agent().unwrap();
    agent.firewall("shared", |f| f.coexists = true);
    let (_, res) = create(&state, "shared", lan_client()).await;
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        done["error_code"], "firewall_rule.allow_unavailable",
        "{done}"
    );
    assert_eq!(changes(&state), 1);
    let id = res["data"]["input"]["rule_id"].as_i64().unwrap();
    let rule = listed(&state, "?node=shared").await.remove(&id).unwrap();
    assert_eq!(
        (&rule["status"], &rule["waiting"]),
        (&json!("failed"), &json!(false))
    );

    ufw_decides(&state, "shared", true).await;
    assert_eq!(waits(&state, "shared", lan_client()).await, id);
    assert_eq!(changes(&state), 1);

    // A node that is away and never said it.
    node("silent", &[]).await;
    let (_, res) = create(&state, "silent", lan_client()).await;
    let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error_code"], "node.offline", "{done}");
    let rules = fdb::list(Some("silent")).await.unwrap();
    assert!(rules.iter().all(|rule| !rule.waiting));
}

/// Waiting would take a rule that the node holds out of its next snapshot.
#[laravel::test(app = snapshot_agent)]
async fn an_allow_that_the_node_holds_does_not_wait(app: Application) {
    let state = state(&app).await;
    snapshot_node(&state, "shared").await;
    ufw_decides(&state, "shared", false).await;
    for (decides, outcome) in [(false, "applied"), (true, "rule_exists")] {
        ufw_decides(&state, "shared", decides).await;
        let (_, res) = create(&state, "shared", lan_client()).await;
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["result"]["outcome"], outcome, "{done}");
        let rules = fdb::list(Some("shared")).await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(
            (rules[0].status.as_str(), rules[0].waiting, rules[0].held),
            ("active", false, Some(true))
        );
    }
}

#[laravel::test(app = snapshot_agent)]
async fn the_list_tells_a_waiting_rule_from_one_whose_change_runs(app: Application) {
    let state = state(&app).await;
    for name in ["shared", "own"] {
        snapshot_node(&state, name).await;
        ufw_decides(&state, name, name == "shared").await;
    }
    let waiting = waits(&state, "shared", lan_client()).await;
    let op = unanswered(&state, create(&state, "own", lan_client())).await;
    let running = op["input"]["rule_id"].as_i64().unwrap();
    for (node, id, waits) in [("shared", waiting, true), ("own", running, false)] {
        let rule = listed(&state, &format!("?node={node}"))
            .await
            .remove(&id)
            .unwrap();
        assert_eq!(rule["status"], "provisioning");
        assert_eq!(rule["waiting"], waits, "{node}");
    }
    lose_answer(&state);
    let done = finished(&state, op["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// An allow was sent and cancelled before anybody knew what became of it. `ufw` decides by the time it is created again. The node's
/// report settles the old change, and the waiting rule only when the node holds it after all.
#[laravel::test(app = snapshot_agent)]
async fn an_older_change_leaves_a_waiting_rule_alone(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    for applied in [true, false] {
        let name = if applied { "holds" } else { "never-did" };
        snapshot_node(&state, name).await;
        ufw_decides(&state, name, false).await;
        let before = agent.firewall(name, |f| f.clone());
        let op = unanswered(&state, create(&state, name, lan_client())).await;
        let id = op["id"].as_str().unwrap();
        if !applied {
            agent.keep_firewall(name, before);
        }
        agent.firewall(name, |f| f.unreadable = true);
        lose_answer(&state);
        let uri = format!("/api/v1/operations/{id}/cancel");
        let (status, res) = call(&state, Method::POST, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(finished(&state, id).await["status"], "cancelled");

        ufw_decides(&state, name, true).await;
        let rule = waits(&state, name, lan_client()).await;
        assert_eq!(op["input"]["rule_id"], rule);
        let node = db::get_node(name).await.unwrap().unwrap();
        assert!(node.firewall.change.is_some(), "the old change is open");
        agent.firewall(name, |f| f.unreadable = false);
        ufw_decides(&state, name, true).await;
        let node = db::get_node(name).await.unwrap().unwrap();
        assert!(node.firewall.change.is_none(), "the old change is settled");
        if applied {
            let record = fdb::get(name, rule).await.unwrap().unwrap();
            assert_eq!(
                (record.status.as_str(), record.waiting, record.held),
                ("active", false, Some(true))
            );
        } else {
            still_waits(name, rule).await;
        }
    }
}
