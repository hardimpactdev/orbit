//! `database:tables` and `database:query`: one read or one write on a database, as its owner login, on the node that
//! runs its server (Orbit's `DatabaseConnectionsController::tables` and `::query`).
//!
//! A read (`tables`, or `query` without `write`) is a call to the agent over request/reply ([`orbit_proto::rpc`]) and
//! answers `200 OK` with the result, with no Operation. A write starts a `database.write` Operation (`202 Accepted`) and
//! holds the server fence while it runs. The SQL is the caller's: the Gateway only passes it to the agent, which holds
//! every SQL rule (`database.sql_multiple_statements`, `database.write_required`, the read allowlist, the size limits).
//! The SQL is never stored: a write's Operation input names the database and the kind of call only, as Orbit keeps
//! `sql` out of the recorded input.

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use laravel::container::Inject;
use orbit_proto::{action, rpc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{claim_server, ensure_no_running_server_op, ensure_server_free, find, kind, settled};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, data},
    db::databases::{Database, Server},
    operations,
};

/// The database, active and on a reachable SQL server: what a read or write needs. Answers its server.
async fn ready(state: &AppState, slug: &str) -> ApiResult<(Database, Server)> {
    let d = find(slug).await?;
    let server = settled(state, &d).await?;
    if !matches!(d.driver.as_str(), "pgsql" | "mysql") {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "SQL queries and tables require a PostgreSQL or MySQL Database server.",
        ));
    }
    if d.status != "active" {
        return Err(ApiError::conflict(
            "database.connection_inactive",
            format!("database {slug} is {}", d.status),
        ));
    }
    Ok((d, server))
}

/// The login of every database read, `database.write` and `database.import`: the engine driver, private address and
/// port the server publishes on, and the database's owner login. Secret.
pub(super) fn login(d: &Database, server: &Server) -> ApiResult<rpc::DatabaseLogin> {
    let address = server.address.as_deref().ok_or_else(|| {
        ApiError::conflict(
            "database.server_inactive",
            format!("database server {} has no address yet", server.slug),
        )
    })?;
    let driver = match d.driver.as_str() {
        "pgsql" => rpc::SqlDriver::Pgsql,
        "mysql" => rpc::SqlDriver::Mysql,
        _ => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "database.driver_unsupported",
                "SQL queries and tables require a PostgreSQL or MySQL Database server.",
            ));
        }
    };
    Ok(rpc::DatabaseLogin {
        driver,
        address: address.to_owned(),
        port: u16::try_from(server.port).map_err(|_| {
            ApiError::conflict(
                "database.server_inactive",
                format!("database server {} has no valid port", server.slug),
            )
        })?,
        database: d.database.clone(),
        username: d.username.clone(),
        password: d.password.as_str().to_owned(),
    })
}

/// The agent's refusal or failure of a read as an HTTP error that keeps the agent's code: a refused or failed statement
/// is the caller's (`422`); a server that refuses the login, or a node that does not answer, is `502`.
fn read_failed(message: String) -> ApiError {
    const CALLER: &[&str] = &[
        "validation.failed",
        "database.sql_multiple_statements",
        "database.write_required",
        "database.query_refused",
        "database.query_failed",
    ];
    const SERVER: &[&str] = &["database.connect_failed"];
    let code = message.split_once(':').map_or("", |(code, _)| code);
    if let Some(code) = CALLER.iter().find(|c| **c == code) {
        return ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message);
    }
    let code = SERVER
        .iter()
        .find(|c| **c == code)
        .copied()
        .unwrap_or("database.read_failed");
    ApiError::new(StatusCode::BAD_GATEWAY, code, message)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TablesQuery {
    include: Option<String>,
}

