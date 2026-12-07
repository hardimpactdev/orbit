//! `activity:list` and `activity:show`: the Activity rows [`super::audit`] records, newest first. Ported from the old
//! Rust Gateway's `activity_list.rs` and `activity_http.rs` (ActivitiesController, ListActivitiesAction,
//! ActivityData), with bearer-token auth in place of the WireGuard peer and node access checks, and Omega's
//! envelope, cursor pagination and node names.

use axum::Json;
use axum::extract::{Path, Query, rejection::QueryRejection};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use laravel::routing::Router;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page};
use crate::db::activities::{self, Filter};

/// activity:list's default and largest page, as in Orbit.
const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 200;

/// The target kinds a filter may name.
const TARGET_KINDS: &[&str] = &[
    "node",
    "instance",
    "process",
    "route",
    "project",
    "operation",
    "database_connection",
    "database_server",
    "websocket_app",
    "schedule",
    "tool",
    "firewall_rule",
];

pub fn routes(route: &mut Router) {
    route.get("/activities", list);
    route.get("/activities/{activity}", show);
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<String>,
    cursor: Option<String>,
    since: Option<String>,
    target_type: Option<String>,
    target_id: Option<String>,
    caller_node: Option<String>,
    command: Option<String>,
    status: Option<String>,
    request_id: Option<String>,
    include_reads: Option<String>,
}

/// A loose time: RFC 3339 with an offset or `Z`, or a date or date-time without one, read in the Gateway's
/// timezone (UTC).
fn parse_since(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(t) = NaiveDateTime::parse_from_str(text, format) {
            return Some(t.and_utc());
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
}

async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    list_page(q).await
}

/// activity-list's input: the HTTP filters as named arguments.
pub(crate) fn list_schema() -> Value {
    let text = |description: &str| json!({"type": "string", "description": description});
    json!({
        "type": "object",
        "properties": {
            "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Rows, 1 to 200 (default 25)."},
            "cursor": text("meta.next_cursor from the previous page."),
            "since": text("Rows created at or after this time (an offset or Z, or UTC)."),
            "target_type": {"type": "string", "enum": TARGET_KINDS},
            "target_id": text("A numeric id, node name or Operation UUID; needs target_type."),
            "caller_node": text("The calling node's name."),
            "command": text("An exact command, such as route:create."),
            "status": {"type": "string", "enum": ["running", "succeeded", "failed"]},
            "request_id": text("An API request UUID."),
            "include_reads": {"type": "boolean", "description": "Also list successful reads."},
        },
    })
}

/// activity-list over MCP: the same checks and answer as `GET /api/v1/activities`.
pub(crate) async fn list_tool(arguments: Value) -> ApiResult<Value> {
    let Value::Object(map) = arguments else {
        return Err(ApiError::validation("arguments must be an object"));
    };
    // The HTTP query is text; take numbers and booleans as their text.
    let text: serde_json::Map<String, Value> = map
        .into_iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| match v {
            Value::String(s) => (k, Value::String(s)),
            other => (k, Value::String(other.to_string())),
        })
        .collect();
    let q: ListQuery = serde_json::from_value(Value::Object(text))
        .map_err(|e| ApiError::validation(e.to_string()))?;
    let Json(body) = list_page(q).await?;
    Ok(body)
}

/// activity-show over MCP: `activity` must be a positive integer.
pub(crate) async fn show_tool(arguments: Value) -> ApiResult<Value> {
    let id = arguments["activity"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| ApiError::validation("activity must be a positive integer"))?;
    activities::get(id)
        .await?
        .map(|a| json!(a))
        .ok_or_else(|| ApiError::not_found(format!("activity {id} not found")))
}

