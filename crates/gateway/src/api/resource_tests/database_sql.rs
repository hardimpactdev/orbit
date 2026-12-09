use crate::{
    api::tests::{GatewayRequests, call, state},
    db::{self, databases as ddb},
};
use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_gateway_test_support::databases::{reachable_database, set_reading_agent};
use serde_json::{Value, json};
fn reading_agent() -> Application {
    crate::app::testing_mcp_with(|s| set_reading_agent(s, std::time::Duration::ZERO))
}
#[laravel::test(app = slow_reading_agent)]
async fn charter_slow_database_reads_return_the_node_result(app: Application) {
    let s = state(&app).await;
    reachable_database(&s).await;
    for (method, path, body, expected) in [
        (Method::GET, "tables", None, StatusCode::OK),
        (Method::GET, "tables?include=columns", None, StatusCode::OK),
        (
            Method::POST,
            "query",
            Some(json!({"sql": "SELECT 1"})),
            StatusCode::OK,
        ),
        (
            Method::POST,
            "query",
            Some(json!({"sql": "SELECT slow_failure"})),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, res) = call(
            &s,
            method,
            &format!("/api/v1/database-connections/shop/{path}"),
            body,
        )
        .await;
        assert_eq!(status, expected, "{path}: {res}");
        if status == StatusCode::UNPROCESSABLE_ENTITY {
            assert_eq!(res["error"]["code"], "database.query_failed");
        }
    }
    // MCP dispatches the same reads in-process and must allow them the same budget.
    for (id, name, arguments) in [
        (1, "database-tables", json!({"database": "shop"})),
        (
            2,
            "database-query",
            json!({"database": "shop", "sql": "SELECT 1", "write": false}),
        ),
    ] {
        let response = app
            .post("/mcp")
            .json(json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        let reply: Value = serde_json::from_str(&response.text()).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{name}: {reply}");
    }
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = reading_agent)]
async fn database_tables_and_read_queries_over_mcp_return_synchronous_http_results(
    app: Application,
) {
    let s = state(&app).await;
    reachable_database(&s).await;
    let (status, http) = call(
        &s,
        Method::GET,
        "/api/v1/database-connections/shop/tables",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(http["data"], json!({"tables": ["orders"]}));

    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "database-tables", "arguments": {"database": "shop"}},
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body, http);

    let query = json!({"sql": "SELECT token FROM tokens", "write": false});
    let (status, http) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop/query",
        Some(query.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listing: Value = serde_json::from_str(&response.text()).unwrap();
    let tool = listing["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "database-query")
        .unwrap();
    let sample = json!({"database": "shop", "sql": query["sql"], "write": query["write"]});
    let fields = tool["inputSchema"]["properties"].as_object().unwrap();
    let arguments = sample
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, _)| fields.contains_key(*name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "database-query",
                "arguments": arguments
            },
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body, http);
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = reading_agent)]
async fn database_update_routes_the_slug_and_database_field_separately(app: Application) {
    let s = state(&app).await;
    reachable_database(&s).await;
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "database-update",
                "arguments": {"database": "shop", "body_database": "changed"}
            },
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "database.server_connection_managed");
}

#[laravel::test(app = reading_agent)]
async fn a_read_query_answers_its_rows_and_a_write_starts_an_operation(app: Application) {
    let s = state(&app).await;
    let id = reachable_database(&s).await;
    let uri = "/api/v1/database-connections/shop/query";
    for body in [
        json!({}),
        json!({"sql": 1}),
        json!({"sql": "SELECT 1", "write": "yes"}),
        json!({"sql": "SELECT 1", "extra": true}),
    ] {
        let (status, _) = call(&s, Method::POST, uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    // A read answers its rows with no Operation; 64-hex tokens stay intact.
    let (status, res) = call(
        &s,
        Method::POST,
        uri,
        Some(json!({"sql": "SELECT token FROM personal_access_tokens"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res["data"]["rows"][0]["token"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(crate::api::tests::operation_count().await, 0);
    // The agent's refusal keeps its code.
    let (status, res) = call(
        &s,
        Method::POST,
        uri,
        Some(json!({"sql": "SELECT refused"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "database.query_refused");
    let (status, list) = call(
        &s,
        Method::GET,
        "/api/v1/activities?target_type=node&target_id=db&command=database:query",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let rows = list["data"].as_array().unwrap();
    for outcome in ["succeeded", "failed"] {
        assert!(
            rows.iter().any(|row| row["status"] == outcome
                && row["target_type"] == "database_connection"
                && row["target_id"] == "shop"
                && row["target_node"] == "db"
                && row["operation_id"].is_null()),
            "{outcome}: {list}"
        );
    }
    // A write is a database.write Operation.
    for flag in [json!(true), json!(1), json!("1")] {
        let (status, res) = call(
            &s,
            Method::POST,
            uri,
            Some(json!({"sql": "DELETE FROM secret_table", "write": flag})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database.write");
        assert_eq!(res["data"]["input"]["mode"], "write");
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    }
    crate::api::tests::assert_operations_hold_none_of(&["secret_table", "shop-secret"]).await;
    let audit = db::activities::list(
        &db::activities::Filter {
            command: Some("database:query"),
            ..Default::default()
        },
        20,
    )
    .await
    .unwrap();
    assert_eq!(
        audit.iter().filter(|row| row.status == "succeeded").count(),
        4
    );
    for row in &audit {
        assert!(row.properties["input"].is_null());
    }
    let audit = serde_json::to_string(&audit).unwrap();
    for payload in [
        "secret_table",
        "shop-secret",
        "personal_access_tokens",
        "SELECT refused",
    ] {
        assert!(!audit.contains(payload));
    }

    // A database that is not active takes no SQL.
    ddb::set_database_status(id, "failed", Utc::now())
        .await
        .unwrap();
    let (status, res) = call(&s, Method::POST, uri, Some(json!({"sql": "SELECT 1"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "database.connection_inactive");
}

fn slow_reading_agent() -> Application {
    crate::app::testing_mcp_with(|s| set_reading_agent(s, std::time::Duration::from_secs(135)))
}