/// `GET /database-connections/{database}/tables`: the database's tables; with `include=columns` each table with its
/// columns (Orbit's `database:schema`, which with `database:describe` this replaces). A read takes no server fence; it
/// is refused only while a server Operation holds the server.
pub(super) async fn tables(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    query: Result<Query<TablesQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(q) = query?;
    let columns = match q.include.as_deref() {
        None => false,
        Some("columns") => true,
        Some(_) => return Err(ApiError::validation("include", "include must be columns")),
    };
    let (d, server) = ready(&state, &slug).await?;
    let login = login(&d, &server)?;
    ensure_server_free(&state, server.id).await?;
    let node = &server.node;
    Ok(if columns {
        let reply = operations::call(&state, node, &rpc::DatabaseSchema { login }).await;
        data(reply.map_err(read_failed)?).into_response()
    } else {
        let reply = operations::call(&state, node, &rpc::DatabaseTables { login }).await;
        data(reply.map_err(read_failed)?).into_response()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QueryBody {
    sql: String,
    #[serde(default)]
    write: Option<Value>,
}

/// Orbit's `write` flag (`QueryDatabaseConnectionRequest`): true, false, 1, 0, "1" or "0".
fn write_flag(value: Option<&Value>) -> ApiResult<bool> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(v) if v.as_i64() == Some(1) || v.as_str() == Some("1") => Ok(true),
        Some(v) if v.as_i64() == Some(0) || v.as_str() == Some("0") => Ok(false),
        Some(_) => Err(ApiError::validation(
            "write",
            "The write field must be true or false.",
        )),
    }
}

/// `POST /database-connections/{database}/query` with `{"sql", "write"?}`: one statement. Without `write` it is a
/// read-only `database.query` call (at most 500 rows) that answers `200 OK` with its rows; with it a `database.write`
/// Operation (`202 Accepted`) that answers the row count.
pub(super) async fn query(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Result<Json<QueryBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let write = write_flag(body.write.as_ref())?;
    let (d, server) = ready(&state, &slug).await?;
    let login = login(&d, &server)?;
    let node = server.node.clone();
    if !write {
        // A read only checks that no server Operation holds the server, so reads run side by side.
        ensure_server_free(&state, server.id).await?;
        let call = rpc::DatabaseQuery {
            login,
            sql: body.sql,
        };
        let rows = operations::call(&state, &node, &call)
            .await
            .map_err(read_failed)?;
        return Ok(data(rows).into_response());
    }
    let mut params = serde_json::to_value(&login)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    params["sql"] = json!(body.sql);
    let (op, claim) = crate::api::transaction(async || {
        // A write holds the server fence, as Orbit's `database.write` does.
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        let input = json!({
            "server_id": server.id,
            "slug": d.slug,
            "database": d.database,
            "mode": "write",
        });
        let op = operations::record(&node, kind::WRITE, input).await?;
        Ok((op, claim))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let res = operations::send_action(&s, &node, action::DATABASE_WRITE, params).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

#[cfg(test)]
pub(super) mod tests {
    use crate::api::tests::GatewayRequests;
    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;

    use super::*;
    use crate::{
        api::tests::{call, state},
        db::{self, databases as ddb},
    };

    /// An active database `shop` (password `shop-secret`) on server `pg` on the online node `db`.
    pub(crate) async fn active_database() -> i64 {
        db::insert_node("db", "h", &["database".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("db", "database", "active", Utc::now())
            .await
            .unwrap();
        crate::presence::test_seen("db", "0.1.0", Utc::now())
            .await
            .unwrap();
        let server = ddb::upsert_server("pg", "pgsql", "db", "18", 5432, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_active(server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();
        let id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop",
                driver: "pgsql",
                server_id: server,
                database: "shop",
                locale: None,
                username: "shop",
                password: "shop-secret",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(id, "active", Utc::now())
            .await
            .unwrap();
        id
    }

    /// The test Gateway's fake agent: tables `orders`, a schema of `orders`, query rows with a Sanctum token, and a
    /// refused read for SQL that names `refused`.
    fn reading_agent() -> Application {
        crate::app::testing_mcp_with(|s| set_reading_agent(s, std::time::Duration::ZERO))
    }

    fn slow_reading_agent() -> Application {
        crate::app::testing_mcp_with(|s| set_reading_agent(s, std::time::Duration::from_secs(135)))
    }

    fn set_reading_agent(s: &mut AppState, delay: std::time::Duration) {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            match kind {
                rpc::kind::DATABASE_TABLES => Ok(json!({"tables": ["orders"]})),
                rpc::kind::DATABASE_SCHEMA => Ok(json!({"tables": [{"name": "orders", "columns": [
                    {"name": "id", "type": "bigint", "nullable": false, "default": null, "primary": true}]}]})),
                rpc::kind::DATABASE_QUERY if params["sql"] == "SELECT refused" => {
                    Err("database.query_refused: The read calls a statement, verb or function that a read may not use.".into())
                }
                rpc::kind::DATABASE_QUERY if params["sql"] == "SELECT slow_failure" => {
                    Err("database.query_failed: the statement reached its limit".into())
                }
                rpc::kind::DATABASE_QUERY => Ok(json!({
                    "columns": ["token"],
                    "rows": [{"token": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}],
                    "row_count": 1,
                    "truncated": false
                })),
                _ => Ok(json!({})),
            }
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
                .with_agent(agent)
                .with_call_delay(delay),
        );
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

    /// [`active_database`] with the fake agent's seal key on node `db`.
    async fn reachable_database(s: &crate::api::tests::TestState) -> i64 {
        let id = active_database().await;
        let key = s.bus.agent().unwrap().seal_key("db");
        db::record_seal_key("db", &key).await.unwrap();
        id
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
    async fn tables_answer_at_once_with_no_operation(app: Application) {
        let s = state(&app).await;
        let (status, _) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        reachable_database(&s).await;
        let (status, _) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables?include=rows",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, res) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"], json!({"tables": ["orders"]}));
        let (status, res) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables?include=columns",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["tables"][0]["columns"][0]["type"], "bigint");
        assert_eq!(crate::api::tests::operation_count().await, 0);
        // Each read is a sealed call to the server's node with the owner login.
        let agent = s.bus.agent().unwrap();
        let kinds: Vec<_> = agent.runs().into_iter().map(|r| r.kind).collect();
        assert_eq!(kinds, ["database.tables", "database.schema"]);
        assert_eq!(agent.runs()[0].params["login"]["password"], "shop-secret");
        for wire in agent.wire_orders() {
            assert_eq!(wire.node, "db");
            assert!(
                !serde_json::to_string(&wire.order)
                    .unwrap()
                    .contains("shop-secret")
            );
        }
        // The agent dials the address the server publishes on; without one there is nothing to reach.
        db::sql("UPDATE database_servers SET address = NULL")
            .unwrap()
            .update()
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.server_inactive");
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

    /// A node whose agent never answers a call: the read fails as a bad gateway, with no Operation.
    #[laravel::test(app = crate::app::testing)]
    async fn a_read_on_a_node_that_cannot_answer_is_a_bad_gateway(app: Application) {
        let s = state(&app).await;
        active_database().await;
        let (status, res) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
        assert_eq!(res["error"]["code"], "database.read_failed");
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = reading_agent)]
    async fn valkey_connections_refuse_sql_and_mysql_connections_allow_sql(app: Application) {
        let s = state(&app).await;
        reachable_database(&s).await;
        let vk_server = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_active(vk_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();
        let vk_id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "cache",
                driver: "redis",
                server_id: vk_server,
                database: "0",
                locale: None,
                username: "cache",
                password: "vk-secret",
                acl_rules: Some(
                    "on ~app:* resetchannels -@all +@read -@admin -@dangerous -function -script",
                ),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(vk_id, "active", Utc::now())
            .await
            .unwrap();

        for (method, uri, body) in [
            (
                Method::GET,
                "/api/v1/database-connections/cache/tables",
                None,
            ),
            (
                Method::POST,
                "/api/v1/database-connections/cache/query",
                Some(json!({"sql": "SELECT 1"})),
            ),
        ] {
            let (status, res) = call(&s, method, uri, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {res}");
            assert_eq!(res["error"]["code"], "database.driver_unsupported");
        }

        let my_server = ddb::upsert_server("my", "mysql", "db", "8.4", 3306, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_active(my_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();
        let my_id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "billing",
                driver: "mysql",
                server_id: my_server,
                database: "billing",
                locale: None,
                username: "billing",
                password: "my-secret",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(my_id, "active", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/billing/tables",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["tables"], json!(["orders"]));
    }
}
