//! Integration tests for stateless MCP through the Hub's HTTP router.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use axum::{
    body::Body,
    http::{Method, Response, StatusCode, header},
};
use futures::{StreamExt, stream};
use laravel::Application;
use serde_json::{Value, json};

use crate::{
    api::{
        self,
        tests::{HubRequests, SERVING_IP, SERVING_NODE, path_shape, record_serving},
    },
    db::activities::{self, Filter},
    mcp::{MAX_RESPONSE_BYTES, response_result, route_input, tool},
};

/// Maps (method, normalized path) to the documented MCP tool name.
fn documented_commands() -> BTreeMap<(String, String), String> {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    let openapi: Value = serde_json::from_str(
        &std::fs::read_to_string(docs.join("openapi.json")).expect("read docs/openapi.json"),
    )
    .expect("docs/openapi.json is JSON");
    let mut commands = BTreeMap::new();
    for (path, item) in openapi["paths"].as_object().expect("openapi paths") {
        for (method, op) in item.as_object().expect("openapi path item") {
            if let Some(id) = op["operationId"].as_str() {
                commands.insert((method.to_uppercase(), path_shape(path)), id.to_owned());
            }
        }
    }
    let pages = std::fs::read_dir(docs.join("api")).expect("read docs/api");
    for family in pages.flatten().filter(|e| e.path().is_dir()) {
        for page in std::fs::read_dir(family.path())
            .expect("read a docs/api family")
            .flatten()
        {
            let text = std::fs::read_to_string(page.path()).unwrap_or_default();
            let field = |name: &str| {
                text.lines()
                    .find_map(|l| l.strip_prefix(name))
                    .map(|v| v.trim().trim_matches('"').to_owned())
            };
            let (Some(title), Some(openapi)) = (field("title:"), field("openapi:")) else {
                continue;
            };
            let mut parts = openapi.split_whitespace().skip(1);
            if let (Some(method), Some(path)) = (parts.next(), parts.next()) {
                commands.insert(
                    (method.to_uppercase(), path_shape(path)),
                    title.replace(':', "-"),
                );
            }
        }
    }

    commands
}

async fn rpc(app: &Application, method: &str, params: Value) -> (StatusCode, Value) {
    record_serving().await;
    let response = app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

fn tool_request(name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}})
}

