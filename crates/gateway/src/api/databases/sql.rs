//! `database:tables` and `database:query`: one read or one write on a database, as its owner login, on the node that
//! runs its server (Orbit's `DatabaseConnectionsController::tables` and `::query`).
//!
//! Each call starts an Operation whose result is the agent's answer, as in Orbit. The SQL is the caller's: the Gateway
//! only passes it to the agent, which holds every SQL rule (`database.sql_multiple_statements`,
//! `database.write_required`, the read allowlist, the size limits). The SQL is never stored: the Operation's input
//! names the database and the kind of call only, as Orbit keeps `sql` out of the recorded input.

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use laravel::container::Inject;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{claim_server, ensure_no_running_server_op, ensure_server_free, find, kind, settled};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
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

/// The login part of every `database.read`, `database.write` and `database.import`: the engine
/// driver, private address and port the server publishes on, and the database's owner login. Secret.
pub(super) fn login(d: &Database, server: &Server) -> ApiResult<Value> {
    let address = server.address.as_deref().ok_or_else(|| {
        ApiError::conflict(
            "database.server_inactive",
            format!("database server {} has no address yet", server.slug),
        )
    })?;
    Ok(json!({
        "driver": d.driver,
        "address": address,
        "port": server.port,
        "database": d.database,
        "username": d.username,
        "password": d.password.as_str(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TablesQuery {
    include: Option<String>,
}

/// `GET /database-connections/{database}/tables`: the database's tables; with `include=columns` each table with its
/// columns (Orbit's `database:schema`, which with `database:describe` this replaces).
pub(super) async fn tables(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    query: Result<Query<TablesQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(q) = query?;
    let mode = match q.include.as_deref() {
        None => "tables",
        Some("columns") => "schema",
        Some(_) => return Err(ApiError::validation("include", "include must be columns")),
    };
    let (d, server) = ready(&state, &slug).await?;
    let mut params = login(&d, &server)?;
    params["mode"] = json!(mode);
    let node = server.node.clone();
    let op = crate::api::transaction(async || {
        ensure_server_free(&state, server.id).await?;
        let input = json!({
            "server_id": server.id,
            "slug": d.slug,
            "database": d.database,
            "mode": mode,
        });
        Ok(operations::record(&node, kind::READ, input).await?)
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        operations::send_action(&s, &node, action::DATABASE_READ, params).await
    });
    Ok(accepted(op))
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
/// `database.read` (at most 500 rows, read-only); with it a `database.write` that answers the row count.
pub(super) async fn query(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Result<Json<QueryBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let write = write_flag(body.write.as_ref())?;
    let (d, server) = ready(&state, &slug).await?;
    let mut params = login(&d, &server)?;
    params["sql"] = json!(body.sql);
    let node = server.node.clone();
    let (op_kind, action) = if write {
        (kind::WRITE, action::DATABASE_WRITE)
    } else {
        params["mode"] = json!("query");
        (kind::READ, action::DATABASE_READ)
    };
    let (op, claim) = crate::api::transaction(async || {
        // A write holds the server fence, as Orbit's `database.write` does; a read only checks that
        // no server Operation holds it, so reads run side by side.
        let claim = if write {
            let claim = claim_server(&state, server.id)?;
            ensure_no_running_server_op(server.id).await?;
            Some(claim)
        } else {
            ensure_server_free(&state, server.id).await?;
            None
        };
        let input = json!({
            "server_id": server.id,
            "slug": d.slug,
            "database": d.database,
            "mode": if write { "write" } else { "query" },
        });
        let op = operations::record(&node, op_kind, input).await?;
        Ok((op, claim))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let res = operations::send_action(&s, &node, action, params).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

#[cfg(test)]
pub(super) mod tests {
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
        db::record_heartbeat("db", "0.1.0", Utc::now())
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

    #[laravel::test(app = crate::app::testing)]
    async fn tables_take_include_columns_for_the_schema(app: Application) {
        let s = state(&app).await;
        let (status, _) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        active_database().await;
        let (status, _) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop/tables?include=rows",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        for (uri, mode) in [
            ("/api/v1/database-connections/shop/tables", "tables"),
            (
                "/api/v1/database-connections/shop/tables?include=columns",
                "schema",
            ),
        ] {
            let (status, res) = call(&s, Method::GET, uri, None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            assert_eq!(res["data"]["kind"], "database.read");
            assert_eq!(res["data"]["node"], "db");
            assert_eq!(res["data"]["input"]["mode"], mode);
            crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        }
        crate::api::tests::assert_operations_hold_none_of(&["shop-secret"]).await;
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

    #[laravel::test(app = crate::app::testing)]
    async fn query_reads_or_writes_and_never_stores_the_sql(app: Application) {
        let s = state(&app).await;
        let id = active_database().await;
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
        // The Gateway leaves every SQL rule to the agent: a write without `write` still starts the read.
        let (status, res) = call(
            &s,
            Method::POST,
            uri,
            Some(json!({"sql": "DELETE FROM secret_table"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database.read");
        assert_eq!(res["data"]["input"]["mode"], "query");
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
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
            crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        }
        crate::api::tests::assert_operations_hold_none_of(&["secret_table", "shop-secret"]).await;
        // A database that is not active takes no SQL.
        ddb::set_database_status(id, "failed", Utc::now())
            .await
            .unwrap();
        let (status, res) = call(&s, Method::POST, uri, Some(json!({"sql": "SELECT 1"}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.connection_inactive");
    }

    fn query_returning_sanctum_tokens() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, _| {
                if kind == orbit_proto::action::DATABASE_READ {
                    Ok(json!({
                        "columns": ["token"],
                        "rows": [
                            {"token": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}
                        ],
                        "row_count": 1,
                        "truncated": false
                    }))
                } else {
                    Ok(json!({}))
                }
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = query_returning_sanctum_tokens)]
    async fn database_query_returns_64_hex_tokens_intact(app: Application) {
        let s = state(&app).await;
        active_database().await;
        let seal_key = s.bus.agent().unwrap().seal_key("db");
        db::record_seal_key("db", &seal_key).await.unwrap();
        let (status, accepted) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop/query",
            Some(json!({"sql": "SELECT token FROM personal_access_tokens"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let done = crate::api::tests::finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["rows"][0]["token"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn valkey_connections_refuse_sql_and_mysql_connections_allow_sql(app: Application) {
        let s = state(&app).await;
        active_database().await;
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
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database.read");
    }
}
