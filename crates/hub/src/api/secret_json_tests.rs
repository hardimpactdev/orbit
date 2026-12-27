//! Secret-bearing endpoints refuse a body that does not parse without echoing its values, over HTTP and MCP.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::tests::{HubRequests, record_serving, state};

const SENTINEL: &str = "sentinel-hunter2-4d1e";
/// A numeric secret: serde quotes it in `invalid type: integer `...`, expected a string`.
const NUMERIC: u64 = 987_654_321_987;

/// (MCP tool or HTTP-only route, method, path, the body's other fields, the secret field).
const ENDPOINTS: &[(&str, &str, &str, &str)] = &[
    (
        "database-register",
        "POST",
        "/api/v1/database-connections/register",
        "password",
    ),
    (
        "database-update",
        "PATCH",
        "/api/v1/database-connections/shop",
        "password",
    ),
    (
        "database-user-create",
        "POST",
        "/api/v1/database-connections/shop/users",
        "password",
    ),
    (
        "database-query",
        "POST",
        "/api/v1/database-connections/shop/query",
        "sql",
    ),
    (
        "env-update",
        "PUT",
        "/api/v1/instances/1/environment/APP_KEY",
        "value",
    ),
    (
        "instance-exec",
        "POST",
        "/api/v1/instances/1/exec",
        "command",
    ),
    ("process-create", "POST", "/api/v1/processes", "env"),
    ("process-update", "PATCH", "/api/v1/processes/1", "env"),
    (
        "project-process-create",
        "POST",
        "/api/v1/projects/shop/processes",
        "spec",
    ),
    (
        "project-process-update",
        "PUT",
        "/api/v1/projects/shop/processes/web",
        "spec",
    ),
    (
        "tool-apt-repository-add",
        "POST",
        "/api/v1/apt-repositories",
        "definition",
    ),
    (
        "github-app-adopt",
        "POST",
        "/api/v1/github/app/adopt",
        "private_key",
    ),
    (
        "github-app-webhook-set",
        "PUT",
        "/api/v1/github/app/webhook",
        "webhook_secret",
    ),
    (
        "conn-environment-register",
        "POST",
        "/api/v1/conn/environments",
        "admin_session",
    ),
];

/// Bodies that put the secret where serde quotes it (a wrong type), and whether every endpoint refuses them while
/// parsing (Process bodies parse any JSON value and validate it after).
fn bodies(field: &str) -> Vec<(String, bool)> {
    vec![
        (json!({ field: NUMERIC }).to_string(), false),
        (json!({ field: [SENTINEL], "slug": 5 }).to_string(), false),
        (
            json!({ field: {"nested": [SENTINEL]}, "unexpected": 1 }).to_string(),
            false,
        ),
        (format!(r#"[["{SENTINEL}"]]"#), false),
        // Malformed JSON around the secret.
        (format!(r#"{{"{field}": "{SENTINEL}", "slug": "#), true),
        (format!(r#"{{"{field}": {SENTINEL}}}"#), true),
    ]
}

fn method(name: &str) -> Method {
    Method::from_bytes(name.as_bytes()).unwrap()
}

fn assert_clean(where_: &str, text: &str) {
    assert!(
        !text.contains("hunter2"),
        "{where_} echoed the secret: {text}"
    );
    assert!(
        !text.contains("987654321987"),
        "{where_} echoed the numeric secret: {text}"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn secret_endpoints_never_echo_a_malformed_body(app: laravel::Application) {
    let s = state(&app).await;
    record_serving().await;
    for &(name, verb, path, field) in ENDPOINTS {
        for (body, refused) in bodies(field) {
            let res = s
                .app
                .request(method(verb), path)
                .header("content-type", "application/json")
                .body(body.clone())
                .await;
            let (status, text) = (res.status(), res.text());
            assert_clean(&format!("{verb} {path} with {body}"), &text);
            if refused || !name.contains("process") {
                assert_eq!(
                    status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{path} {body}: {text}"
                );
                let reply: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(
                    reply["error"]["code"], "validation.failed",
                    "{path}: {text}"
                );
            }
        }
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn secret_mcp_tools_never_echo_a_wrongly_typed_argument(app: laravel::Application) {
    record_serving().await;
    let mut checked = 0;
    for &(name, _, path, field) in ENDPOINTS {
        let mut arguments = serde_json::Map::new();
        // Path parameters as the route names them.
        for (key, value) in [
            ("database", "shop"),
            ("instance", "1"),
            ("key", "APP_KEY"),
            (
                "process",
                if path.contains("/projects/") {
                    "web"
                } else {
                    "1"
                },
            ),
            ("project", "shop"),
        ] {
            if path.contains(&format!("/{value}")) {
                arguments.insert(key.to_owned(), json!(value));
            }
        }
        arguments.insert(field.to_owned(), json!({"nested": [SENTINEL]}));
        let response = app
            .post("/mcp")
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}))
            .await;
        let text = response.text();
        assert_clean(&format!("MCP {name}"), &text);
        let reply: Value = serde_json::from_str(&text).unwrap();
        // HTTP-only routes are not MCP tools; Process bodies parse any value.
        if reply["result"]["isError"] == true {
            let body: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            if body["error"]["code"] == "validation.failed" {
                checked += 1;
            }
        }
    }
    assert!(
        checked >= 6,
        "only {checked} MCP tools refused the wrongly typed secret"
    );
}
