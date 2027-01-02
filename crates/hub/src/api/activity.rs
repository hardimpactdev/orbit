//! `activity:list` and `activity:show`: the Activity rows [`super::audit`] records, newest first. Ported from the old
//! Rust Hub's `activity_list.rs` and `activity_http.rs` (ActivitiesController, ListActivitiesAction,
//! ActivityData), with the Hub’s envelope, cursor pagination and node names.

use axum::Extension;
use axum::extract::{Path, Query, rejection::QueryRejection};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use laravel::container::Inject;
use serde::Deserialize;

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page};
use crate::access::Caller;
use crate::db::activities::{self, Activity, Filter};

/// activity:list's default and largest page, as in Orbit.
const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 200;

/// The target kinds a filter may name.
pub(super) use crate::db::operation_list::TARGET_KINDS;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("activity:list", "/activities", list);
    route.get("activity:show", "/activities/{activity}", show);
    route.quiet_read("activity:list");
    route.quiet_read("activity:show");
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

/// A loose time: RFC 3339 with an offset or `Z`, or a date or date-time without one, read in the Hub's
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

async fn list(
    state: Inject<crate::AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = match q.limit.as_deref() {
        None => DEFAULT_LIMIT,
        Some(l) => l
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| {
                ApiError::validation("limit", format!("limit must be between 1 and {MAX_LIMIT}"))
            })?,
    };
    let before = q
        .cursor
        .as_deref()
        .map(|c| {
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("cursor", "invalid cursor"))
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
                        "since",
                        "since must be a date or a time such as 2026-12-07T08:00:00Z",
                    )
                })
        })
        .transpose()?;
    if let Some(kind) = q.target_type.as_deref()
        && !TARGET_KINDS.contains(&kind)
    {
        return Err(ApiError::validation(
            "target_type",
            format!("target_type must be one of {}", TARGET_KINDS.join(", ")),
        ));
    }
    if q.target_id.is_some() && q.target_type.is_none() {
        return Err(ApiError::validation(
            "target_id",
            "target_id needs target_type",
        ));
    }
    if q.target_id.as_deref().is_some_and(str::is_empty) {
        return Err(ApiError::validation(
            "target_id",
            "target_id must not be empty",
        ));
    }
    if let Some(c) = q.command.as_deref()
        && !(1..=255).contains(&c.chars().count())
    {
        return Err(ApiError::validation(
            "command",
            "command must be 1 to 255 characters",
        ));
    }
    if let Some(s) = q.status.as_deref()
        && !["running", "succeeded", "failed"].contains(&s)
    {
        return Err(ApiError::validation(
            "status",
            "status must be running, succeeded or failed",
        ));
    }
    if let Some(r) = q.request_id.as_deref()
        && uuid::Uuid::parse_str(r).is_err()
    {
        return Err(ApiError::validation(
            "request_id",
            "request_id must be a UUID",
        ));
    }
    let include_reads = match q.include_reads.as_deref() {
        None | Some("false" | "0") => false,
        Some("true" | "1") => true,
        Some(_) => {
            return Err(ApiError::validation(
                "include_reads",
                "include_reads must be true or false",
            ));
        }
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
    name_tasks(&state, &caller, &mut rows).await?;
    Ok(page(
        rows.iter().map(Activity::row).collect::<Vec<_>>(),
        next,
    ))
}

/// Gives each row about a task its `target`, with the identifier and title that `caller` may see.
async fn name_tasks(
    state: &crate::AppState,
    caller: &Caller,
    rows: &mut [Activity],
) -> ApiResult<()> {
    let (mut about, mut records) = (Vec::new(), Vec::new());
    for row in rows {
        if let Some(task) = row.task() {
            records.push((task, row.created_at));
            about.push(row);
        }
    }
    let targets = orbit_hub_core::extensions::task_targets(state, caller, &records).await?;
    for (row, target) in about.into_iter().zip(targets) {
        row.target = Some(target);
    }
    Ok(())
}

