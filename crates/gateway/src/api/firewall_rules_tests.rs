//! Firewall-rule handler tests. NATS is not running, so every job that reaches the agent fails as for an offline node;
//! the agent paths are proven end to end (see `docs/api/firewall-rule`).

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, caddy as cdb, firewall as fdb};
use crate::firewall::GatewayPorts;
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
        assert_eq!(res["error"]["code"], "validation_failed");
    }
    let (status, res) = create(&state, "nope", json!({"action": "allow", "port": "1"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    assert!(fdb::list(None).await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn a_deny_never_covers_a_protected_port(app: Application) {
    let state = state(&app).await;
    node("gw", &["gateway"]).await;
    node("edge", &["ingress"]).await;
    node("ws", &["websocket"]).await;
    node("n1", &[]).await;
    for (node, port) in [
        ("gw", "22"),
        ("gw", "20:30"),
        ("gw", "51820"),
        ("gw", "51819:51821"),
        ("gw", "4222"),
        ("gw", "8080"),
        ("gw", "443"),
        ("edge", "80"),
        ("edge", "443"),
        ("edge", "400:500"),
        ("ws", "80"),
        ("ws", "443"),
        ("ws", "8443"),
    ] {
        let (status, res) = create(&state, node, json!({"action": "deny", "port": port})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{node} {port}: {res}"
        );
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    assert!(fdb::list(None).await.unwrap().is_empty());
    // Managed list on ingress includes 80 and 443.
    let (status, res) = list(&state, "?node=edge&managed=true").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let managed: Vec<(&str, &str)> = res["data"][0]["managed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap(), m["port"].as_str().unwrap()))
        .collect();
    assert_eq!(
        managed,
        [
            ("ssh", "22"),
            ("wireguard", "51820"),
            ("http", "80"),
            ("https", "443")
        ]
    );
    // The SSH and HTTPS ports node add recorded for the node, plus adopted Caddy on ingress.
    node("web", &["app-dev"]).await;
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
    node("adopted", &["ingress"]).await;
    operations::record(
        "adopted",
        "node.add",
        json!({"http_port": 8480, "https_port": 8443}),
    )
    .await
    .unwrap();
    cdb::record_adopted(
        "adopted",
        &json!({"unit": "caddy.service", "caddyfile": "", "sha256": "abc", "backup": "b1", "backup_path": "/tmp/b1", "sites": [], "certificates": []}),
        &json!({"storage": "/var/lib/caddy", "https_port": 443, "preamble": "", "sha256": "abc"}),
        Utc::now(),
    )
    .await
    .unwrap();
    for port in ["8480", "8443", "443"] {
        let (status, res) =
            create(&state, "adopted", json!({"action": "deny", "port": port})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "adopted {port}: {res}"
        );
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    // NATS and the Gateway API are the gateway node's ports only.
    for port in ["4222", "8080"] {
        let (status, res) = create(&state, "n1", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{port}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }
}

fn standing_gateway_app() -> Application {
    crate::app::testing_with(|s| {
        s.firewall_ports = GatewayPorts::from_config(
            "10.44.0.7:8452",
            "nats://10.44.0.7:4252",
            "nats://10.44.0.7:4252",
            Some("wss://gateway.omega:4223"),
            51821,
        );
    })
}

#[laravel::test(app = standing_gateway_app)]
async fn protected_ports_follow_configured_nats_api_and_wireguard_ports(app: Application) {
    let state = state(&app).await;
    node("gw", &["gateway"]).await;
    node("hub", &["vpn"]).await;
    node("n1", &[]).await;

    // On the gateway node, the configured NATS (4252), API (8452), realtime WS (4223),
    // HTTPS (443), and WireGuard (51821) ports — and ranges covering them — are refused.
    for port in [
        "4252",
        "4000:5000",
        "8452",
        "8400:8500",
        "4223",
        "443",
        "51821",
        "51800:51900",
    ] {
        let (status, res) = create(&state, "gw", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "gw {port}: {res}");
        assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    }
    // The managed=true list exposes the exact same configured ports.
    let (status, res) = list(&state, "?node=gw&managed=true").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let managed: Vec<(&str, &str)> = res["data"][0]["managed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap(), m["port"].as_str().unwrap()))
        .collect();
    assert_eq!(
        managed,
        [
            ("ssh", "22"),
            ("wireguard", "51821"),
            ("gateway-https", "443"),
            ("gateway-api", "8452"),
            ("nats", "4252"),
            ("nats-ws", "4223"),
        ]
    );
    // The vpn hub uses the configured WireGuard port and DNS (53).
    let (status, res) = list(&state, "?node=hub&managed=true").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let hub_managed: Vec<(&str, &str)> = res["data"][0]["managed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap(), m["port"].as_str().unwrap()))
        .collect();
    assert_eq!(
        hub_managed,
        [
            ("ssh", "22"),
            ("wireguard", "51821"),
            ("wireguard-hub", "51821"),
            ("private-dns", "53"),
        ]
    );
    // The old hard-coded defaults (4222, 8080, 51820) are no longer protected on gw.
    for port in ["4222", "8080", "51820"] {
        let (status, res) = create(&state, "gw", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "gw {port}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }
    // On a plain node, WireGuard (51821) is still protected, while gateway ports (4252, 8452) are not.
    let (status, res) = create(&state, "n1", json!({"action": "deny", "port": "51821"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
    for port in ["4252", "8452"] {
        let (status, res) = create(&state, "n1", json!({"action": "deny", "port": port})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "n1 {port}: {res}");
        finished(&state, res["data"]["id"].as_str().unwrap()).await;
    }
}

#[laravel::test(app = crate::app::testing)]
async fn an_allow_inside_orbits_own_access_records_no_rule(app: Application) {
    let state = state(&app).await;
    node("web", &["app-dev"]).await;
    let (status, res) = create(
        &state,
        "web",
        json!({"action": "allow", "port": "443", "source": "10.0.0.0/8"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["status"], "succeeded");
    assert_eq!(res["data"]["result"]["outcome"], "rule_exists");
    assert!(fdb::list(None).await.unwrap().is_empty());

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
    node("a", &["gateway"]).await;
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
    assert_eq!(nodes, ["a", "b"]);
    let rules = &res["data"][0]["rules"];
    // The narrower source is checked first.
    assert_eq!(rules[0]["source"], "10.0.0.0/8");
    assert_eq!(rules[1]["source"], "any");
    assert_eq!(rules[0]["drift"], "unverifiable");
    assert_eq!(res["data"][1]["rules"], json!([]));
    assert!(res["data"][0].get("managed").is_none());

    for flag in ["managed", "live"] {
        let (status, res) = list(&state, &format!("?{flag}=true")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert!(
            res["error"]["message"].as_str().unwrap().starts_with(flag),
            "{res}"
        );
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
        ["ssh", "wireguard", "gateway-https", "gateway-api", "nats"]
    );
    assert_eq!(res["data"][0]["agent"]["state"], "not_seen");
    assert_eq!(res["data"][0]["live"]["possibly_outdated"], true);
    assert_eq!(res["data"][0]["live"]["error_code"], "node.offline");
    let (status, _) = list(&state, "?node=zz").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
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