async fn list_page(q: ListQuery) -> ApiResult {
    let limit = match q.limit.as_deref() {
        None => DEFAULT_LIMIT,
        Some(l) => l
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| {
                ApiError::validation(format!("limit must be between 1 and {MAX_LIMIT}"))
            })?,
    };
    let before = q
        .cursor
        .as_deref()
        .map(|c| {
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("invalid cursor"))
        })
        .transpose()?;
    let since = q
        .since
        .as_deref()
        .map(|s| {
            (s.len() <= 64)
                .then(|| parse_since(s))
                .flatten()
                .ok_or_else(|| {
                    ApiError::validation(
                        "since must be a date or a time such as 2026-12-07T08:00:00Z",
                    )
                })
        })
        .transpose()?;
    if let Some(kind) = q.target_type.as_deref()
        && !TARGET_KINDS.contains(&kind)
    {
        return Err(ApiError::validation(format!(
            "target_type must be one of {}",
            TARGET_KINDS.join(", ")
        )));
    }
    if q.target_id.is_some() && q.target_type.is_none() {
        return Err(ApiError::validation("target_id needs target_type"));
    }
    if q.target_id.as_deref().is_some_and(str::is_empty) {
        return Err(ApiError::validation("target_id must not be empty"));
    }
    if let Some(c) = q.command.as_deref()
        && !(1..=255).contains(&c.chars().count())
    {
        return Err(ApiError::validation("command must be 1 to 255 characters"));
    }
    if let Some(s) = q.status.as_deref()
        && !["running", "succeeded", "failed"].contains(&s)
    {
        return Err(ApiError::validation(
            "status must be running, succeeded or failed",
        ));
    }
    if let Some(r) = q.request_id.as_deref()
        && uuid::Uuid::parse_str(r).is_err()
    {
        return Err(ApiError::validation("request_id must be a UUID"));
    }
    let include_reads = match q.include_reads.as_deref() {
        None | Some("false" | "0") => false,
        Some("true" | "1") => true,
        Some(_) => return Err(ApiError::validation("include_reads must be true or false")),
    };
    let filter = Filter {
        since,
        target_type: q.target_type.as_deref(),
        target_id: q.target_id.as_deref(),
        caller_node: q.caller_node.as_deref(),
        command: q.command.as_deref(),
        status: q.status.as_deref(),
        request_id: q.request_id.as_deref(),
        include_reads,
        before,
    };
    let mut rows = activities::list(&filter, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|a| encode_cursor(&a.id.to_string()))
    } else {
        None
    };
    Ok(page(
        rows.iter()
            .map(activities::Activity::row)
            .collect::<Vec<_>>(),
        next,
    ))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    let not_found = || ApiError::not_found(format!("activity {id} not found"));
    let n = id
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(not_found)?;
    activities::get(n).await?.map(data).ok_or_else(not_found)
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use laravel::testing::MakesHttpRequests;
    use serde_json::{Value, json};

    use super::*;
    use crate::api::tests::{call, state};

    async fn activities(s: &crate::api::tests::TestState, query: &str) -> Value {
        let (status, body) =
            call(s, Method::GET, &format!("/api/v1/activities{query}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    #[test]
    fn since_takes_offsets_and_local_times() {
        let utc = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert_eq!(
            parse_since("2026-12-07T08:00:00Z"),
            Some(utc("2026-12-07T08:00:00Z"))
        );
        assert_eq!(
            parse_since("2026-12-07T09:00:00+01:00"),
            Some(utc("2026-12-07T08:00:00Z"))
        );
        assert_eq!(
            parse_since("2026-12-07 08:00:00"),
            Some(utc("2026-12-07T08:00:00Z"))
        );
        assert_eq!(parse_since("2026-12-07"), Some(utc("2026-12-07T00:00:00Z")));
        assert_eq!(parse_since("yesterday"), None);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn calls_are_recorded_and_listed_newest_first(app: Application) {
        let s = state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        // A change, a refused call and a read.
        let (status, _) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/n1",
            Some(json!({"platform": "macos"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&s, Method::GET, "/api/v1/nodes/missing", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        call(&s, Method::GET, "/api/v1/nodes", None).await;

        let body = activities(&s, "").await;
        let rows = body["data"].as_array().unwrap();
        // The successful read is left out by default; activity:list itself is never recorded.
        assert_eq!(rows.len(), 2, "{body}");
        assert_eq!(rows[0]["command"], "node:show");
        assert_eq!(rows[0]["status"], "failed");
        assert_eq!(rows[0]["error_code"], "not_found");
        assert_eq!(rows[0]["target_type"], "node");
        assert_eq!(rows[0]["target_id"], "missing");
        assert_eq!(rows[1]["command"], "node:update");
        assert_eq!(rows[1]["status"], "succeeded");
        assert_eq!(rows[1]["target_node"], "n1");
        assert!(rows[1].get("properties").is_none());
        assert!(rows[1].get("request_id").is_none());

        let all = activities(&s, "?include_reads=true").await;
        assert_eq!(all["data"].as_array().unwrap().len(), 3);
        assert_eq!(all["data"][0]["command"], "node:list");

        // A second read of the same path in the sample window writes nothing.
        call(&s, Method::GET, "/api/v1/nodes", None).await;
        let again = activities(&s, "?include_reads=true").await;
        assert_eq!(again["data"].as_array().unwrap().len(), 3);

        // Filters.
        let failed = activities(&s, "?status=failed").await;
        assert_eq!(failed["data"].as_array().unwrap().len(), 1);
        let node = activities(&s, "?target_type=node&target_id=n1").await;
        assert_eq!(node["data"].as_array().unwrap().len(), 1);
        let command = activities(&s, "?command=node:update").await;
        assert_eq!(command["data"][0]["command"], "node:update");
        let future = activities(&s, "?since=2999-01-01").await;
        assert!(future["data"].as_array().unwrap().is_empty());

        // Pages.
        let first = activities(&s, "?limit=1&include_reads=true").await;
        let cursor = first["meta"]["next_cursor"].as_str().unwrap().to_owned();
        let second = activities(&s, &format!("?limit=1&include_reads=true&cursor={cursor}")).await;
        assert_eq!(second["data"][0]["command"], "node:show");
        let last = activities(&s, &format!("?limit=5&include_reads=true&cursor={cursor}")).await;
        assert_eq!(last["meta"]["next_cursor"], Value::Null);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn show_returns_the_full_record_without_secrets(app: Application) {
        let s = state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        let mut request = s
            .app
            .request(Method::POST, "/api/v1/processes")
            .token("t")
            .header("X-Orbit-Request-Id", "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81")
            .json(json!({
                "target_type": "node", "target_id": "n1", "name": "web", "runtime": "systemd",
                "command": ["/usr/bin/sleep", "infinity"], "environment": {"API_KEY": "hunter2hunter2"},
            }));
        request = request.header("Accept", "application/json");
        let response = request.await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            response.header("x-orbit-request-id"),
            Some("9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81")
        );
        let op: Value = serde_json::from_str(&response.text()).unwrap();

        let list = activities(&s, "?request_id=9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81").await;
        let id = list["data"][0]["id"].as_i64().unwrap();
        assert_eq!(list["data"][0]["operation_id"], op["data"]["id"]);
        assert_eq!(list["data"][0]["target_node"], "n1");

        let (status, body) = call(&s, Method::GET, &format!("/api/v1/activities/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let a = &body["data"];
        assert_eq!(a["command"], "process:create");
        assert_eq!(a["request_id"], "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81");
        assert_eq!(a["properties"]["method"], "POST");
        assert_eq!(a["properties"]["input"]["name"], "web");
        assert!(!body.to_string().contains("hunter2"), "{body}");

        for bad in ["0", "x", "999"] {
            let (status, body) =
                call(&s, Method::GET, &format!("/api/v1/activities/{bad}"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn refused_calls_are_recorded_and_bad_filters_refused(app: Application) {
        let s = state(&app).await;
        let response = s.app.request(Method::GET, "/api/v1/nodes").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = activities(&s, "?status=failed").await;
        assert_eq!(body["data"][0]["error_code"], "unauthorized");
        assert_eq!(body["data"][0]["command"], "node:list");

        for bad in [
            "?limit=0",
            "?limit=201",
            "?cursor=zz",
            "?since=soon",
            "?target_type=planet",
            "?target_id=1",
            "?status=done",
            "?request_id=nope",
            "?include_reads=maybe",
        ] {
            let (status, body) =
                call(&s, Method::GET, &format!("/api/v1/activities{bad}"), None).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
            assert_eq!(body["error"]["code"], "validation_failed");
        }
        // A failed activity:list is recorded; a successful one is not.
        let failed = activities(&s, "?command=activity:list").await;
        assert_eq!(failed["data"].as_array().unwrap().len(), 9);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn every_api_route_has_a_command(app: Application) {
        let routes = app.routes();
        let mut missing = Vec::new();
        // Extensions bring their own routes and docs (the probe extension's route exists only in tests); the
        // extension switch has no docs page yet. Every other route must have a command.
        let core = |uri: &str| {
            uri.starts_with("/api/v1")
                && !uri.starts_with("/api/v1/extensions")
                && uri != "/api/v1/probe"
        };
        for route in routes.iter().filter(|r| core(&r.uri)) {
            for method in &route.methods {
                let Ok(method) = method.parse::<Method>() else {
                    continue;
                };
                if super::super::audit::command(&method, &route.uri).is_none() {
                    missing.push(format!("{method} {}", route.uri));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "routes without a docs page or openapi entry: {missing:?}"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mcp_lists_and_shows_activity(app: Application) {
        let s = state(&app).await;
        call(&s, Method::GET, "/api/v1/nodes/missing", None).await;
        let mcp = |name: &'static str, arguments: Value| {
            let s = s.clone();
            async move {
                let res = s
                    .app
                    .request(Method::POST, "/mcp")
                    .token("t")
                    .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}}))
                    .await;
                let reply: Value = serde_json::from_str(&res.text()).unwrap();
                let result = &reply["result"];
                let body: Value =
                    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
                (result["isError"] == true, body)
            }
        };
        let (error, body) = mcp("activity-list", json!({"limit": 5, "status": "failed"})).await;
        assert!(!error, "{body}");
        assert_eq!(body["data"][0]["command"], "node:show");
        assert_eq!(body["meta"]["next_cursor"], Value::Null);
        let id = body["data"][0]["id"].as_i64().unwrap();

        let (error, body) = mcp("activity-show", json!({"activity": id})).await;
        assert!(!error, "{body}");
        assert_eq!(body["data"]["error_code"], "not_found");
        assert!(body["data"]["properties"].is_object());

        let (error, body) = mcp("activity-show", json!({"activity": "x"})).await;
        assert!(error);
        assert_eq!(body["status"], 422);
        let (error, body) = mcp("activity-show", json!({"activity": 999})).await;
        assert!(error);
        assert_eq!(body["status"], 404);
        let (error, body) = mcp("activity-list", json!({"limit": 0})).await;
        assert!(error);
        assert_eq!(body["error"]["code"], "validation_failed");
    }

    /// The full Activity row of the request sent with `request_id`.
    async fn row_of(s: &crate::api::tests::TestState, request_id: &str) -> Value {
        let list = activities(s, &format!("?include_reads=true&request_id={request_id}")).await;
        let id = list["data"][0]["id"]
            .as_i64()
            .unwrap_or_else(|| panic!("no row: {list}"));
        let (status, body) = call(s, Method::GET, &format!("/api/v1/activities/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"].clone()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn sql_and_step_commands_are_not_stored(app: Application) {
        let s = state(&app).await;
        let sends = [
            (
                "/api/v1/database-connections/shop/query",
                json!({"sql": "ALTER ROLE app WITH PASSWORD 'hunter2hunter2'"}),
                "6f1c2a3b-4d5e-4f60-8a7b-1c2d3e4f5a01",
            ),
            (
                "/api/v1/projects/shop/setup-steps",
                json!({"name": "auth", "command": "composer config http-basic.repo user hunter2hunter2"}),
                "6f1c2a3b-4d5e-4f60-8a7b-1c2d3e4f5a02",
            ),
            (
                "/api/v1/projects/shop/schedules",
                json!({"name": "nightly", "spec": {"command": "curl -u u:hunter2hunter2 x"}}),
                "6f1c2a3b-4d5e-4f60-8a7b-1c2d3e4f5a03",
            ),
        ];
        for (path, body, id) in sends {
            s.app
                .request(Method::POST, path)
                .token("t")
                .header("X-Orbit-Request-Id", id)
                .json(body)
                .await;
            let row = row_of(&s, id).await;
            assert!(!row.to_string().contains("hunter2"), "{path}: {row}");
            assert!(row["properties"]["input"].get("command").is_none(), "{row}");
        }
        let query = row_of(&s, "6f1c2a3b-4d5e-4f60-8a7b-1c2d3e4f5a01").await;
        assert_eq!(query["command"], "database:query");
        assert_eq!(query["properties"]["input"], Value::Null);
        let step = row_of(&s, "6f1c2a3b-4d5e-4f60-8a7b-1c2d3e4f5a02").await;
        assert_eq!(step["properties"]["input"], json!({"name": "auth"}));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rows_stored_before_the_rule_lose_their_sql_and_commands(app: Application) {
        let s = state(&app).await;
        let insert = |command: &'static str, input: Value| async move {
            crate::db::sql(
                "INSERT INTO activities (request_id, command, method, path, status, properties, created_at)
                 VALUES ('r', ?1, 'POST', '/', 'succeeded', ?2, '2026-12-07T00:00:00Z')",
            )
            .unwrap()
            .bind(command)
            .bind(json!({"method": "POST", "input": input}).to_string())
            .statement()
            .await
            .unwrap();
        };
        insert("database:query", json!({"sql": "hunter2"})).await;
        insert(
            "instance:setup-step:create",
            json!({"name": "a", "command": "hunter2"}),
        )
        .await;
        insert(
            "project:schedule:update",
            json!({"name": "n", "spec": {"command": "hunter2"}}),
        )
        .await;
        insert("node:update", json!({"platform": "macos"})).await;
        crate::db::sql("DELETE FROM migrations WHERE migration LIKE '%activity_input_scrub%'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        crate::app::migrate().await.unwrap();

        let rows = activities(&s, "?include_reads=true").await;
        let text = rows.to_string();
        assert!(!text.contains("hunter2"), "{text}");
        for row in rows["data"].as_array().unwrap() {
            let id = row["id"].as_i64().unwrap();
            let (_, full) = call(&s, Method::GET, &format!("/api/v1/activities/{id}"), None).await;
            let input = &full["data"]["properties"]["input"];
            assert!(!full.to_string().contains("hunter2"), "{full}");
            match row["command"].as_str().unwrap() {
                "database:query" => assert!(input.is_null(), "{full}"),
                "instance:setup-step:create" => assert_eq!(*input, json!({"name": "a"})),
                "project:schedule:update" => assert_eq!(*input, json!({"name": "n"})),
                "node:update" => assert_eq!(*input, json!({"platform": "macos"})),
                other => panic!("unexpected {other}"),
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_firewall_rule_call_targets_the_rule(app: Application) {
        let s = state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/n1/firewall-rules/999",
            None,
        )
        .await;
        let rows = activities(&s, "?target_type=firewall_rule&target_id=999").await;
        let rows = rows["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["command"], "firewall-rule:destroy");
    }

    async fn tool(s: &crate::api::tests::TestState, name: &str, arguments: Value) -> Value {
        let res = s
            .app
            .request(Method::POST, "/mcp")
            .token("t")
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}))
            .await;
        serde_json::from_str(&res.text()).unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn each_mcp_tool_call_records_the_row_its_http_call_does(app: Application) {
        let s = state(&app).await;
        tool(&s, "extension-enable", json!({"extension": "probe"})).await;
        tool(&s, "extension-disable", json!({"extension": "nope"})).await;
        tool(&s, "extension-disable", json!({"extension": "probe"})).await;
        tool(&s, "probe-ping", json!({})).await;

        let rows = activities(&s, "").await;
        let rows = rows["data"].as_array().unwrap();
        let seen: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| {
                (
                    r["command"].as_str().unwrap(),
                    r["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("probe:ping", "failed"),
                ("extension:disable", "succeeded"),
                ("extension:disable", "failed"),
                ("extension:enable", "succeeded"),
            ],
            "{rows:?}"
        );
        assert_eq!(rows[0]["error_code"], "extension.disabled");
        let (_, full) = call(
            &s,
            Method::GET,
            &format!("/api/v1/activities/{}", rows[3]["id"]),
            None,
        )
        .await;
        assert_eq!(
            full["data"]["properties"]["path"],
            "/api/v1/extensions/probe/enable"
        );
        assert_eq!(full["data"]["properties"]["method"], "POST");
        // Each row is its own inner request.
        assert_ne!(full["data"]["request_id"], Value::Null);

        // The same call over HTTP records the same command.
        call(&s, Method::POST, "/api/v1/extensions/probe/enable", None).await;
        let http = activities(&s, "?limit=1").await;
        assert_eq!(http["data"][0]["command"], rows[3]["command"]);
    }
}