async fn show(
    state: Inject<crate::AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult {
    let not_found = || ApiError::not_found(format!("activity {id} not found"));
    let n = id
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(not_found)?;
    let mut row = activities::get(n).await?.ok_or_else(not_found)?;
    name_tasks(&state, &caller, std::slice::from_mut(&mut row)).await?;
    Ok(data(row))
}

#[cfg(test)]
mod tests {
    use crate::api::tests::HubRequests;
    use axum::http::{Method, StatusCode};
    use laravel::Application;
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

    /// The upgrade to node identities learns from what a rename recorded here that another node may have had the name, and
    /// then takes no record without a time for the one that has it now.
    #[laravel::test(app = crate::app::testing)]
    async fn a_recorded_rename_tells_the_upgrade_that_a_name_was_taken_over(app: Application) {
        let s = state(&app).await;
        crate::db::access::insert_operator_node("spare", "10.44.0.61", "macos", Utc::now())
            .await
            .unwrap();
        let rename = Some(json!({"name": "mac"}));
        let (status, body) = call(&s, Method::PATCH, "/api/v1/nodes/spare", rename).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        crate::db::sql(
            "INSERT INTO metrics_stack (id, node, domain, deployment)
             SELECT 1, id, 'metrics.orbit', 'fixture' FROM nodes WHERE name = 'mac'",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        orbit_hub_core::testing::before_node_ids().await;
        let refused = format!("{:?}", crate::app::migrate().await.unwrap_err());
        assert!(
            refused.contains("metrics_stack.node names node \"mac\""),
            "{refused}"
        );
        crate::db::sql("DELETE FROM activities")
            .unwrap()
            .delete()
            .await
            .unwrap();
        crate::app::migrate().await.unwrap();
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

    /// The event counters hold what `activity:list` shows by default, whether it came over HTTP or MCP. A path or tool that
    /// Orbit does not have is no command and leaves nothing.
    #[laravel::test(app = crate::app::testing_mcp)]
    async fn commands_count_as_they_are_listed_and_hold_nothing_that_was_sent(app: Application) {
        const SENT: &str = "synthetic-secret";
        let s = state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        let platform = Some(json!({"platform": "macos"}));
        call(&s, Method::PATCH, "/api/v1/nodes/n1", platform).await;
        for _ in 0..2 {
            call(&s, Method::GET, "/api/v1/nodes", None).await;
        }
        let missing = format!("/api/v1/nodes/{SENT}");
        call(&s, Method::GET, &missing, None).await;
        let unknown = format!("/api/v1/{SENT}/x?token={SENT}");
        for method in [Method::GET, Method::POST] {
            let (status, _) = call(&s, method, &unknown, Some(json!({"name": SENT}))).await;
            assert!(status.is_client_error(), "{status}");
        }
        for (tool, arguments) in [("node-show", json!({"node": SENT})), (SENT, json!({}))] {
            let request = s.app.request(Method::POST, "/mcp");
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}});
            request.json(call).await;
        }

        let mut listed = std::collections::BTreeMap::new();
        for row in activities(&s, "").await["data"].as_array().unwrap() {
            let of = |key: &str| row[key].as_str().unwrap_or("orbit").to_owned();
            *listed
                .entry([of("command"), of("caller_node"), of("status")])
                .or_insert(0) += 1;
        }
        assert_eq!(listed.values().sum::<u64>(), 3, "{listed:?}");
        let all = crate::db::counters::read().await.unwrap();
        let counted = all.commands.iter().filter(|one| one.value > 0);
        let counted = counted.map(|one| (one.labels.clone(), one.value)).collect();
        assert_eq!(listed, counted);
        let errors: Vec<_> = all.command_errors.iter().collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].labels, ["node:show", "not_found"]);
        assert_eq!(errors[0].value, 2);
        assert!(!format!("{all:?}").contains(SENT));
    }

    /// A command whose name does not look like one would count as `other`.
    #[laravel::test(app = crate::app::testing)]
    async fn every_command_can_have_series_of_its_own(_app: Application) {
        let mut names = crate::api::catalogue().iter().map(|op| op.name);
        assert_eq!(
            names.find(|name| !crate::db::counters::is_constant(name)),
            None
        );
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
    async fn activity_rejects_an_aborted_request_body(app: Application) {
        use axum::{
            body::{Body, Bytes, to_bytes},
            extract::ConnectInfo,
            http::Request,
        };
        use std::{convert::Infallible, io, net::SocketAddr};

        async fn send(
            mut router: impl axum::ServiceExt<
                Request<Body>,
                Response = axum::response::Response,
                Error = Infallible,
            >,
            request: Request<Body>,
        ) -> axum::response::Response {
            router.call(request).await.unwrap()
        }

        let s = state(&app).await;
        let path = "/api/v1/github/app/install";
        let (status, registration) = call(
            &s,
            Method::POST,
            path,
            Some(json!({"name": "Custom App", "hub_url": "https://gw.example"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{registration}");
        let registration = crate::db::github::registration().await.unwrap().unwrap();
        let body = Body::from_stream(futures::stream::iter([
            Ok(Bytes::from_static(b"{\"name\":")),
            Err(io::Error::other("fixture stream failure")),
        ]));
        let request_id = "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81";
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("host", "gw.example")
            .header("content-type", "application/json")
            .header("content-length", "20")
            .header("x-orbit-request-id", request_id)
            .extension(ConnectInfo(SocketAddr::from((
                crate::api::tests::SERVING_IP,
                0,
            ))))
            .body(body)
            .unwrap();
        let response = send(app.into_router(), request).await;
        let saved = crate::db::github::registration().await.unwrap().unwrap();
        assert_eq!(saved.name, registration.name);
        assert!(
            saved.state_hash == registration.state_hash,
            "registration was replaced"
        );
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()["x-orbit-request-id"], request_id);
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error["error"]["code"], "bad_request");
        assert!(!error.to_string().contains("fixture"));

        let listed = activities(&s, &format!("?request_id={request_id}")).await;
        let rows = listed["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["command"], "github:app:install");
        assert_eq!(rows[0]["status"], "failed");
        assert_eq!(rows[0]["error_code"], "bad_request");
        assert!(rows[0]["message"].is_null());
        let (status, shown) = call(
            &s,
            Method::GET,
            &format!("/api/v1/activities/{}", rows[0]["id"]),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert!(shown["data"]["properties"]["input"].is_null());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn audit_keeps_only_approved_input_fields(app: Application) {
        let s = state(&app).await;
        for (path, method, command, input, kept) in [
            (
                "/api/v1/database-connections/missing/query?sql=fixture-query",
                Method::POST,
                "database:query",
                json!({"sql": "SELECT 'fixture-query'", "write": false}),
                Value::Null,
            ),
            (
                "/api/v1/database-connections/missing/query",
                Method::POST,
                "database:query",
                json!({"sql": "DELETE FROM fixture_table", "write": true}),
                Value::Null,
            ),
            (
                "/api/v1/instances/999/environment/CUSTOM",
                Method::PUT,
                "env:update",
                json!({"value": "fixture-env", "other": "fixture-extra"}),
                Value::Null,
            ),
            (
                "/api/v1/processes",
                Method::POST,
                "process:create",
                json!({"name": "worker", "command": ["echo", "fixture-arg"],
                    "environment": {"CUSTOM": "fixture-env"}, "unknown": "fixture-extra"}),
                json!({"name": "worker"}),
            ),
            (
                "/api/v1/schedules",
                Method::POST,
                "schedule:create",
                json!({"target_type": "instance", "target_id": 99, "name": "backup",
                    "calendar": "daily", "start": false, "timeout_seconds": 60,
                    "command": "fixture-command"}),
                json!({"target_type": "instance", "target_id": 99, "name": "backup",
                    "calendar": "daily", "start": false, "timeout_seconds": 60}),
            ),
            (
                "/api/v1/database-connections",
                Method::POST,
                "database:create",
                json!({"slug": "store", "server": "pg", "instance_id": 99,
                    "database": {"password": "fixture-password"}}),
                json!({"slug": "store", "server": "pg", "instance_id": 99}),
            ),
            (
                "/api/v1/instances/99/deploy-steps",
                Method::POST,
                "instance:deploy-step:create",
                json!({"name": "build", "phase": "before", "required": true,
                    "timeout_seconds": 60, "command": "fixture-command"}),
                json!({"name": "build", "phase": "before", "required": true, "timeout_seconds": 60}),
            ),
            (
                "/api/v1/instances/99/deploy-steps/build",
                Method::PATCH,
                "instance:deploy-step:update",
                json!({"phase": "after", "required": false,
                    "timeout_seconds": 120, "command": "fixture-command"}),
                json!({"phase": "after", "required": false, "timeout_seconds": 120}),
            ),
        ] {
            call(&s, method, path, Some(input)).await;
            let row = crate::db::activities::list(
                &Filter {
                    command: Some(command),
                    ..Filter::default()
                },
                1,
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
            assert_eq!(row.properties["input"], kept, "{command}");
            assert_eq!(row.properties["query"], json!({}), "{command}");
            assert!(!serde_json::to_string(&row).unwrap().contains("fixture"));
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn firewall_rule_calls_filter_by_the_specific_target(app: Application) {
        let s = state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/n1/firewall-rules/99",
            None,
        )
        .await;
        let body = activities(&s, "?target_type=firewall_rule&target_id=99").await;
        let rows = body["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{body}");
        assert_eq!(rows[0]["target_type"], "firewall_rule");
        assert_eq!(rows[0]["target_id"], "99");
        assert_eq!(rows[0]["target_node"], "n1");
        assert_eq!(activities(&s, "?target_type=node&target_id=n1").await, body);
    }

    #[laravel::test(app = crate::app::testing_mcp)]
    async fn activity_node_filter_matches_tools_schedules_and_database_servers(app: Application) {
        use crate::db;

        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        db::databases::upsert_server("pg", "pgsql", "n1", "18", 5432, now)
            .await
            .unwrap()
            .unwrap();
        for insert in [
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                 VALUES (1, 'app', 'app', 'app', 'internal', 'none', ?1, ?1)",
            "INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
                 VALUES (1, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'dev', 'running', ?1, ?1)",
            "INSERT INTO tools (id, node, manager, package, status, created_at, updated_at)
                 VALUES (101, (SELECT id FROM nodes WHERE name = 'n1'), 'apt', 'jq', 'installed', ?1, ?1)",
        ] {
            db::sql(insert).unwrap().bind(db::ts(now)).update().await.unwrap();
        }
        db::schedules::save(&db::schedules::Schedule {
            id: "schedule-1".into(),
            instance_id: Some(1),
            node: None,
            working_directory: None,
            user: None,
            project_schedule_id: None,
            name: "backup".into(),
            calendar: "daily".into(),
            command: "true".into(),
            timeout_seconds: 60,
            desired_timer_state: "disabled".into(),
            status: "active".into(),
            failed_step: None,
            error_code: None,
            created_at: now,
            updated_at: now,
            last_run: Default::default(),
        })
        .await
        .unwrap();

        let response = s
            .app
            .post("/mcp")
            .json(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": "database-server-update",
                    "arguments": {"server": "pg", "require_password": true},
                },
            }))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let reply: Value = serde_json::from_str(&response.text()).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");

        for (method, path, input, http_status, command, kind, id, status) in [
            (
                Method::PATCH,
                "/api/v1/database-servers/pg",
                Some(json!({"require_password": true})),
                StatusCode::UNPROCESSABLE_ENTITY,
                "database:server:update",
                "database_server",
                "pg",
                "failed",
            ),
            (
                Method::GET,
                "/api/v1/schedules/schedule-1",
                None,
                StatusCode::OK,
                "schedule:show",
                "schedule",
                "schedule-1",
                "succeeded",
            ),
            (
                Method::GET,
                "/api/v1/tools/101",
                None,
                StatusCode::OK,
                "tool:show",
                "tool",
                "101",
                "succeeded",
            ),
        ] {
            let (response_status, response) = call(&s, method, path, input).await;
            assert_eq!(response_status, http_status, "{path}: {response}");
            let result = activities(
                &s,
                &format!("?target_type=node&target_id=n1&include_reads=true&command={command}"),
            )
            .await;
            let rows = result["data"].as_array().unwrap();
            let expected = if command == "database:server:update" {
                2
            } else {
                1
            };
            assert_eq!(rows.len(), expected, "{command}: {result}");
            for row in rows {
                assert_eq!(row["status"], status);
                assert_eq!(row["target_type"], kind);
                assert_eq!(row["target_id"], id);
                assert_eq!(row["target_node"], "n1");
                assert!(row["operation_id"].is_null());
            }
        }
    }

    #[laravel::test(app = crate::app::testing_mcp)]
    async fn mcp_and_http_share_audit_fields_and_read_sampling(app: Application) {
        let s = state(&app).await;
        let mcp = |name, arguments| {
            json!({"jsonrpc": "2.0", "id": 1,
            "method": "tools/call", "params": {"name": name, "arguments": arguments}})
        };
        for (method, path, tool, args) in [
            (
                Method::GET,
                "/api/v1/operations?status=failed",
                "operation-list",
                json!({"status": "failed"}),
            ),
            (
                Method::DELETE,
                "/api/v1/github/app",
                "github-app-destroy",
                json!({}),
            ),
        ] {
            s.app.request(method, path).await;
            s.app.post("/mcp").json(mcp(tool, args)).await;
        }
        let rows = crate::db::activities::list(
            &Filter {
                command: Some("operation:list"),
                include_reads: true,
                ..Filter::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].properties["query"], json!({"status": "failed"}));

        let mut rows = crate::db::activities::list(
            &Filter {
                command: Some("github:app:destroy"),
                ..Filter::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        for row in &mut rows {
            assert_eq!(
                row.caller_node.as_deref(),
                Some(crate::api::tests::SERVING_NODE)
            );
            row.id = 0;
            row.created_at = chrono::DateTime::UNIX_EPOCH;
            row.request_id.clear();
            row.duration_ms = None;
        }
        assert_eq!(
            serde_json::to_value(&rows[0]).unwrap(),
            serde_json::to_value(&rows[1]).unwrap()
        );
        assert_eq!(rows[0].properties["method"], "DELETE");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_refused_mcp_tool_records_the_wireguard_caller(app: Application) {
        use crate::db::{self, activities};
        let s = state(&app).await;
        db::insert_node("operator", "ssh.example.com", &[], Utc::now())
            .await
            .unwrap();
        db::access::set_address("operator", Some("10.44.0.40"))
            .await
            .unwrap();
        let reply = s.app.post("/mcp").with_ip([10, 44, 0, 40])
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "github-app-destroy", "arguments": {"payload": "fixture-input"}}}))
            .await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
        let id = reply.header("x-orbit-request-id").unwrap();
        let rows = activities::list(
            &Filter {
                request_id: Some(id),
                ..Filter::default()
            },
            1,
        )
        .await
        .unwrap();
        let row = &rows[0];
        assert_eq!(row.command, "github:app:destroy");
        assert_eq!(row.error_code.as_deref(), Some("node_access.required"));
        assert_eq!(row.caller_node.as_deref(), Some("operator"));
        assert_eq!(row.caller_ip.as_deref(), Some("10.44.0.40"));
        assert!(row.properties["input"].is_null());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn refused_calls_are_recorded_and_bad_filters_refused(app: Application) {
        let s = state(&app).await;
        let response = s.app.get("/api/v1/nodes").with_ip([10, 44, 0, 99]).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = activities(&s, "?status=failed").await;
        assert_eq!(body["data"][0]["error_code"], "peer.identity_unknown");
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
            assert_eq!(body["error"]["code"], "validation.failed");
        }
        // A failed activity:list is recorded; a successful one is not.
        let failed = activities(&s, "?command=activity:list").await;
        assert_eq!(failed["data"].as_array().unwrap().len(), 9);
    }

    /// A request that was refused before Orbit knew its caller is not the Hub's own work. It has one caller for all of them, and
    /// the scrape shows neither the address nor anything else of the request.
    #[laravel::test(app = crate::app::testing_mcp)]
    async fn a_command_counts_for_its_node_the_hub_or_an_unknown_caller(app: Application) {
        const SENT: &str = "synthetic-secret";
        let s = state(&app).await;
        let stranger = [10, 44, 0, 99];
        let path = format!("/api/v1/nodes/{SENT}?token={SENT}");
        let refused = s.app.get(&path).with_ip(stranger).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let tool = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "node-show", "arguments": {"node": SENT}}});
        let refused = s.app.request(Method::POST, "/mcp").with_ip(stranger);
        assert_eq!(refused.json(tool).await.status(), StatusCode::FORBIDDEN);
        // The serving node asks for a node that is not there, and the Hub records work of its own.
        call(&s, Method::GET, "/api/v1/nodes/missing", None).await;
        activities::insert(&activities::NewActivity {
            request_id: uuid::Uuid::new_v4().to_string(),
            command: "release:alert".into(),
            method: "INTERNAL".into(),
            path: "/api/v1/hub".into(),
            status: "failed",
            http_status: None,
            error_code: Some("release.alert_webhook_failed".into()),
            message: None,
            caller_node: None,
            caller_ip: None,
            target_node: None,
            target_type: None,
            target_id: None,
            operation_id: None,
            duration_ms: 1,
            properties: json!({}),
            created_at: Utc::now(),
        })
        .await
        .unwrap();

        let all = crate::db::counters::read().await.unwrap();
        let counted = all.commands.iter().filter(|one| one.value > 0);
        let counted: Vec<_> = counted
            .map(|one| (one.labels.each_ref().map(String::as_str), one.value))
            .collect();
        let node = orbit_hub_core::testing::SERVING_NODE;
        let mut expected = [
            (["node:show", node, "failed"], 1),
            (["node:show", "unknown", "failed"], 2),
            (["release:alert", "orbit", "failed"], 1),
        ];
        expected.sort();
        assert_eq!(counted, expected);
        let refusals = all.command_errors.iter();
        let mut refusals = refusals.filter(|one| one.labels[1] == "peer.identity_unknown");
        assert_eq!(refusals.next().map(|one| one.value), Some(2));
        let shown = format!("{all:?}");
        assert!(
            !shown.contains(SENT) && !shown.contains("10.44."),
            "{shown}"
        );
    }

    #[laravel::test(app = crate::app::testing_mcp)]
    async fn mcp_lists_and_shows_activity(app: Application) {
        let s = state(&app).await;
        call(&s, Method::GET, "/api/v1/nodes/missing", None).await;
        let mcp = |name: &'static str, arguments: Value| {
            let s = s.clone();
            async move {
                let res = s
                    .app
                    .request(Method::POST, "/mcp")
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
        assert_eq!(body["status"], 404);
        let (error, body) = mcp("activity-show", json!({"activity": 999})).await;
        assert!(error);
        assert_eq!(body["status"], 404);
        let (error, body) = mcp("activity-list", json!({"limit": 0})).await;
        assert!(error);
        assert_eq!(body["error"]["code"], "validation.failed");
    }
}