fn tool_body(reply: &Value) -> Value {
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn malformed_mcp_json_returns_parse_error_without_changes(app: Application) {
    record_serving().await;
    let s = api::tests::state(&app).await;
    let projects = crate::db::projects::list_projects(None, None, 50)
        .await
        .unwrap();
    let operations = api::tests::operation_count().await;
    let (status, reply) = api::tests::call_raw(&s, Method::POST, "/mcp", "{not-valid-json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["error"]["code"], -32700);
    assert!(reply.get("result").is_none());
    assert_eq!(api::tests::operation_count().await, operations);
    assert_eq!(
        crate::db::projects::list_projects(None, None, 50)
            .await
            .unwrap(),
        projects
    );
    // MCP has no null ID, so an error without a readable request carries none.
    assert!(reply.get("id").is_none());
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn mcp_project_lifecycle_is_synchronous_and_preserves_rows_on_refusal(app: Application) {
    use crate::db::projects;

    record_serving().await;
    let s = api::tests::state(&app).await;
    let before = projects::list_projects(None, None, 50).await.unwrap();
    let operations = api::tests::operation_count().await;
    let arguments = json!({
        "slug":"proof-mcp-proj", "type":"laravel-package",
        "repository_url":"https://github.com/acme/mcp-project.git", "default_branch":"main", "root":"."
    });
    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({"name":"project-create","arguments":arguments}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(reply["result"]["content"].as_array().unwrap().len(), 1);
    assert_eq!(reply["result"]["content"][0]["type"], "text");
    let created = tool_body(&reply);
    for (field, value) in arguments.as_object().unwrap() {
        assert_eq!(&created["data"][field], value, "{field}");
    }
    let stored = projects::get_project("proof-mcp-proj")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(created["data"]["id"], stored.id);
    assert_eq!(
        projects::list_projects(None, None, 50).await.unwrap().len(),
        before.len() + 1
    );
    assert_eq!(api::tests::operation_count().await, operations);

    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({"name":"project-show","arguments":{"project":"proof-mcp-proj"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["isError"], false);
    let (status, shown) =
        api::tests::call(&s, Method::GET, "/api/v1/projects/proof-mcp-proj", None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(tool_body(&reply), shown);
    assert_eq!(
        projects::get_project("proof-mcp-proj").await.unwrap(),
        Some(stored.clone())
    );
    let rows = projects::list_projects(None, None, 50).await.unwrap();
    for (name, arguments, status, code) in [
        (
            "project-show",
            json!({"project":"missing-mcp-project"}),
            404,
            "not_found",
        ),
        (
            "project-create",
            json!({"slug":"invalid-mcp-project","type":"laravel-package"}),
            422,
            "validation.failed",
        ),
    ] {
        let (got, reply) = rpc(
            &app,
            "tools/call",
            json!({"name":name,"arguments":arguments}),
        )
        .await;
        assert_eq!(got, StatusCode::OK, "{reply}");
        assert_eq!(reply["result"]["isError"], true);
        let body = tool_body(&reply);
        assert_eq!(body["status"], status);
        assert_eq!(body["error"]["code"], code);
        assert_eq!(projects::list_projects(None, None, 50).await.unwrap(), rows);
        assert_eq!(api::tests::operation_count().await, operations);
    }

    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({"name":"project-destroy","arguments":{"project":"proof-mcp-proj"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(tool_body(&reply)["data"]["id"], stored.id);
    let (status, reply) =
        api::tests::call(&s, Method::GET, "/api/v1/projects/proof-mcp-proj", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert_eq!(reply["error"]["code"], "not_found");
    assert_eq!(
        projects::list_projects(None, None, 50).await.unwrap(),
        before
    );
    assert_eq!(api::tests::operation_count().await, operations);
}

#[laravel::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_mcp_hub_status_matches_http_and_reports_healthy_services() {
    let server = crate::nats_auth::tests::Live::boot().await;
    let client = server.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| state.nats = client.clone());
    app.scope(async || {
        record_serving().await;
        let s = api::tests::state(&app).await;
        let nodes = serde_json::to_value(crate::db::list_nodes(None, 50).await.unwrap()).unwrap();
        let operations = api::tests::operation_count().await;
        let (status, reply) = rpc(
            &app,
            "tools/call",
            json!({"name":"hub-status","arguments":{}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(reply["result"]["content"][0]["type"], "text");
        let mcp = tool_body(&reply);
        assert_eq!(mcp["data"]["database_ok"], true);
        assert_eq!(mcp["data"]["nats_connected"], true);
        let (status, http) = api::tests::call(&s, Method::GET, "/api/v1/hub/status", None).await;
        assert_eq!(status, StatusCode::OK, "{http}");
        // Uptime can cross a second between the two requests.
        for field in [
            "version",
            "started_at",
            "database_ok",
            "nats_connected",
            "nodes",
        ] {
            assert_eq!(mcp["data"][field], http["data"][field], "{field}");
        }
        assert!(
            http["data"]["uptime_secs"].as_i64().unwrap()
                >= mcp["data"]["uptime_secs"].as_i64().unwrap()
        );
        assert_eq!(
            serde_json::to_value(crate::db::list_nodes(None, 50).await.unwrap()).unwrap(),
            nodes
        );
        assert_eq!(api::tests::operation_count().await, operations);
    })
    .await;
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_reads_share_kernel_facts_and_offline_status_over_http_and_mcp(app: Application) {
    use chrono::{TimeDelta, Utc};
    use orbit_proto::state::NodeState;

    record_serving().await;
    let state = api::tests::state(&app).await;
    let now = Utc::now();
    crate::db::insert_node("beast", "host", &[], now)
        .await
        .unwrap();
    crate::presence::test_seen("beast", "0.1.0", now)
        .await
        .unwrap();
    let kernel = json!({
        "running_release": "6.8.0-85-generic",
        "installed_release": "6.8.0-86-generic",
        "installed_version": "6.8.0-86.87",
        "security_update_available": true,
        "security_update_version": "6.8.0-87.88",
        "observed_at": now,
        "security_checked_at": now - TimeDelta::minutes(5)
    });
    let report: NodeState = serde_json::from_value(json!({
        "node": "beast", "observed_at": now, "roles": {}, "tools": {}, "settings": "",
        "kernel": kernel, "reboot_required": false
    }))
    .unwrap();

    // Online with a state older than 75 s: still current, not outdated.
    let quiet_at = now - TimeDelta::minutes(10);
    state.node_states.record(report.clone(), quiet_at);
    // Offline: still shows the last state, marked possibly_outdated with agent.since set.
    let offline_since = now - TimeDelta::minutes(5);
    for (offline, expected_outdated, expected_since) in [
        (false, false, Value::Null),
        (true, true, json!(offline_since)),
    ] {
        if offline {
            crate::presence::test_seen("beast", "0.1.0", offline_since)
                .await
                .unwrap();
        }
        for (path, name, args) in [
            ("/api/v1/nodes", "node-list", json!({})),
            ("/api/v1/nodes/beast", "node-show", json!({"node":"beast"})),
            (
                "/api/v1/nodes/beast/doctor",
                "doctor",
                json!({"node":"beast"}),
            ),
        ] {
            let (status, http) = api::tests::call(&state, Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            let (_, reply) =
                rpc(&app, "tools/call", json!({"name": name, "arguments": args})).await;
            let mcp = tool_body(&reply);
            assert_eq!(http, mcp, "{name}");
            let node = if name == "node-list" {
                http["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|n| n["name"] == "beast")
                    .unwrap()
            } else {
                &http["data"]
            };
            assert_eq!(node.get("kernel"), Some(&kernel), "{path}");
            assert_eq!(node["reboot_required"], json!(false), "{path}");
            assert_eq!(
                node["possibly_outdated"],
                json!(expected_outdated),
                "{path}"
            );
            assert_eq!(node["agent"]["since"], expected_since, "{path}");
        }
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_doctor_surfaces_time_and_dns_observations_without_failing_missing_evidence(
    app: Application,
) {
    use chrono::{TimeDelta, Utc};
    use orbit_proto::state::NodeState;

    record_serving().await;
    let state = api::tests::state(&app).await;
    let now = Utc::now();
    crate::db::insert_node("beast", "host", &[], now)
        .await
        .unwrap();
    crate::presence::test_seen("beast", "0.1.0", now)
        .await
        .unwrap();

    // Old agent without time/dns keeps node healthy and returns null fields.
    let legacy: NodeState = serde_json::from_value(json!({
        "node": "beast", "observed_at": now, "roles": {}, "tools": {}, "settings": "",
        "role_settings": orbit_proto::RoleSettings::default().digest(),
        "reboot_required": false
    }))
    .unwrap();
    state.node_states.record(legacy, now);
    let (status, doctor_legacy) =
        api::tests::call(&state, Method::GET, "/api/v1/nodes/beast/doctor", None).await;
    assert_eq!(status, StatusCode::OK, "{doctor_legacy}");
    assert_eq!(doctor_legacy["data"]["health"], "healthy");
    assert_eq!(doctor_legacy["data"]["time"], Value::Null);
    assert_eq!(doctor_legacy["data"]["dns"], Value::Null);
    // An older Orbit Agent reports no WireGuard, broker or DNS probe observation: unknown, never failing.
    for signal in [
        &doctor_legacy["data"]["wireguard"],
        &doctor_legacy["data"]["broker"],
        &doctor_legacy["data"]["dns_resolution"]["private"],
        &doctor_legacy["data"]["dns_resolution"]["public"],
        &doctor_legacy["data"]["private_route"],
    ] {
        assert_eq!(signal["status"], "unknown", "{doctor_legacy}");
        assert_eq!(signal["reason"], "not_reported", "{doctor_legacy}");
    }
    assert_eq!(doctor_legacy["data"]["private_route"]["verified"], false);

    // Fresh time + dns observations appear identically over HTTP and MCP, and sub-threshold
    // offset jitter does not trigger node.updated change signals.
    let time = json!({
        "service": "chrony",
        "synchronized": true,
        "offset_micros": -120,
        "stratum": 3,
        "reference": "162.159.200.1",
        "reachable_sources": 4,
        "total_sources": 4,
        "source_kind": "fixed",
        "public_sources": [
            {"address": "162.159.200.1", "port": 123},
            {"address": "2606:4700:f1::1", "port": 123}
        ],
        "local_port_start": 32768,
        "local_port_end": 60999,
        "problems": [],
        "observed_at": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    });
    let dns = json!({
        "resolver": "systemd-resolved",
        "public_upstreams": [
            {"address": "94.237.127.9", "port": 53},
            {"address": "2a04:3540:53::1", "port": 53}
        ],
        "local_port_start": 32768,
        "local_port_end": 60999,
        "problems": [],
        "observed_at": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    });
    let stamp = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let wireguard = json!({
        "interface": "orbit",
        "interface_state": "up",
        "peers": [{
            "public_key": "HUBKEY",
            "last_handshake_at": (now - TimeDelta::seconds(20)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "rx_bytes": 1024,
            "tx_bytes": 2048
        }],
        "observed_at": stamp
    });
    // An Orbit Agent that leaks credentials into its target never gets them shown.
    let broker = json!({
        "state": "disconnected",
        "target": "nats://node:SUAsekretseed@10.6.0.1:4222/x?token=sekret",
        "observed_at": stamp
    });
    // Private DNS answers the serving host; public DNS failed on its own.
    let dns_resolution = json!({
        "private": {
            "source": "peer_link", "resolver": "10.44.0.2:53", "name": "hub.orbit",
            "outcome": "resolved", "addresses": [SERVING_IP.to_string()],
            "observed_at": stamp
        },
        "public": {
            "source": "host_resolver", "resolver": "127.0.0.53:53", "name": "example.com",
            "outcome": "serv_fail", "observed_at": stamp
        }
    });
    let report: NodeState = serde_json::from_value(json!({
        "node": "beast", "observed_at": now, "roles": {}, "tools": {}, "settings": "",
        "role_settings": orbit_proto::RoleSettings::default().digest(),
        "time": time, "dns": dns, "wireguard": wireguard, "broker": broker,
        "dns_resolution": dns_resolution,
        "reboot_required": false
    }))
    .unwrap();
    assert!(state.node_states.record(report.clone(), now));

    let mut jittered = report.clone();
    jittered.observed_at = now + TimeDelta::seconds(30);
    jittered.time.as_mut().unwrap().offset_micros = Some(4_200);
    jittered.time.as_mut().unwrap().observed_at =
        Some((now + TimeDelta::seconds(30)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    jittered.dns.as_mut().unwrap().observed_at =
        Some((now + TimeDelta::seconds(30)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    assert!(
        !state
            .node_states
            .record(jittered, now + TimeDelta::seconds(30)),
        "sub-threshold offset jitter and timestamps must not churn node.updated events"
    );

    let (status, http) =
        api::tests::call(&state, Method::GET, "/api/v1/nodes/beast/doctor", None).await;
    assert_eq!(status, StatusCode::OK, "{http}");
    let (_, reply) = rpc(
        &app,
        "tools/call",
        json!({"name": "doctor", "arguments": {"node": "beast"}}),
    )
    .await;
    assert_eq!(http, tool_body(&reply));
    assert_eq!(http["data"]["health"], "healthy");
    assert_eq!(http["data"]["time"]["service"], "chrony");
    assert_eq!(http["data"]["time"]["source_kind"], "fixed");
    assert_eq!(http["data"]["dns"]["resolver"], "systemd-resolved");
    // A measured broker disconnect is failing, yet the node stays healthy: observations are never drift.
    assert_eq!(http["data"]["wireguard"]["status"], "ok");
    assert_eq!(http["data"]["wireguard"]["peers"][0]["rx_bytes"], 1024);
    assert_eq!(http["data"]["broker"]["status"], "failing");
    assert_eq!(http["data"]["broker"]["reason"], "disconnected");
    assert_eq!(http["data"]["broker"]["target"], "nats://10.6.0.1:4222");
    assert!(!http.to_string().contains("sekret"), "{http}");
    // Broker, private DNS, public DNS and the private route read apart.
    assert_eq!(http["data"]["dns_resolution"]["private"]["status"], "ok");
    assert_eq!(
        http["data"]["dns_resolution"]["private"]["resolver"],
        "10.44.0.2:53"
    );
    assert_eq!(
        http["data"]["dns_resolution"]["public"]["status"],
        "failing"
    );
    assert_eq!(
        http["data"]["dns_resolution"]["public"]["reason"],
        "resolution_failed"
    );
    assert_eq!(http["data"]["private_route"]["status"], "ok");
    assert_eq!(http["data"]["private_route"]["verified"], true);
    assert_eq!(
        http["data"]["private_route"]["intended"],
        SERVING_IP.to_string()
    );
    assert!(
        http["data"]["drift"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["family"] != "wireguard" && item["family"] != "broker"),
        "{http}"
    );

    // A report older than 75 s still stays current while the node is online.
    let quiet_at = now - TimeDelta::minutes(10);
    state.node_states.record(report, quiet_at);
    let (_, quiet) =
        api::tests::call(&state, Method::GET, "/api/v1/nodes/beast/doctor", None).await;
    assert_eq!(quiet["data"]["online"], true);
    assert_eq!(quiet["data"]["possibly_outdated"], false);
    assert_eq!(quiet["data"]["time"]["service"], "chrony");
    assert_eq!(quiet["data"]["dns"]["resolver"], "systemd-resolved");
    assert_eq!(quiet["data"]["wireguard"]["status"], "ok");
    assert_eq!(quiet["data"]["broker"]["status"], "failing");
    assert_eq!(quiet["data"]["private_route"]["verified"], true);
    assert_eq!(quiet["data"]["health"], "healthy");

    // Once the node goes offline, time and dns stay shown as possibly outdated with agent.since,
    // while live network health signals become unknown (reason: offline) rather than failing.
    let offline_since = now - TimeDelta::minutes(5);
    crate::presence::test_seen("beast", "0.1.0", offline_since)
        .await
        .unwrap();
    let (_, offline) =
        api::tests::call(&state, Method::GET, "/api/v1/nodes/beast/doctor", None).await;
    assert_eq!(offline["data"]["online"], false);
    assert_eq!(offline["data"]["possibly_outdated"], true);
    assert_eq!(offline["data"]["agent"]["state"], "offline");
    assert_eq!(offline["data"]["agent"]["since"], json!(offline_since));
    assert_eq!(offline["data"]["time"]["service"], "chrony");
    assert_eq!(offline["data"]["dns"]["resolver"], "systemd-resolved");
    for signal in [
        &offline["data"]["wireguard"],
        &offline["data"]["broker"],
        &offline["data"]["dns_resolution"]["private"],
        &offline["data"]["dns_resolution"]["public"],
        &offline["data"]["private_route"],
    ] {
        assert_eq!(signal["status"], "unknown", "{offline}");
        assert_eq!(signal["reason"], "offline", "{offline}");
    }
    assert_eq!(offline["data"]["private_route"]["verified"], false);
    assert_eq!(offline["data"]["broker"]["state"], Value::Null);
    assert_eq!(offline["data"]["health"], "offline");
}

#[laravel::test(app = crate::app::testing)]
async fn initialize_negotiates_versions_and_describes_the_hub(app: Application) {
    let (status, reply) = rpc(&app, "initialize", json!({"protocolVersion": "2025-06-18"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["id"], 1);
    let result = &reply["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["serverInfo"]["name"], "Orbit Hub");
    assert_eq!(
        result["capabilities"],
        json!({"tools": {"listChanged": false}})
    );
    let instructions = result["instructions"].as_str().unwrap();
    for phrase in [
        "peer.identity_unknown",
        "<family>-<verb>",
        "operation-show",
        "Destructive tools",
    ] {
        assert!(instructions.contains(phrase), "missing {phrase}");
    }
    let (_, reply) = rpc(&app, "initialize", json!({"protocolVersion": "1999-01-01"})).await;
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
    let (status, reply) = rpc(&app, "ping", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["result"], json!({}));
    let notification = app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    assert_eq!(notification.status(), StatusCode::ACCEPTED);
    assert_eq!(notification.text(), "");
}

#[laravel::test(app = crate::app::testing)]
async fn tools_list_matches_every_registered_route_and_its_annotations(app: Application) {
    let mut real: BTreeSet<_> = app
        .routes()
        .iter()
        .filter(|route| {
            route.uri.starts_with("/api/v1/") || matches!(route.uri.as_str(), "/health" | "/mcp")
        })
        .flat_map(|route| {
            route
                .methods
                .iter()
                .filter(|method| *method != "HEAD")
                .map(|method| (method.as_str(), route.uri.as_str()))
        })
        .collect();
    let operations = api::catalogue();
    let named: BTreeSet<_> = operations
        .iter()
        .map(|op| (op.method.as_str(), op.path.as_str()))
        .collect();
    // Temporary private one-time operator proof route sits under `/api/v1/internal/` solely for
    // edge-proxy forwarding: require that exact literal method/path in the real router and assert
    // it remains absent from the public API catalogue and MCP.
    let proof_route = (
        "POST",
        "/api/v1/internal/macos-signing/proof/conn-server-0.7.7",
    );
    assert_eq!(
        proof_route.1,
        crate::hub_release::macos_signing::CONN_SERVER_PROOF_ROUTE
    );
    assert!(
        !named.contains(&proof_route),
        "private signing proof route must not appear in the API catalogue"
    );
    assert!(
        real.remove(&proof_route),
        "expected private signing proof route to be mounted in the real router"
    );
    assert_eq!(named, real);
    assert_eq!(
        operations.len(),
        real.len(),
        "a route has multiple operation names"
    );
    assert_eq!(
        operations
            .iter()
            .map(|op| op.name.replace(':', "-"))
            .collect::<BTreeSet<_>>()
            .len(),
        operations.len(),
        "operation names overlap after conversion to tool names",
    );

    let documented = documented_commands();
    for op in operations.iter().filter(|op| op.extension.is_none()) {
        let route = (op.method.to_string(), path_shape(&op.path));
        assert_eq!(
            documented.get(&route),
            Some(&crate::mcp::tool_name(op)),
            "{} {}",
            op.method,
            op.path
        );
    }

    let (status, reply) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let listed = reply["result"]["tools"].as_array().unwrap();
    let visible: Vec<_> = operations
        .iter()
        .filter(|op| op.tool && op.extension.is_none())
        .collect();
    assert_eq!(listed.len(), visible.len());
    for (tool, op) in listed.iter().zip(visible) {
        assert_eq!(tool["name"], op.name.replace(':', "-"));
        assert_eq!(
            tool["annotations"]["readOnlyHint"],
            op.method == Method::GET,
            "{}",
            op.name
        );
        assert_eq!(
            tool["annotations"]["destructiveHint"],
            op.method == Method::DELETE,
            "{}",
            op.name
        );
    }
    assert!(listed.iter().any(|tool| tool["name"] == "database-tables"));
    assert!(listed.iter().any(|tool| tool["name"] == "database-query"));
    assert!(!listed.iter().any(|tool| tool["name"] == "node-caddy-adopt"));
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn hub_read_tools_return_the_certificate_and_openapi_document(app: Application) {
    let root = crate::pki::generate(false).await.unwrap();
    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({"name": "hub-trust", "arguments": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(reply["result"]["content"][0]["text"], root.certificate);

    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({"name": "hub-openapi", "arguments": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["result"]["isError"], false);
    let openapi: Value = serde_json::from_str(include_str!("../../../docs/openapi.json")).unwrap();
    assert_eq!(tool_body(&reply), openapi);
}

#[laravel::test(app = crate::app::testing)]
async fn each_route_tool_matches_its_openapi_operation(_app: Application) {
    let openapi: Value = serde_json::from_str(include_str!("../../../docs/openapi.json")).unwrap();
    let resolve = |value: &Value| {
        value["$ref"]
            .as_str()
            .map(|reference| {
                openapi
                    .pointer(reference.strip_prefix('#').unwrap())
                    .unwrap()
            })
            .cloned()
            .unwrap_or_else(|| value.clone())
    };
    for op in api::catalogue()
        .iter()
        .filter(|op| op.tool && !crate::extensions::is_test_only(op))
    {
        let method = op.method.as_str().to_lowercase();
        let name = op.name.replace(':', "-");
        let (path, item, doc) = openapi["paths"]
            .as_object()
            .unwrap()
            .iter()
            .find_map(|(path, item)| {
                let doc = &item[&method];
                (doc["operationId"] == name).then_some((path, item, doc))
            })
            .unwrap_or_else(|| panic!("{} {} has no OpenAPI operation", op.method, op.path));
        let mut path = path.clone();
        let request = resolve(&doc["requestBody"]);
        let body = resolve(&request["content"]["application/json"]["schema"]);
        let mut properties = body["properties"].as_object().cloned().unwrap_or_default();
        let mut required: BTreeSet<_> = body["required"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect();
        for parameter in [item, doc]
            .into_iter()
            .flat_map(|source| source["parameters"].as_array().into_iter().flatten())
            .map(&resolve)
        {
            if parameter["in"] == "path" || parameter["in"] == "query" {
                let documented_name = parameter["name"].as_str().unwrap();
                let name = parameter["x-mcp-argument"]
                    .as_str()
                    .unwrap_or(documented_name)
                    .to_owned();
                if parameter["in"] == "path" {
                    path = path.replace(&format!("{{{documented_name}}}"), &format!("{{{name}}}"));
                }
                if let Some(schema) = properties.remove(&name) {
                    let alias = format!("body_{name}");
                    properties.insert(alias.clone(), schema);
                    if required.remove(&name) {
                        required.insert(alias);
                    }
                }
                if parameter["required"] == true {
                    required.insert(name.clone());
                }
                properties.insert(name, parameter["schema"].clone());
            }
        }
        assert_eq!(path, op.path, "{}", op.name);
        let tool = tool(op).unwrap_or_else(|error| panic!("{}: {}", op.name, error.text()));
        let input = &tool["inputSchema"];
        assert_eq!(
            input["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect::<BTreeSet<_>>(),
            required,
            "{}",
            op.name
        );
        assert_eq!(
            input["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<BTreeSet<_>>(),
            properties.keys().collect::<BTreeSet<_>>(),
            "{}",
            op.name
        );
        for (name, schema) in properties {
            assert_eq!(
                input["properties"][&name]["type"],
                resolve(&schema)["type"],
                "{}.{name}",
                op.name
            );
        }
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tools_list_advertises_http_arguments(app: Application) {
    let (status, reply) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let listed = reply["result"]["tools"].as_array().unwrap();
    let schema = |name| &listed.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"];
    for (name, required) in [
        ("instance-create", &["project"][..]),
        ("instance-mailpit-setup", &["instance"]),
        ("instance-database-add", &["instance", "database"]),
        ("instance-node-service-list", &["instance"]),
        (
            "instance-node-service-attach",
            &["instance", "process_id", "host_env_key", "port_env_key"],
        ),
        ("instance-node-service-detach", &["instance", "target"]),
        (
            "schedule-create",
            &["target_type", "name", "calendar", "command"],
        ),
        ("instance-websocket-add", &["instance", "app"]),
        ("instance-clone", &["instance", "node", "name", "domain"]),
        ("firewall-rule-list", &[]),
        ("firewall-audit", &["node"]),
        ("node-firewall-access-show", &["node"]),
        ("node-firewall-access-set", &["node", "access"]),
        ("node-ufw-retire", &["node"]),
        ("node-add", &["name", "wireguard_ip"]),
        ("database-query", &["database", "sql"]),
        ("env-update", &["instance", "key", "value"]),
        ("tool-list", &["node"]),
        ("tool-scan", &["node"]),
        ("tool-install", &["manager", "node", "package"]),
        ("tool-converge", &["node"]),
    ] {
        let fields: BTreeSet<_> = schema(name)["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(fields, required.iter().copied().collect(), "{name}");
    }
    // What else a create needs depends on `restricted`, which a tool's schema cannot say with `required`: its
    // descriptions do, and the Hub checks it.
    let create = &schema("instance-create")["properties"];
    for (argument, rule) in [
        ("node", "Required unless `restricted`"),
        ("name", "Required, but left out with `schedule_run_id`"),
        ("schedule_run_id", "Needs `restricted: true`"),
    ] {
        let description = create[argument]["description"].as_str().unwrap();
        assert!(description.contains(rule), "{argument}: {description}");
    }
    assert_eq!(create["restricted"]["default"], false);
    assert_eq!(create["schedule_run_id"]["format"], "uuid");
    let run = "00000000-0000-4000-8000-000000000000";
    for (arguments, refused) in [
        (json!({}), &["name", "node"][..]),
        (json!({"restricted": false, "node": "dev"}), &["name"]),
        (json!({"restricted": true}), &["name"]),
        (
            json!({"restricted": true, "name": "x", "node": "dev"}),
            &["node"],
        ),
        (
            json!({"restricted": true, "name": "x", "schedule_run_id": run}),
            &["name"],
        ),
        (
            json!({"node": "dev", "name": "x", "schedule_run_id": run}),
            &["schedule_run_id"],
        ),
    ] {
        let mut sent = arguments.clone();
        sent["project"] = json!("shop");
        let call = json!({"name": "instance-create", "arguments": sent});
        let (status, reply) = rpc(&app, "tools/call", call).await;
        assert_eq!(status, StatusCode::OK, "{arguments}: {reply}");
        assert_eq!(reply["result"]["isError"], true, "{arguments}: {reply}");
        let body = tool_body(&reply);
        let fields: BTreeSet<_> = body["error"]["details"]
            .as_object()
            .unwrap_or_else(|| panic!("{arguments}: {body}"))
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            fields,
            refused.iter().copied().collect(),
            "{arguments}: {body}"
        );
    }
    for (name, argument, kind) in [
        ("instance-create", "node", "string"),
        ("instance-create", "name", "string"),
        ("instance-create", "restricted", "boolean"),
        ("instance-create", "schedule_run_id", "string"),
        ("instance-show", "instance", "integer"),
        ("instance-database-add", "database", "string"),
        ("instance-database-add", "prefix", "string"),
        ("instance-database-add", "replace", "boolean"),
        ("instance-database-add", "network", "string"),
        ("instance-node-service-attach", "port", "integer"),
        ("schedule-create", "node", "string"),
        ("schedule-create", "working_directory", "string"),
        ("schedule-create", "user", "string"),
        ("project-schedule-create", "target_kind", "string"),
        ("project-schedule-update", "enabled", "boolean"),
        ("project-schedule-update", "concurrency", "string"),
        ("project-schedule-run", "idempotency_key", "string"),
        ("project-schedule-runs", "limit", "integer"),
        ("instance-websocket-add", "app", "string"),
        ("instance-clone", "node", "string"),
        ("firewall-rule-list", "node", "string"),
        ("firewall-audit", "node", "string"),
        ("node-firewall-access-show", "node", "string"),
        ("node-firewall-access-set", "access", "string"),
        ("firewall-rule-list", "managed", "boolean"),
        ("firewall-rule-list", "live", "boolean"),
        ("node-add", "wireguard_ip", "string"),
        ("instance-logs", "instance", "integer"),
        ("process-logs", "process", "integer"),
        ("node-show", "node", "string"),
        ("operation-show", "id", "string"),
        ("database-query", "database", "string"),
        ("github-app-install", "owner", "string"),
        ("activity-list", "include_reads", "boolean"),
        ("operation-list", "status", "string"),
    ] {
        assert_eq!(
            schema(name)["properties"][argument]["type"],
            kind,
            "{name}.{argument}"
        );
    }
    assert_eq!(
        schema("database-query")["properties"]["write"]["default"],
        false
    );
    assert_eq!(
        schema("database-update")["properties"]["body_database"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(
        schema("operation-show")["properties"]["id"]["format"],
        "uuid"
    );
    let update = &schema("process-update")["properties"];
    assert_eq!(update["ports"]["items"]["type"], "string");
    assert_eq!(update["tool"]["type"], json!(["string", "null"]));
    let install = &schema("tool-install")["properties"];
    assert_eq!(
        install["manager"]["enum"],
        json!([
            "apt",
            "release",
            "orbit",
            "agent",
            "brew",
            "brew-cask",
            "mas",
            "composer",
            "bun",
            "vp",
            "uv",
            "cargo",
            "pnpm",
            "npm"
        ])
    );
    assert_eq!(install["enabled"]["type"], "boolean");
    assert_eq!(
        schema("tool-update")["properties"]["enabled"]["type"],
        "boolean"
    );
    assert_eq!(schema("project-update")["additionalProperties"], true);
    for tool in ["project-create", "project-update"] {
        assert_eq!(
            schema(tool)["properties"]["mail"]["enum"],
            json!(["mailpit", "project"])
        );
    }
    let node = schema("tool-list")["required"][0].as_str().unwrap();
    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({"name": "tool-list", "arguments": {node: SERVING_NODE}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(tool_body(&reply)["data"], json!([]));
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tools_refuse_log_follow_before_dispatch(app: Application) {
    let (_, reply) = rpc(&app, "tools/list", json!({})).await;
    for (name, target) in [("instance-logs", "instance"), ("process-logs", "process")] {
        let tool = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert!(
            tool["description"]
                .as_str()
                .unwrap()
                .contains("HTTP API for follow=true")
        );
        // These targets do not exist. Reaching the HTTP handler would attempt to look them up.
        for follow in [json!(true), json!("true")] {
            let (status, reply) = rpc(
                &app,
                "tools/call",
                json!({"name": name, "arguments": {target: 1, "follow": follow}}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{name}");
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert_eq!(
                tool_body(&reply)["error"]["code"],
                "mcp.streaming_unsupported"
            );
        }
    }
}

#[tokio::test]
async fn a_tool_response_over_the_buffer_limit_is_an_error_result() {
    let body = Body::from_stream(
        stream::iter([
            Ok::<_, std::io::Error>(vec![b'x'; MAX_RESPONSE_BYTES]),
            Ok(vec![b'x']),
        ])
        .chain(stream::once(async {
            panic!("read past the MCP response limit")
        })),
    );
    let result = response_result(Response::new(body), false).await;
    let error = tool_body(&json!({"result": result}));
    assert_eq!(result["isError"], true);
    assert_eq!(error["error"]["code"], "mcp.response_too_large");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn teardown_tools_edit_steps_without_returning_commands(app: Application) {
    orbit_hub_test_support::project("shop").await;
    let secret = "teardown-command-secret";
    let (_, reply) = rpc(&app, "tools/list", json!({})).await;
    let tools = reply["result"]["tools"].as_array().unwrap();
    for (name, arguments) in [
        (
            "create",
            json!({"project": "shop", "name": "clean", "command": secret}),
        ),
        ("list", json!({"project": "shop"})),
        (
            "update",
            json!({"project": "shop", "step": "clean", "timeout_seconds": 18}),
        ),
        ("destroy", json!({"project": "shop", "step": "clean"})),
    ] {
        let tool = format!("instance-teardown-step-{name}");
        assert!(tools.iter().any(|entry| entry["name"] == tool), "{tool}");
        let (_, reply) = rpc(
            &app,
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
        )
        .await;
        assert_eq!(reply["result"]["isError"], false, "{tool}: {reply}");
        let body = tool_body(&reply);
        let step = if name == "list" {
            &body["data"][0]
        } else {
            &body["data"]
        };
        assert_eq!(step["name"], "clean");
        assert!(step.get("command").is_none());
    }
}

#[tokio::test]
async fn a_streaming_tool_response_is_refused_without_reading_it() {
    for content_type in [
        "application/x-ndjson",
        "application/ndjson",
        "Text/Event-Stream; charset=utf-8",
    ] {
        let stream = stream::poll_fn(|_| -> std::task::Poll<Option<std::io::Result<String>>> {
            panic!("polled a streaming MCP response");
        });
        let response = Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from_stream(stream))
            .unwrap();
        let result = response_result(response, false).await;
        let error = tool_body(&json!({"result": result}));
        assert_eq!(result["isError"], true);
        assert_eq!(error["error"]["code"], "mcp.streaming_unsupported");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn http_only_operations_refuse_tool_calls(app: Application) {
    let (status, list) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let listed: BTreeSet<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(listed.contains("hub-status"), "{listed:?}");
    // Polling a started Operation, `conn.session_hold` included, stays a tool.
    assert!(listed.contains("operation-show"), "{listed:?}");
    // Secret-bearing answers (session bearers, tokens, credentials) never reach a model.
    for name in [
        "github-app-adopt",
        "github-token",
        "seed-archive-create",
        "database-import",
        "mcp-tools",
        "conn-environment-session",
        "conn-environment-register",
        "conn-environment-unregister",
        "realtime-auth",
        "node-credentials",
        "instance-exec",
        "schedule-run-complete",
        "schedule-run-publish",
        "schedule-run-repair",
    ] {
        let op = api::catalogue()
            .iter()
            .find(|op| op.name.replace(':', "-") == name)
            .unwrap();
        assert!(!op.tool, "{name}");
        assert!(!listed.contains(name), "{name} is listed as an MCP tool");
        let (status, reply) = rpc(&app, "tools/call", json!({"name": name})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(reply["error"]["code"], -32602, "{name}");
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_schedule_and_dev_deploy_step_tools_omit_commands(app: Application) {
    record_serving().await;
    orbit_hub_test_support::instance_on(
        SERVING_NODE,
        "shop",
        "laravel-app",
        crate::db::instances::status::ACTIVE,
    )
    .await;

    let spec =
        json!({"command": "echo test-only-secret", "calendar": "daily", "timeout_seconds": 30});
    let calls = [
        (
            "project-schedule-create",
            json!({
                "name": "daily", "environments": ["development"], "spec": spec
            }),
            json!("daily"),
        ),
        ("project-schedule-list", json!({}), json!("daily")),
        (
            "project-schedule-show",
            json!({"schedule": "daily"}),
            json!("daily"),
        ),
        (
            "project-schedule-disable",
            json!({"schedule": "daily"}),
            json!("daily"),
        ),
        (
            "project-schedule-enable",
            json!({"schedule": "daily"}),
            json!("daily"),
        ),
        (
            "project-schedule-update",
            json!({
                "schedule": "daily", "name": "nightly", "environments": ["production"], "spec": spec
            }),
            json!("nightly"),
        ),
        (
            "project-schedule-destroy",
            json!({"schedule": "nightly"}),
            json!("nightly"),
        ),
        (
            "project-schedule-create",
            json!({
                "name": "upgrade", "target_kind": "workflow", "spec": {
                    "calendar": "daily", "workflow": "upgrade",
                    "inputs": {"note": "password=test-only-secret"}
                }
            }),
            json!("upgrade"),
        ),
        (
            "project-schedule-show",
            json!({"schedule": "upgrade"}),
            json!("upgrade"),
        ),
        (
            "project-schedule-destroy",
            json!({"schedule": "upgrade"}),
            json!("upgrade"),
        ),
        (
            "project-dev-deploy-step-create",
            json!({
                "name": "build", "command": "echo test-only-secret", "inputs": ["apps/web/"]
            }),
            json!("build"),
        ),
        ("project-dev-deploy-step-list", json!({}), json!("build")),
        (
            "project-dev-deploy-step-update",
            json!({
                "step": "build", "inputs": ["apps/api/"]
            }),
            json!("build"),
        ),
        (
            "project-dev-deploy-step-destroy",
            json!({"step": "build"}),
            json!("build"),
        ),
    ];
    for (name, mut arguments, expected_name) in calls {
        arguments["project"] = json!("shop");
        let (status, reply) = rpc(
            &app,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {reply}");
        assert_eq!(reply["result"]["isError"], false, "{name}: {reply}");
        let body = tool_body(&reply);
        let data = &body["data"];
        let item = if data.is_array() { &data[0] } else { data };
        assert_eq!(item["name"], expected_name, "{name}: {body}");
        assert!(item.get("command").is_none(), "{name}");
        assert!(item["spec"].get("command").is_none(), "{name}");
        assert!(!reply.to_string().contains("test-only-secret"), "{name}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn github_token_keeps_its_required_query_in_openapi(app: Application) {
    let route = api::catalogue()
        .iter()
        .find(|op| op.name == "github:token")
        .unwrap();
    let input = route_input(route).unwrap();
    assert_eq!(input.query, ["project"]);
    let schema = (input.schema)();
    assert_eq!(schema["required"], json!(["project"]));
    assert_eq!(schema["properties"]["project"]["type"], "string");

    let (status, reply) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(
        reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"] != "github-token")
    );
}

/// One success, one validation refusal and one missing record, by route and by tool name: the same status, envelope and
/// messages on both transports.
#[laravel::test(app = crate::app::testing_mcp)]
async fn api_mcp_contracts(app: Application) {
    let (status, reply) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let listed: BTreeSet<&str> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();

    for (method, uri, name, input, expected, code) in [
        (
            Method::GET,
            "/api/v1/nodes",
            "node-list",
            json!({}),
            200,
            None,
        ),
        (
            Method::POST,
            "/api/v1/projects",
            "project-create",
            json!({"slug": "Not A Slug", "type": "unknown"}),
            422,
            Some("validation.failed"),
        ),
        (
            Method::GET,
            "/api/v1/nodes/missing",
            "node-show",
            json!({"node": "missing"}),
            404,
            Some("not_found"),
        ),
    ] {
        assert!(listed.contains(name), "{name}");
        let mut request = app.request(method.clone(), uri).with_ip(SERVING_IP);
        if method == Method::POST {
            request = request.json(input.clone());
        }
        let response = request.await;
        assert_eq!(response.status().as_u16(), expected, "{name}");
        let http: Value = response.json();
        let (status, reply) = rpc(
            &app,
            "tools/call",
            json!({"name": name, "arguments": input}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {reply}");
        assert_eq!(reply["result"]["isError"], code.is_some(), "{name}");
        let tool = tool_body(&reply);
        let Some(code) = code else {
            assert_eq!(http["data"][0]["name"], SERVING_NODE, "{http}");
            assert_eq!(tool["data"], http["data"], "{name}");
            continue;
        };
        assert_eq!(http["error"]["code"], code, "{http}");
        assert_eq!(tool["status"], expected, "{tool}");
        assert_eq!(tool["error"], http["error"], "{name}");
        if code == "validation.failed" {
            for field in ["slug", "type"] {
                assert!(http["error"]["details"][field].is_array(), "{http}");
            }
        }
    }

    for (method, uri, expected, code) in [
        (Method::GET, "/api/v1/nope", 404, "not_found"),
        (Method::PUT, "/api/v1/nodes", 405, "method_not_allowed"),
    ] {
        let response = app.request(method, uri).with_ip(SERVING_IP).await;
        assert_eq!(response.status().as_u16(), expected, "{uri}");
        let body: Value = response.json();
        assert_eq!(body["error"]["code"], code, "{uri}: {body}");
    }
    let (status, reply) = rpc(&app, "tools/call", json!({"name": "node-nope"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
}

#[laravel::test(app = crate::app::testing)]
async fn unknown_peer_cannot_use_mcp_even_with_forwarded_identity(app: Application) {
    record_serving().await;
    let response = app
        .post("/mcp")
        .with_ip([192, 0, 2, 31])
        .header("x-forwarded-for", SERVING_IP.to_string())
        .json(tool_request("node-list", json!({})))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(body["error"]["code"], "peer.identity_unknown");
}

#[laravel::test(app = crate::app::testing)]
async fn a_refused_operation_show_keeps_its_activity_target(app: Application) {
    let id = uuid::Uuid::new_v4().to_string();
    let response = app
        .post("/mcp")
        .with_ip([192, 0, 2, 31])
        .json(tool_request("operation-show", json!({"id": id})))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let rows = activities::list(
        &Filter {
            request_id: response.header("x-orbit-request-id"),
            ..Filter::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.command, "operation:show");
    assert_eq!(row.target_type.as_deref(), Some("operation"));
    assert_eq!(row.target_id.as_deref(), Some(id.as_str()));
    assert_eq!(row.properties["path"], format!("/api/v1/operations/{id}"));
}

#[laravel::test(app = crate::app::testing)]
async fn a_large_refused_tool_call_keeps_activity_without_arguments(app: Application) {
    let response = app
        .post("/mcp")
        .with_ip([192, 0, 2, 31])
        .json(tool_request(
            "github-app-install",
            json!({"name": "x".repeat(65_536)}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let rows = activities::list(
        &Filter {
            request_id: response.header("x-orbit-request-id"),
            ..Filter::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].command, "github:app:install");
    assert_eq!(rows[0].error_code.as_deref(), Some("peer.identity_unknown"));
    assert!(rows[0].properties["input"].is_null());
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tool_calls_keep_the_http_activity_policy_and_request_id(app: Application) {
    record_serving().await;
    let request_id = "4e4b9545-f4ab-4deb-bd64-08556108067d";
    let args = json!({"name": "worker", "owner": "example", "hub_url": "an-internal-url"});
    let response = app
        .post("/mcp")
        .header("x-orbit-request-id", request_id)
        .json(tool_request("github-app-install", args))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.header("x-orbit-request-id"), Some(request_id));
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(tool_body(&reply)["error"]["code"], "validation.failed");

    let rows = activities::list(
        &Filter {
            request_id: Some(request_id),
            ..Filter::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.command, "github:app:install");
    assert_eq!(row.caller_node.as_deref(), Some(SERVING_NODE));
    assert_eq!(
        row.caller_ip.as_deref(),
        Some(SERVING_IP.to_string().as_str())
    );
    assert_eq!(row.message, None);
    assert_eq!(
        row.properties,
        json!({
            "method": "POST", "path": "/api/v1/github/app/install",
            "query": {}, "input": {"name": "worker", "owner": "example"},
        })
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn hub_auto_release_tools_use_the_http_controls(app: Application) {
    let (_, reply) = rpc(
        &app,
        "tools/call",
        json!({"name": "hub-auto-release-enable", "arguments": {}}),
    )
    .await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(tool_body(&reply)["data"]["enabled"], true);
    let (_, reply) = rpc(
        &app,
        "tools/call",
        json!({"name": "hub-auto-release-status", "arguments": {}}),
    )
    .await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(tool_body(&reply)["data"]["enabled"], true);
}

#[test]
fn hub_release_deploy_mcp_result_exposes_operation_uuid_and_poll_interval() {
    let op_id = "8e6c2b47-98b5-4a34-9f36-1d82f506253c";
    let body = json!({
        "data": {
            "id": 7,
            "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "outcome": "queued",
            "phases": {
                "run": {
                    "operation_id": op_id,
                    "status": "queued"
                }
            }
        },
        "meta": {"request_id": "req-1"}
    })
    .to_string();
    let result = super::api_result(StatusCode::ACCEPTED, body.as_bytes(), false);
    assert_eq!(result["isError"], false);
    let parsed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["operation"]["id"], op_id);
    assert_eq!(parsed["operation"]["status"], "queued");
    assert_eq!(parsed["poll"]["tool"], "operation-show");
    assert_eq!(parsed["poll"]["after_seconds"], 2);
    assert_eq!(parsed["release"]["id"], 7);
    assert_eq!(parsed["meta"]["request_id"], "req-1");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_pool_expand_mcp_tool_lists_schema_and_dispatches_operation(app: Application) {
    let (status, reply) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let tool = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "node-pool-expand")
        .expect("node-pool-expand tool listed");
    assert_eq!(tool["inputSchema"]["required"], json!(["node", "size"]));
    assert!(tool["inputSchema"]["properties"].get("pool").is_some());

    // Calling against an unknown node surfaces the Hub 404 error cleanly through MCP.
    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({
            "name": "node-pool-expand",
            "arguments": {"node": "no-such-node", "size": 5_368_709_120_u64}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(tool_body(&reply)["status"], 404);

    // Calling with a size below 1 GiB surfaces 422 validation.failed through MCP.
    let (status, reply) = rpc(
        &app,
        "tools/call",
        json!({
            "name": "node-pool-expand",
            "arguments": {"node": "no-such-node", "size": 512_u64}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(tool_body(&reply)["status"], 422);
}

/// `project:destination:resolve` through the Hub's real router: the definition's registration and read-only MCP
/// tool, HTTP and MCP parity, admission ahead of the lookup, and Activity that keeps neither `environment_id` nor
/// `path`. Every fixture is synthetic and in memory; no node answers.
mod project_destination {
    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;
    use orbit_hub_operations::{ProjectDestination, project_destination_resolve as defined};
    use orbit_hub_shared_operations::{NOT_FOUND, Reply};
    use serde_json::{Value, json};

    use crate::api::tests::{
        HubRequests, SERVING_NODE, instance_on, operation_count, record_serving,
    };
    use crate::db::{self, activities, conn as cdb, instances as idb};

    const ADMIN_IP: [u8; 4] = [10, 44, 0, 31];
    const ADMIN: &str = "admin";
    const DEV_PEER_IP: [u8; 4] = [10, 44, 0, 32];
    const DEV_PEER: &str = "dev-peer";
    const NO_GRANT_IP: [u8; 4] = [10, 44, 0, 33];
    const STRANGER_IP: [u8; 4] = [192, 0, 2, 41];
    const PATH: &str = "/api/v1/project-destinations/resolve";

    async fn peer(node: &str, ip: &str, grants: &[&str]) {
        let now = Utc::now();
        assert!(
            db::access::insert_operator_node(node, ip, "macos", now)
                .await
                .unwrap()
        );
        for grant in grants {
            assert!(db::access::add_grant(node, grant, now).await.unwrap());
        }
    }

    /// Two active Instances on `dev` holding `env-ludix` and `env-other`, and the peers. Answers the Instance IDs.
    async fn fixture() -> (i64, i64) {
        record_serving().await;
        db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        peer(ADMIN, "10.44.0.31", &[SERVING_NODE]).await;
        peer(DEV_PEER, "10.44.0.32", &["dev"]).await;
        peer("no-grant", "10.44.0.33", &[]).await;
        let mut ids = Vec::new();
        for (slug, environment) in [("ludix", "env-ludix"), ("other", "env-other")] {
            let id = instance_on("dev", slug, "laravel-app", idb::status::ACTIVE).await;
            cdb::reserve(id, "dev", "10.0.0.9", (7000, 7999), Utc::now())
                .await
                .unwrap()
                .unwrap();
            cdb::set_environment_id(id, environment, Utc::now())
                .await
                .unwrap();
            ids.push(id);
        }
        (ids[0], ids[1])
    }

    struct Http {
        status: StatusCode,
        json: Value,
        bytes: Vec<u8>,
        request_id: String,
    }

    async fn get(app: &Application, uri: &str, ip: [u8; 4], headers: &[(&str, &str)]) -> Http {
        let mut request = app.request(Method::GET, uri).with_ip(ip);
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        let response = request.await;
        let text = response.text();
        Http {
            status: response.status(),
            request_id: response
                .header(crate::api::audit::REQUEST_ID_HEADER)
                .expect("every answer carries its request ID")
                .to_owned(),
            json: serde_json::from_str(&text).unwrap_or(Value::Null),
            bytes: text.into_bytes(),
        }
    }

    fn uri(environment: &str, path: &str) -> String {
        format!("{PATH}?environment_id={environment}&path={path}")
    }

    async fn tool_call(app: &Application, ip: [u8; 4], arguments: Value) -> (bool, Value) {
        let reply: Value = app
            .post("/mcp")
            .with_ip(ip)
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": "project-destination-resolve", "arguments": arguments}}))
            .await
            .json();
        let result = &reply["result"];
        (
            result["isError"]
                .as_bool()
                .unwrap_or_else(|| panic!("a tool result: {reply}")),
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        )
    }

    /// The registered route is the definition's, an audited read and a read-only MCP tool with two required arguments.
    #[laravel::test(app = crate::app::testing_mcp)]
    async fn registered_as_defined_and_listed_read_only(app: Application) {
        let catalogue = crate::api::catalogue();
        let registered = catalogue
            .iter()
            .find(|op| op.name == defined::OPERATION.name)
            .expect("project:destination:resolve is registered");
        assert_eq!(
            (registered.method.as_str(), registered.path.as_str()),
            ("GET", PATH)
        );
        assert!(registered.tool && registered.audit() && registered.extension.is_none());
        assert_eq!(
            crate::access::scope(&Method::GET, PATH, &[]),
            crate::access::Scope::Collection
        );

        record_serving().await;
        peer(ADMIN, "10.44.0.31", &[SERVING_NODE]).await;
        let reply: Value = app
            .post("/mcp")
            .with_ip(ADMIN_IP)
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
            .await
            .json();
        let tool = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "project-destination-resolve")
            .expect("listed");
        assert_eq!(
            tool["inputSchema"]["required"],
            json!(["environment_id", "path"]),
            "{tool}"
        );
        for argument in ["environment_id", "path"] {
            assert_eq!(
                tool["inputSchema"]["properties"][argument]["type"],
                "string"
            );
        }
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            tool["annotations"],
            json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})
        );
    }

    /// HTTP and MCP answer alike: the destination the shared decoder reads, and the same 404 for every miss.
    #[laravel::test(app = crate::app::testing_mcp)]
    async fn answers_alike_over_http_and_mcp(app: Application) {
        let (ludix, other) = fixture().await;
        let project = |slug: &str| {
            let slug = slug.to_owned();
            async move { db::projects::get_project(&slug).await.unwrap().unwrap().id }
        };
        for (environment, slug, id) in
            [("env-ludix", "ludix", ludix), ("env-other", "other", other)]
        {
            let path = "/srv/workspace/app/Models";
            let answer = get(&app, &uri(environment, path), DEV_PEER_IP, &[]).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json);
            let expected = ProjectDestination {
                project_id: project(slug).await,
                project_slug: slug.into(),
                instance_id: id,
                effective_root: Some("public".into()),
            };
            assert_eq!(
                defined::decode(200, &answer.bytes).unwrap(),
                Reply::Answer(expected)
            );
            let (error, text) = tool_call(
                &app,
                ADMIN_IP,
                json!({"environment_id": environment, "path": path}),
            )
            .await;
            assert!(!error, "{text}");
            assert_eq!(text, answer.json);
        }

        let unknown = get(&app, &uri("env-absent", "/srv/workspace"), DEV_PEER_IP, &[]).await;
        for miss in [
            uri("env-ludix", "/etc/passwd"),
            uri("env-ludix", "/srv/workspace/../etc"),
        ] {
            let refused = get(&app, &miss, DEV_PEER_IP, &[]).await;
            assert_eq!(refused.status, StatusCode::NOT_FOUND, "{miss}");
            assert_eq!(refused.json, unknown.json, "{miss}");
            assert!(matches!(
                defined::decode(404, &refused.bytes),
                Ok(Reply::Refusal(code, _)) if *code == NOT_FOUND
            ));
        }
        let (error, text) = tool_call(
            &app,
            ADMIN_IP,
            json!({"environment_id": "env-ludix", "path": "/srv/workspace/../etc"}),
        )
        .await;
        assert!(error);
        assert_eq!(
            (&text["status"], &text["error"]),
            (&json!(404), &unknown.json["error"])
        );
        let (error, text) = tool_call(&app, ADMIN_IP, json!({"environment_id": "env-ludix"})).await;
        assert!(error);
        assert_eq!(text["error"]["code"], "validation.failed");
        assert_eq!(operation_count().await, 0, "no Operation, no wake");
    }

    /// The ordinary admission refusals stay on and come before `environment_id` and `path` are read.
    #[laravel::test(app = crate::app::testing_mcp)]
    async fn admission_refuses_before_the_lookup(app: Application) {
        fixture().await;
        let stranger = get(&app, &uri("env-ludix", "/srv/workspace"), STRANGER_IP, &[]).await;
        assert_eq!(
            (stranger.status, stranger.json["error"]["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("peer.identity_unknown"))
        );
        for asked in [uri("env-ludix", "/srv/workspace"), PATH.to_owned()] {
            let none = get(&app, &asked, NO_GRANT_IP, &[]).await;
            assert_eq!(
                (none.status, none.json["error"]["code"].as_str()),
                (StatusCode::FORBIDDEN, Some("node_access.required")),
                "{asked}"
            );
        }
        let cross = get(
            &app,
            &uri("env-ludix", "/srv/workspace"),
            DEV_PEER_IP,
            &[
                ("sec-fetch-site", "cross-site"),
                ("origin", "https://evil.test"),
            ],
        )
        .await;
        assert_eq!(
            (cross.status, cross.json["error"]["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("peer.origin_forbidden"))
        );
    }

    /// Activity: the literal path and neither the environment nor the queried path; one successful read per 60
    /// seconds per command, caller and path; every refusal recorded with its code.
    #[laravel::test(app = crate::app::testing_mcp)]
    async fn activity_keeps_neither_environment_nor_path(app: Application) {
        fixture().await;
        let first = get(
            &app,
            &uri("env-ludix", "/srv/workspace/secretdir"),
            DEV_PEER_IP,
            &[],
        )
        .await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.json);
        let second = get(
            &app,
            &uri("env-other", "/srv/workspace/secretdir"),
            DEV_PEER_IP,
            &[],
        )
        .await;
        assert_eq!(second.status, StatusCode::OK, "{}", second.json);
        let miss = get(&app, &uri("env-secret", "/srv/workspace"), DEV_PEER_IP, &[]).await;
        assert_eq!(miss.status, StatusCode::NOT_FOUND);
        let invalid = get(
            &app,
            &format!("{PATH}?environment_id=env-secret"),
            DEV_PEER_IP,
            &[],
        )
        .await;
        assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);

        let rows = activities::list(
            &activities::Filter {
                command: Some(defined::OPERATION.name),
                caller_node: Some(DEV_PEER),
                include_reads: true,
                ..activities::Filter::default()
            },
            10,
        )
        .await
        .unwrap();
        let mut seen: Vec<(&str, Option<&str>, &str)> = rows
            .iter()
            .map(|row| {
                (
                    row.status.as_str(),
                    row.error_code.as_deref(),
                    row.request_id.as_str(),
                )
            })
            .collect();
        seen.reverse();
        assert_eq!(
            seen,
            [
                ("succeeded", None, first.request_id.as_str()),
                ("failed", Some("not_found"), miss.request_id.as_str()),
                (
                    "failed",
                    Some("validation.failed"),
                    invalid.request_id.as_str()
                ),
            ],
            "the second success shares the first's sample window"
        );
        for row in &rows {
            assert_eq!(row.properties["method"], "GET");
            assert_eq!(row.properties["path"], PATH);
            assert_eq!(row.properties["query"], json!({}));
            let stored = serde_json::to_string(&(&row.properties, &row.message)).unwrap();
            for secret in ["env-", "secretdir", "/srv/workspace"] {
                assert!(!stored.contains(secret), "{stored}");
            }
        }
    }
}

fn testing_mcp_with_agent() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = testing_mcp_with_agent)]
async fn node_role_relocate_tool_refuses_hub_before_any_operation(app: Application) {
    use chrono::Utc;

    use crate::db;

    let state = crate::api::tests::state(&app).await;
    let agent = state.bus.agent().unwrap();
    let now = Utc::now();
    for (name, host) in [("hub-src", "10.0.0.40"), ("hub-dst", "10.0.0.41")] {
        db::insert_node(name, host, &[], now).await.unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_heartbeat(name, now).await.unwrap();
    }
    db::set_role("hub-src", "hub", "active", now).await.unwrap();
    let operations = || async {
        db::list_operations(&db::OperationFilter::default(), 100)
            .await
            .unwrap()
            .len()
    };
    for force in [false, true] {
        let before = operations().await;
        let runs = agent.runs().len();
        let (status, reply) = rpc(
            &app,
            "tools/call",
            json!({
                "name": "node-role-relocate",
                "arguments": {"node": "hub-dst", "role": "hub", "force": force}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["result"]["isError"], true, "force {force}: {reply}");
        let body = tool_body(&reply);
        assert_eq!(body["status"], 422, "force {force}: {body}");
        assert_eq!(body["error"]["code"], "validation.failed", "{body}");
        assert_eq!(
            body["error"]["details"]["role"],
            json!([
                "Role [hub] cannot be relocated; relocatable roles are websocket, ingress, app-dev, app-prod, database, nats, bus, vpn, dns."
            ]),
            "{body}"
        );
        assert_eq!(operations().await, before, "force {force}");
        assert_eq!(agent.runs().len(), runs, "force {force}");
    }
    assert_eq!(
        db::get_role("hub-src", "hub")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert!(db::list_roles("hub-dst").await.unwrap().is_empty());
}

const RUN_SECRET: &str = "synthetic-run-secret";

fn testing_mcp_with_leaking_agent() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| {
            Err(orbit_proto::ActionError::coded(
                "schedule.failed",
                format!("echo {RUN_SECRET} and API_TOKEN={RUN_SECRET}"),
            ))
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// `project-schedule-run` starts a run, and `project-schedule-runs` pages through it and the node's reports, newest
/// first, without the command.
#[laravel::test(app = testing_mcp_with_leaking_agent)]
async fn project_schedule_run_tools_start_and_list_runs(app: Application) {
    use crate::db::{self, schedules as sdb};
    use chrono::{DateTime, Utc};

    record_serving().await;
    let state = api::tests::state(&app).await;
    let agent = state.bus.agent().unwrap().clone();
    orbit_hub_test_support::online_node(&agent, "dev", &["app-dev"]).await;
    let instance = orbit_hub_test_support::instance_on(
        "dev",
        "shop",
        "laravel-app",
        db::instances::status::ACTIVE,
    )
    .await;
    let tool = async |name: &str, mut arguments: Value| {
        arguments["project"] = json!("shop");
        if name != "project-schedule-create" {
            arguments["schedule"] = json!("daily");
        }
        let call = json!({"name": name, "arguments": arguments});
        let (status, reply) = rpc(&app, "tools/call", call).await;
        assert_eq!(status, StatusCode::OK, "{name}: {reply}");
        assert!(!reply.to_string().contains(RUN_SECRET), "{name}: {reply}");
        tool_body(&reply)
    };
    let command = format!("echo {RUN_SECRET}");
    let created = tool(
        "project-schedule-create",
        json!({"name": "daily", "environments": ["development"],
               "spec": {"command": command, "calendar": "daily", "timeout_seconds": 30}}),
    )
    .await;
    assert_eq!(created["data"]["name"], "daily", "{created}");
    let refused = tool("project-schedule-run", json!({})).await;
    assert_eq!(refused["error"]["code"], "schedule.target_unavailable");

    let now = Utc::now();
    let schedule = sdb::Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        instance_id: Some(instance),
        node: None,
        working_directory: None,
        user: None,
        project_schedule_id: created["data"]["id"].as_str().map(str::to_owned),
        name: "daily".into(),
        calendar: "daily".into(),
        command,
        timeout_seconds: 30,
        desired_timer_state: sdb::desired::ENABLED.into(),
        status: sdb::status::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        created_at: now,
        updated_at: now,
        last_run: Default::default(),
    };
    sdb::save(&schedule).await.unwrap();
    let started = tool("project-schedule-run", json!({"idempotency_key": "k"})).await;
    let operation = &started["data"]["runs"][0]["operation_id"];
    api::tests::finished(&state, operation.as_str().unwrap()).await;
    for end in [1_765_000_000, 1_765_000_060] {
        let report = orbit_proto::ScheduleRun {
            instance_id: Some(instance.unsigned_abs()),
            schedule_id: schedule.id.clone(),
            started_at: DateTime::from_timestamp(end - 50, 0),
            trigger: Some(orbit_proto::ScheduleRunTrigger::Timer),
            finished_at: DateTime::from_timestamp(end, 0).unwrap(),
            status: orbit_proto::ScheduleRunStatus::Error,
            result: "exit-code".into(),
            exit_code: Some(1),
            timer_state: None,
        };
        let payload = serde_json::to_vec(&report).unwrap();
        for _ in 0..2 {
            assert!(crate::schedule_runs::answer("dev", &payload).await.ok);
        }
    }

    let first = tool("project-schedule-runs", json!({"limit": 2})).await;
    let cursor = &first["meta"]["next_cursor"];
    let rest = tool(
        "project-schedule-runs",
        json!({"limit": 2, "cursor": cursor}),
    )
    .await;
    assert_eq!(rest["meta"]["next_cursor"], Value::Null, "{rest}");
    let mut runs = first["data"].as_array().unwrap().clone();
    runs.extend(rest["data"].as_array().unwrap().clone());
    let seen: Vec<_> = runs
        .iter()
        .map(|run| (&run["trigger"], &run["operation_id"], &run["status"]))
        .collect();
    let (scheduled, manual) = (json!("scheduled"), json!("manual"));
    let failed = json!("failed");
    assert_eq!(
        seen,
        [
            (&manual, operation, &failed),
            (&scheduled, &Value::Null, &failed),
            (&scheduled, &Value::Null, &failed),
        ]
    );
    assert!(runs[1]["finished_at"].as_str() > runs[2]["finished_at"].as_str());
    assert_eq!(runs[2]["started_at"], "2025-12-06T05:45:50Z");
    assert_eq!(runs[2]["finished_at"], "2025-12-06T05:46:40Z");
    assert!(runs[0]["error"].as_str().unwrap().contains("[REDACTED]"));
    for run in &runs {
        assert_eq!(run["schedule_id"], schedule.id.as_str());
        assert_eq!(run["task_id"], Value::Null);
        assert_eq!(run["workflow_run_id"], Value::Null);
    }
}

/// `project:sync` through the Hub's real router: admission needs only an authenticated peer, and the in-process MCP
/// caller (which `/mcp` admits only with Hub authority) gets exactly the snapshot the same peer reads over HTTP,
/// filtered by its own node and grants: Hub authority reaches every Project but no other node's environment.
mod project_sync {
    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;
    use serde_json::{Value, json};

    use crate::api::tests::{HubRequests, SERVING_NODE, instance_on, record_serving};
    use crate::db::{self, conn as cdb, thread_filings as fdb};

    const PATH: &str = "/api/v1/project-sync";
    const DEV_ADMIN_IP: [u8; 4] = [10, 44, 0, 42];
    const ADMIN_IP: [u8; 4] = [10, 44, 0, 43];
    const NO_GRANT_IP: [u8; 4] = [10, 44, 0, 44];

    async fn fixture() {
        record_serving().await;
        let now = Utc::now();
        for (node, ip) in [("dev", "10.0.0.9"), ("far", "10.0.0.10")] {
            db::insert_node(node, ip, &["app-dev".into()], now)
                .await
                .unwrap();
        }
        for (node, ip, grants) in [
            ("dev-admin", "10.44.0.42", &[SERVING_NODE, "dev"][..]),
            ("admin", "10.44.0.43", &[SERVING_NODE][..]),
            ("no-grant", "10.44.0.44", &[][..]),
        ] {
            assert!(
                db::access::insert_operator_node(node, ip, "macos", now)
                    .await
                    .unwrap()
            );
            for grant in grants {
                assert!(db::access::add_grant(node, grant, now).await.unwrap());
            }
        }
        for (node, slug, environment) in
            [("dev", "ludix", "env-ludix"), ("far", "other", "env-far")]
        {
            let id = instance_on(node, slug, "laravel-app", "active").await;
            cdb::reserve(id, node, "10.0.0.9", (7000, 7999), now)
                .await
                .unwrap()
                .unwrap();
            cdb::set_environment_id(id, environment, now).await.unwrap();
            let project = db::projects::get_project(slug).await.unwrap().unwrap().id;
            fdb::put(environment, "t1", project, now).await.unwrap();
        }
    }

    async fn http(app: &Application, ip: [u8; 4]) -> Value {
        let response = app.request(Method::GET, PATH).with_ip(ip).await;
        assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
        response.json()
    }

    async fn tool(app: &Application, ip: [u8; 4]) -> Value {
        let reply: Value = app
            .post("/mcp")
            .with_ip(ip)
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": "project-sync", "arguments": {}}}))
            .await
            .json();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[laravel::test(app = crate::app::testing_mcp)]
    async fn project_sync_filters_mcp_callers_as_http_callers(app: Application) {
        assert_eq!(
            crate::access::scope(&Method::GET, PATH, &[]),
            crate::access::Scope::Peer
        );
        fixture().await;
        let over_http = http(&app, DEV_ADMIN_IP).await;
        assert_eq!(over_http["data"]["environments"], json!(["env-ludix"]));
        assert_eq!(over_http["data"]["filings"].as_array().unwrap().len(), 1);
        assert_eq!(
            over_http["data"]["filings"][0]["environment_id"],
            "env-ludix"
        );
        assert_eq!(over_http["data"]["projects"].as_array().unwrap().len(), 2);
        assert_eq!(tool(&app, DEV_ADMIN_IP).await, over_http);

        let admin = http(&app, ADMIN_IP).await;
        assert_eq!(admin["data"]["environments"], json!([]));
        assert_eq!(admin["data"]["filings"], json!([]));
        assert_eq!(admin["data"]["projects"].as_array().unwrap().len(), 2);
        assert_eq!(tool(&app, ADMIN_IP).await, admin);

        let none = http(&app, NO_GRANT_IP).await;
        for key in ["environments", "projects", "filings"] {
            assert_eq!(none["data"][key], json!([]), "{none}");
        }
    }
}

/// The size of a whole `firewall-audit` reply in each form it is served in.
mod firewall_audit {
    use orbit_proto::firewall::PolicyMode;
    use orbit_proto::firewall::audit::{
        Audit, Flow, FlowPath, Flows, Grant, Listener, MAX_REPLY_BYTES, Protocol, PublishedPort,
        RuleCounter, Section, WireguardPorts,
    };

    use super::*;

    const NODE: &str = "a-node-with-the-longest-name-the-hub-takes-0123456789-012345678";

    fn numbered<T>(count: u16, entry: impl Fn(u16) -> T) -> Section<T> {
        Section::ok((1..=count).map(entry).collect(), false)
    }

    /// A busy shared host with short names: 400 operator rules, both flow sets full, and every other list at its cap.
    fn ordinary() -> Audit {
        Audit {
            mode: Some(PolicyMode::Coexist),
            rules: numbered(800, |n| RuleCounter {
                chain: if n % 2 == 0 { "input" } else { "forward" }.into(),
                comment: format!("orbit:rule-{}", n.div_ceil(2)),
                packets: Some(u64::from(n) * 1000),
            }),
            flows: Flows {
                section: numbered(2048, |n| Flow {
                    source: [10, 44, (n / 250) as u8, (n % 250) as u8].into(),
                    destination: [10, 44, 0, 5].into(),
                    port: 10_000 + n,
                    protocol: Protocol::Tcp,
                    interface: "orbit".into(),
                    path: if n % 2 == 0 {
                        FlowPath::Host
                    } else {
                        FlowPath::Docker
                    },
                    new_state_packets: u64::from(n),
                    last_seen: "2026-12-28T10:00:00Z".parse().unwrap(),
                }),
                observed_since: Some("2026-12-01T08:00:00Z".parse().unwrap()),
                full: true,
            },
            listeners: numbered(512, |n| Listener {
                protocol: Protocol::Tcp,
                address: "10.44.0.5".parse().unwrap(),
                port: 20_000 + n,
                process: Some("web-server".into()),
            }),
            docker_ports: numbered(512, |n| PublishedPort {
                name: format!("service-{n}"),
                image: format!("registry.example/team/service-{n}:2026.12"),
                host_address: "10.44.0.5".parse().unwrap(),
                host_port: 30_000 + n,
                container_port: 8080,
                protocol: Protocol::Tcp,
            }),
            ufw_rules: numbered(512, |n| {
                format!(
                    "[{n:3}] {}/tcp                  ALLOW IN    10.44.0.0/16",
                    40_000 + n
                )
            }),
            grants: Some(numbered(64, |n| Grant {
                interface: "orbit".into(),
                source: [10, 44, 0, 6].into(),
                destination: [10, 44, 0, 5].into(),
                port: 50_000 + n,
                until: Some("2026-12-28T10:00:00Z".parse().unwrap()),
            })),
            wireguard_ports: WireguardPorts::Admitted(vec![51820, 41641]),
        }
    }

    /// Every text as long as the node sends it, of characters that JSON escapes, and more entries than any cap.
    fn escaped() -> Audit {
        let long = "\"\\".repeat(128);
        let mut audit = ordinary();
        audit.grants = Some(numbered(4096, |_| Grant {
            interface: "wireguard-iface".into(),
            source: [255; 4].into(),
            destination: [255; 4].into(),
            port: u16::MAX,
            until: Some("2026-12-28T10:00:00Z".parse().unwrap()),
        }));
        audit.rules = numbered(4096, |_| RuleCounter {
            chain: long.clone(),
            comment: long.clone(),
            packets: Some(u64::MAX),
        });
        for flow in audit.flows.section.items.as_mut().unwrap() {
            (flow.source, flow.destination) = ([255; 4].into(), [255; 4].into());
            (flow.interface, flow.new_state_packets) = ("wireguard-iface".into(), u64::MAX);
        }
        for listener in audit.listeners.items.as_mut().unwrap() {
            listener.process = Some(long.clone());
        }
        for port in audit.docker_ports.items.as_mut().unwrap() {
            (port.name, port.image) = (long.clone(), long.clone());
        }
        audit.ufw_rules = numbered(4096, |_| long.clone());
        audit
    }

    fn with_agent(audit: fn() -> Audit) -> Application {
        crate::app::testing_mcp_with(move |state| {
            // The agent fits its answer before it sends it, with this same function.
            let agent = crate::bus::fake::Agent::new(move |kind, _| {
                assert_eq!(kind, orbit_proto::rpc::kind::FIREWALL_AUDIT);
                let mut audit = audit();
                audit.fit();
                Ok(serde_json::to_value(audit).unwrap())
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    fn busy_node() -> Application {
        with_agent(ordinary)
    }

    fn escaped_node() -> Application {
        with_agent(escaped)
    }

    /// Serves the audit over HTTP and as a tool, checks both sizes and that they say the same, and returns it.
    async fn served(app: &Application, audit: fn() -> Audit) -> Audit {
        record_serving().await;
        let state = api::tests::state(app).await;
        let now = chrono::Utc::now();
        crate::db::insert_node(NODE, "10.0.0.5", &[], now)
            .await
            .unwrap();
        let seal = state.bus.agent().unwrap().seal_key(NODE);
        crate::db::record_seal_key(NODE, &seal).await.unwrap();
        crate::presence::test_seen(NODE, "0.1.0", now)
            .await
            .unwrap();

        let mut fitted = audit();
        fitted.fit();
        let answer = serde_json::to_vec(&orbit_proto::rpc::Answer::Ok(&fitted)).unwrap();
        let http = app
            .get(format!("/api/v1/nodes/{NODE}/firewall-audit"))
            .await
            .text();
        let call = tool_request("firewall-audit", json!({"node": NODE}));
        let mcp = app.post("/mcp").json(call).await.text();
        for (form, size) in [
            ("agent", answer.len()),
            ("HTTP", http.len()),
            ("MCP", mcp.len()),
        ] {
            assert!(size < MAX_REPLY_BYTES, "{form}: {size}");
        }
        assert!(mcp.len() > http.len());

        let http: Value = serde_json::from_str(&http).unwrap();
        let mcp: Value = serde_json::from_str(&mcp).unwrap();
        assert_eq!(mcp["result"]["isError"], false);
        assert_eq!(tool_body(&mcp), http);
        assert_eq!(http["data"]["status"], "ok");
        let audit: Audit = serde_json::from_value(http["data"]["audit"].clone()).unwrap();
        assert_eq!(audit, fitted);
        audit
    }

    /// What was sent of a section, and whether its flag says so.
    fn kept<T>(sent: &Section<T>, had: &Section<T>) -> usize {
        let (sent_items, had_items) = (sent.items.as_ref().unwrap(), had.items.as_ref().unwrap());
        assert_eq!(sent.status, had.status);
        assert_eq!(sent.truncated, sent_items.len() < had_items.len());
        sent_items.len()
    }

    #[laravel::test(app = busy_node)]
    async fn a_busy_node_fits_every_form_of_the_reply(app: Application) {
        let (sent, had) = (served(&app, ordinary).await, ordinary());
        assert!(sent.flows.full);
        assert_eq!(sent.flows.observed_since, had.flows.observed_since);
        assert!(kept(&sent.rules, &had.rules) > 700);
        assert!(kept(&sent.flows.section, &had.flows.section) > 1400);
        assert_eq!(kept(&sent.listeners, &had.listeners), 512);
        assert!(kept(&sent.docker_ports, &had.docker_ports) > 200);
        assert!(kept(&sent.ufw_rules, &had.ufw_rules) > 400);
        let grants = [&sent.grants, &had.grants].map(|grants| grants.as_ref().unwrap());
        assert_eq!(kept(grants[0], grants[1]), 64);
    }

    #[laravel::test(app = escaped_node)]
    async fn escaped_text_fits_every_form_of_the_reply(app: Application) {
        let (sent, had) = (served(&app, escaped).await, escaped());
        for kept in [
            kept(&sent.rules, &had.rules),
            kept(&sent.flows.section, &had.flows.section),
            kept(&sent.listeners, &had.listeners),
            kept(&sent.docker_ports, &had.docker_ports),
            kept(&sent.ufw_rules, &had.ufw_rules),
            kept(sent.grants.as_ref().unwrap(), had.grants.as_ref().unwrap()),
        ] {
            assert!(kept > 0);
        }
    }
}

/// `node-firewall-access-show` and `node-firewall-access-set` through every middleware of the Hub.
mod firewall_access {
    use orbit_hub_core::firewall::{fake, snapshot};

    use super::*;
    use crate::{api::tests::TestState, db};

    fn answering() -> Application {
        crate::app::testing_mcp_with(|state| {
            let agent = crate::bus::fake::Agent::new(|_, _| {
                let none = json!({"status": "absent", "error_code": null, "truncated": false, "items": null});
                Ok(json!({
                    "mode": "enforce", "rules": none, "listeners": none, "docker_ports": none, "ufw_rules": none,
                    "flows": {
                        "status": "ok", "error_code": null, "truncated": false, "full": false,
                        "observed_since": "2026-12-01T08:00:00Z", "items": []
                    }
                }))
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    /// Every row of every table.
    async fn records() -> BTreeMap<String, String> {
        async fn texts(query: String) -> Vec<String> {
            // The test process ends soon.
            let rows = db::sql(query.leak()).unwrap().select().await.unwrap();
            rows.iter().map(|row| row.try_get(0).unwrap()).collect()
        }
        let mut records = BTreeMap::new();
        let tables = "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name";
        for table in texts(tables.into()).await {
            let columns = format!("SELECT name FROM pragma_table_info('{table}')");
            let columns = texts(columns).await.into_iter();
            let columns: Vec<_> = columns.map(|name| format!("quote(\"{name}\")")).collect();
            let rows = format!("SELECT {} FROM \"{table}\"", columns.join(" || ',' || "));
            records.insert(table, texts(rows).await.join("\n"));
        }
        records
    }

    async fn enforcing(state: &TestState, name: &str, address: &str) {
        let now = chrono::Utc::now();
        db::insert_node(name, address, &[], now).await.unwrap();
        let agent = state.bus.agent().unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
        agent.keep_firewall(name, fake::Node::default());
        fake::announce(state, name);
        snapshot::deliver(state, name).await.unwrap();
    }

    /// The first request of a caller for a path is the one that a sampled read records. This one writes nothing at all, over
    /// HTTP and MCP alike. A refused one and every other read leave what they did before.
    #[laravel::test(app = answering)]
    async fn a_preview_writes_nothing_and_a_refusal_is_still_recorded(app: Application) {
        record_serving().await;
        let state = api::tests::state(&app).await;
        enforcing(&state, "over-http", "10.44.0.11").await;
        enforcing(&state, "over-mcp", "10.44.0.12").await;
        db::insert_node("mac", "10.44.0.13", &[], chrono::Utc::now())
            .await
            .unwrap();
        db::node_settings::set_platform("mac", "macos")
            .await
            .unwrap();
        let sent = || {
            let runs = state.bus.agent().unwrap().runs();
            let orders = runs.iter().filter(|run| run.kind != "firewall.audit");
            orders.count()
        };
        let http = async |node: &str, what: &str| {
            let reply = app.get(format!("/api/v1/nodes/{node}/{what}")).await;
            (reply.status(), reply.json())
        };
        let (before, orders) = (records().await, sent());
        assert!(before["nodes"].contains("over-http") && before.len() > 20);
        for _ in 0..2 {
            let (status, body) = http("over-http", "firewall-access").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["access"]["wanted_revision"], 1);
            assert_eq!(body["data"]["closed_flows"]["status"], "ok");
            assert_eq!(records().await, before);
            let call = tool_request("node-firewall-access-show", json!({"node": "over-mcp"}));
            let reply = app.post("/mcp").json(call).await.json();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            assert_eq!(tool_body(&reply)["data"]["node"], "over-mcp");
            assert_eq!(records().await, before);
        }
        assert_eq!(sent(), orders);

        let recorded = async || {
            let rows = db::sql("SELECT command || ' ' || status FROM activities ORDER BY id");
            let rows = rows.unwrap().select().await.unwrap();
            let rows = rows.iter().map(|row| row.try_get(0).unwrap());
            rows.collect::<Vec<String>>()
        };
        let (status, body) = http("mac", "firewall-access").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        for _ in 0..2 {
            let (status, body) = http("over-http", "firewall-audit").await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let expected = [
            "node:firewall-access:show failed",
            "firewall:audit succeeded",
        ];
        assert_eq!(recorded().await, expected);
    }

    /// Over MCP the refusal has the whole list, and its digest starts the retirement. A repeat over HTTP with one key starts one.
    #[laravel::test(app = answering)]
    async fn ufw_is_retired_over_mcp_and_http(app: Application) {
        record_serving().await;
        let state = api::tests::state(&app).await;
        let agent = state.bus.agent().unwrap();
        for (name, address) in [("data", "10.44.0.11"), ("lab", "10.44.0.12")] {
            enforcing(&state, name, address).await;
            db::set_nats_key(name, &format!("synthetic-{name}"))
                .await
                .unwrap();
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            fake::make_retirable(&state, name).await;
        }
        // More rules than an audit lists.
        let rules: Vec<String> = (0..1500)
            .map(|n| format!("{}/tcp ALLOW IN 192.0.2.0/24 # client {n}", 1024 + n))
            .collect();
        agent.firewall("data", |f| f.ufw_rules.clone_from(&rules));
        let ask = async |arguments: Value| {
            let call = tool_request("node-ufw-retire", arguments);
            app.post("/mcp").json(call).await.json()
        };
        let refused = ask(json!({"node": "data"})).await;
        assert_eq!(refused["result"]["isError"], true);
        let error = tool_body(&refused)["error"].clone();
        assert_eq!(error["code"], "firewall.ufw_rules_unowned");
        assert_eq!(error["details"]["rules"], json!(rules));
        let digest = &error["details"]["ufw_rules_sha256"];
        let reply = ask(json!({"node": "data", "ufw_rules_sha256": digest})).await;
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let started = tool_body(&reply)["operation"].clone();
        assert_eq!(started["kind"], "firewall.ufw_retire", "{started}");
        let ended = api::tests::finished(&state, started["id"].as_str().unwrap()).await;
        assert_eq!(ended["status"], "succeeded", "{ended}");
        assert_eq!(ended["result"]["mode"], "enforce");

        let mut ids = Vec::new();
        for _ in 0..2 {
            let request = app.request(Method::POST, "/api/v1/nodes/lab/ufw/retire");
            let reply = request.header("Idempotency-Key", "retire-1").await;
            assert_eq!(reply.status(), StatusCode::ACCEPTED);
            let id = reply.json()["data"]["id"].as_str().unwrap().to_owned();
            api::tests::finished(&state, &id).await;
            ids.push(id);
        }
        assert_eq!(ids[0], ids[1]);
        let kept = db::sql(
            "SELECT properties FROM activities WHERE command = 'node:ufw:retire' AND status = 'succeeded' ORDER BY id LIMIT 1",
        );
        let kept = kept.unwrap().scalar::<String>().await.unwrap().unwrap();
        assert!(kept.contains(digest.as_str().unwrap()), "{kept}");
    }

    /// One node is switched over MCP and back over HTTP, where a repeat with the same key starts nothing. Activity keeps the access that
    /// somebody asked for.
    #[laravel::test(app = answering)]
    async fn a_node_is_switched_over_mcp_and_http(app: Application) {
        const PATH: &str = "/api/v1/nodes/data/firewall-access";
        record_serving().await;
        let state = api::tests::state(&app).await;
        enforcing(&state, "data", "10.44.0.11").await;
        db::set_nats_key("data", "synthetic-data").await.unwrap();
        let agent = state.bus.agent().unwrap();
        db::record_seal_key("data", &agent.seal_key("data"))
            .await
            .unwrap();
        fake::make_switchable(&state, "data").await;
        let reports = || {
            let report = fake::report(&state, "data");
            state.node_states.record(report, chrono::Utc::now());
        };
        reports();
        let call = json!({"node": "data", "access": "strict"});
        let call = tool_request("node-firewall-access-set", call);
        let reply = app.post("/mcp").json(call).await.json();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let started = tool_body(&reply)["operation"].clone();
        assert_eq!(started["kind"], "firewall.access", "{started}");
        let ended = api::tests::finished(&state, started["id"].as_str().unwrap()).await;
        assert_eq!(ended["status"], "succeeded", "{ended}");
        assert_eq!(ended["result"]["access"], "strict");
        reports();

        let back = async |access: &str| {
            let request = app.request(Method::PUT, PATH);
            let request = request.header("Idempotency-Key", "back-1");
            let reply = request.json(json!({"access": access})).await;
            (reply.status(), reply.json())
        };
        let (status, first) = back("legacy").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        let id = first["data"]["id"].as_str().unwrap();
        let ended = api::tests::finished(&state, id).await;
        assert_eq!(ended["status"], "succeeded", "{ended}");
        let (status, again) = back("legacy").await;
        assert_eq!(
            (status, &again["data"]["id"]),
            (StatusCode::ACCEPTED, &json!(id))
        );
        let (status, other) = back("strict").await;
        assert_eq!(status, StatusCode::CONFLICT, "{other}");
        assert_eq!(other["error"]["code"], "operation.idempotency_conflict");
        let node = db::get_node("data").await.unwrap().unwrap();
        assert_eq!(json!(node.firewall.access), "legacy");

        let kept = db::sql(
            "SELECT properties FROM activities WHERE command = 'node:firewall-access:set' ORDER BY id LIMIT 2",
        );
        let kept = kept.unwrap().select().await.unwrap();
        let kept: Vec<String> = kept.iter().map(|row| row.try_get(0).unwrap()).collect();
        for (text, access) in kept.iter().zip(["strict", "legacy"]) {
            assert!(text.contains(&format!("\"access\":\"{access}\"")), "{text}");
        }
        assert_eq!(kept.len(), 2);
    }
}
