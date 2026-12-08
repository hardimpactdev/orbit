//! Integration tests for stateless MCP through the Gateway's HTTP router.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::{Method, StatusCode};
use laravel::{Application, testing::MakesHttpRequests};
use serde_json::{Value, json};

use crate::{
    api::{
        self,
        tests::{SERVING_NODE, path_shape, record_serving},
    },
    db::activities::{self, Filter},
};

include!(concat!(env!("OUT_DIR"), "/commands.rs"));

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

#[laravel::test(app = crate::app::testing)]
async fn initialize_negotiates_versions_and_describes_the_gateway(app: Application) {
    let (status, reply) = rpc(&app, "initialize", json!({"protocolVersion": "2025-06-18"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["id"], 1);
    let result = &reply["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["serverInfo"]["name"], "Orbit Gateway");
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
    let real: BTreeSet<_> = app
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

    let documented: BTreeMap<_, _> = COMMANDS
        .iter()
        .map(|&(method, path, name)| ((method, path), name))
        .collect();
    for op in operations.iter().filter(|op| op.extension.is_none()) {
        let path = path_shape(&op.path);
        assert_eq!(
            documented.get(&(op.method.as_str(), path.as_str())),
            Some(&op.name),
            "{} {}",
            op.method,
            op.path
        );
    }

    let (status, reply) = rpc(&app, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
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
        let path_parameters: Vec<_> = op
            .path
            .split('/')
            .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
            .collect();
        assert_eq!(
            tool["inputSchema"]["required"],
            json!(path_parameters),
            "{}",
            op.name
        );
    }
    assert!(listed.iter().any(|tool| tool["name"] == "database-tables"));
    assert!(listed.iter().any(|tool| tool["name"] == "database-query"));
    assert!(!listed.iter().any(|tool| tool["name"] == "node-caddy-adopt"));
}

#[laravel::test(app = crate::app::testing)]
async fn http_only_operations_refuse_tool_calls(app: Application) {
    for name in [
        "github-app-adopt",
        "seed-archive-create",
        "database-import",
        "mcp-tools",
    ] {
        let op = api::catalogue()
            .iter()
            .find(|op| op.name.replace(':', "-") == name)
            .unwrap();
        assert!(!op.tool, "{name}");
        let (status, reply) = rpc(&app, "tools/call", json!({"name": name})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(reply["error"]["code"], -32602, "{name}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn unknown_peer_cannot_use_mcp_even_with_forwarded_identity(app: Application) {
    record_serving().await;
    let response = app
        .post("/mcp")
        .with_ip([192, 0, 2, 31])
        .header("x-forwarded-for", "127.0.0.1")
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

#[laravel::test(app = crate::app::testing_mcp)]
async fn tool_calls_keep_the_http_activity_policy_and_request_id(app: Application) {
    record_serving().await;
    let request_id = "4e4b9545-f4ab-4deb-bd64-08556108067d";
    let args = json!({"name": "worker", "owner": "example", "gateway_url": "an-internal-url"});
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
    assert_eq!(row.caller_ip.as_deref(), Some("127.0.0.1"));
    assert_eq!(row.message, None);
    assert_eq!(
        row.properties,
        json!({
            "method": "POST", "path": "/api/v1/github/app/install",
            "query": {}, "input": {"name": "worker", "owner": "example"},
        })
    );
}
