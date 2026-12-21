//! `POST /mcp` and the Nodes relay's routes over real loopback sockets in this process.

use super::*;
use crate::mcp::McpHost;
use crate::nodes::Relay;
use crate::overrides::NodesOverrides;
use conn_mcp_client::servers::new_mcp_server;
use conn_mcp_client::store::McpServerStore;
use conn_panel_service_proto::{McpContextConfig, McpEditorScope, OrbitRoute};
use serde_json::json;

const MOUNTED: &str = "https://fleet-tools.example.test:8443";

fn context(project: &str) -> McpContextConfig {
    McpContextConfig {
        owner_key: "local:A".into(),
        scope: McpEditorScope::Project(project.into()),
        ..McpContextConfig::default()
    }
}

/// A store with one legacy server under the raw key `q`.
fn legacy_store(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("mcp.json");
    let mut store = McpServerStore::default();
    store.project_mut("q").add(new_mcp_server(None));
    store.write_to_file(&path).expect("store");
    path
}

fn action(body: &serde_json::Value) -> String {
    body.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_actions_need_the_switch_parse_and_a_shell_for_assignments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = legacy_store(dir.path());
    let server = start(&config(None), HttpLimits::default()).await;
    let port = server.port();
    let auth = bearer(&server);
    let host = McpHost::start(store.clone());
    host.bind(Some(&context("local:q")), true);
    assert!(
        server.replace_mcp(Some(host.clone())).is_none(),
        "first host"
    );

    let (status, _, body) = send(port, &post("/mcp", &auth, r#"{"action":"nope"}"#)).await;
    assert_eq!(
        (status, json_of(&body)),
        (400, json!({"error": "Invalid MCP action"}))
    );
    let incomplete = format!("POST /mcp HTTP/1.1\r\n{auth}Content-Length: 50\r\n\r\n{{\"a");
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream
        .write_all(incomplete.as_bytes())
        .await
        .expect("write");
    stream.shutdown().await.expect("half close");
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    let (status, _, body) = parse(&answer);
    assert_eq!(
        (status, json_of(&body)),
        (400, json!({"error": "Incomplete request body"}))
    );

    let servers = action(&json!({"action": "servers", "projectKey": "local:q"}));
    let (status, _, body) = send(port, &post("/mcp", &auth, &servers)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(json_of(&body)["error"], json!(null), "{body}");

    let preview = action(
        &json!({"action": "assignLegacyServers", "ownerKey": "local:A", "projectKey": "local:q"}),
    );
    let confirm = action(
        &json!({"action": "assignLegacyServers", "ownerKey": "local:A", "projectKey": "local:q", "confirm": true}),
    );
    let (_, _, body) = send(port, &post("/mcp", &auth, &preview)).await;
    assert_eq!(json_of(&body)["result"]["count"], json!(1), "{body}");
    assert!(host.assignment_pending(), "previewed");

    // No shell holds the session: hidden, the preview forgotten, the confirmation refused.
    server.set_attached(false);
    host.detached();
    assert!(
        !host.visible() && !host.assignment_pending(),
        "reset at once"
    );
    let (status, _, body) = send(port, &post("/mcp", &auth, &confirm)).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_of(&body)["error"],
        json!(crate::routes::ASSIGN_DETACHED),
        "refused while detached"
    );
    server.set_attached(true);
    let (_, _, body) = send(port, &post("/mcp", &auth, &confirm)).await;
    assert_eq!(
        json_of(&body)["error"],
        json!("Preview the assignment before confirming."),
        "the old preview is gone"
    );
    let (_, _, body) = send(port, &post("/mcp", &auth, &preview)).await;
    assert_eq!(json_of(&body)["result"]["count"], json!(1), "{body}");
    let (_, _, body) = send(port, &post("/mcp", &auth, &confirm)).await;
    assert_eq!(json_of(&body)["result"]["assigned"], json!(true), "{body}");
    let saved = McpServerStore::load_from_file(&store).expect("store");
    assert!(saved.project("local:q").is_some(), "assigned");

    // Without the switch: 403, even with a host left over.
    let mut off = config(None);
    off.capabilities.api_send = false;
    server.update(&off);
    let (status, _, body) = send(port, &post("/mcp", &auth, &servers)).await;
    assert_eq!(
        (status, json_of(&body)),
        (403, json!({"error": "Missing capability: api.send"}))
    );
    server.update(&config(None));
    // A torn-down host answers nothing more.
    host.teardown().await;
    let (status, _, _) = send(port, &post("/mcp", &auth, &servers)).await;
    assert_eq!(status, 410, "revoked");
    // An oversized body is refused before it is read.
    let huge = format!(
        "POST /mcp HTTP/1.1\r\n{auth}Content-Length: {}\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    assert_eq!(send(port, huge.as_bytes()).await.0, 413, "25 MiB cap");
}

fn nodes_config() -> SessionConfig {
    let mut config = config(None);
    config.mounted_origin = Some(MOUNTED.into());
    config.nodes_route = OrbitRoute::new(31, 502);
    config
}

#[tokio::test]
async fn nodes_routes_need_the_grant_and_the_mounted_origin_and_cap_bodies() {
    let server = start(&nodes_config(), HttpLimits::default()).await;
    let port = server.port();
    let auth = bearer(&server);
    let mounted = format!("{auth}Origin: {MOUNTED}\r\n");
    let status_path = "/api/desktop-nodes/status";
    let (status, _, body) = send(port, &get(status_path, &mounted)).await;
    assert_eq!(
        (status, json_of(&body)),
        (403, json!({"error": "Nodes relay grant required"})),
        "no relay yet"
    );
    let relay = Relay::new(
        MOUNTED,
        OrbitRoute::new(31, 502).expect("route"),
        &server.own_origin(),
        &NodesOverrides::default(),
    )
    .expect("relay");
    server.replace_nodes(Some(relay.clone()));
    let (status, _, body) = send(port, &get(status_path, &auth)).await;
    assert_eq!(
        (status, json_of(&body)),
        (403, json!({"error": "Mounted panel origin required"})),
        "no Origin"
    );
    let other = format!("{auth}Origin: https://other.test\r\n");
    assert_eq!(send(port, &get(status_path, &other)).await.0, 403, "other");
    let (status, _, body) = send(port, &get(status_path, &mounted)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        json_of(&body),
        json!({"state":"detached","selectionId":null,"browser":null,"desktop":null,"reason":null,"receipt":null}),
        "camelCase status"
    );
    let select = "/api/desktop-nodes/select";
    let target = r#"{"projectId":31,"instanceId":502}"#;
    let (status, _, body) = send(port, &post(select, &mounted, target)).await;
    assert_eq!(
        (status, json_of(&body)),
        (403, json!({"error": "Select a target in the panel"}))
    );
    let too_big = format!(
        r#"{{"projectId":31,"instanceId":502,"pad":"{}"}}"#,
        "x".repeat(500)
    );
    assert!(too_big.len() > 512);
    let (status, _, body) = send(port, &post(select, &mounted, &too_big)).await;
    assert_eq!(
        (status, json_of(&body)),
        (413, json!({"error": "Request too large"}))
    );
    let now = conn_web::monotonic_clock_ms();
    assert!(relay.user_input_at(now, now));
    let (status, _, body) = send(port, &post(select, &mounted, target)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(json_of(&body)["state"], json!("awaitingBrowser"));
    let (status, _, _) = send(port, &post(select, &mounted, target)).await;
    assert_eq!(status, 403, "single use");
    let pair = "/api/desktop-nodes/pair";
    let (status, _, _) = send(port, &post(pair, &mounted, "{}")).await;
    assert_eq!(status, 400, "bad pairing");
    let stale = json!({"selectionId": uuid::Uuid::new_v4(), "browserId": uuid::Uuid::new_v4()});
    let (status, _, _) = send(port, &post(pair, &mounted, &stale.to_string())).await;
    assert_eq!(status, 409, "not this selection");
    let (status, _, _) = send(port, &post("/api/desktop-nodes/other", &mounted, "{}")).await;
    assert_eq!(status, 404, "unknown control");
    let (status, _, _) = send(port, &get("/api/desktop-nodes/detach", &mounted)).await;
    assert_eq!(status, 404, "controls are POSTs");
    let (status, _, body) = send(port, &post("/api/desktop-nodes/detach", &mounted, "{}")).await;
    assert_eq!(status, 200);
    assert_eq!(json_of(&body)["reason"], json!("Detached"));
    // Without the switch the relay is not reachable, even before the core retires it.
    let mut off = nodes_config();
    off.capabilities.api_send = false;
    server.update(&off);
    let (status, _, body) = send(port, &get(status_path, &mounted)).await;
    assert_eq!(
        (status, json_of(&body)),
        (403, json!({"error": "Nodes relay grant required"}))
    );
}
