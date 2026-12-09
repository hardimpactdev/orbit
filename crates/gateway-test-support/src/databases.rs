//! Database fixtures shared by resource and Gateway integration tests.
use crate::{TestState, call, finished};
use axum::http::{Method, StatusCode};
use chrono::Utc;
use orbit_gateway_core::{
    AppState,
    db::{self, databases as ddb},
};
use orbit_proto::rpc;
use serde_json::{Value, json};
/// An active database `shop` (password `shop-secret`) on server `pg` on the online node `db`.
pub async fn active_database() -> i64 {
    db::insert_node("db", "h", &["database".into()], Utc::now())
        .await
        .expect("valid Gateway test fixture");
    db::set_role("db", "database", "active", Utc::now())
        .await
        .expect("valid Gateway test fixture");
    orbit_gateway_core::presence::test_seen("db", "0.1.0", Utc::now())
        .await
        .expect("valid Gateway test fixture");
    let server = ddb::upsert_server("pg", "pgsql", "db", "18", 5432, Utc::now())
        .await
        .expect("valid Gateway test fixture")
        .expect("valid Gateway test fixture");
    ddb::set_server_active(server, "10.0.0.5", None, Utc::now())
        .await
        .expect("valid Gateway test fixture");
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
    .expect("valid Gateway test fixture")
    .expect("valid Gateway test fixture");
    ddb::set_database_status(id, "active", Utc::now())
        .await
        .expect("valid Gateway test fixture");
    id
}

/// [`active_database`] with the fake agent's seal key on node `db`.
pub async fn reachable_database(s: &crate::TestState) -> i64 {
    let id = active_database().await;
    let key = s
        .bus
        .agent()
        .expect("valid Gateway test fixture")
        .seal_key("db");
    db::record_seal_key("db", &key)
        .await
        .expect("valid Gateway test fixture");
    id
}

pub fn set_reading_agent(s: &mut AppState, delay: std::time::Duration) {
    let agent = orbit_gateway_core::bus::fake::Agent::new(|kind, params| {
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
        orbit_gateway_core::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
            .with_agent(agent)
            .with_call_delay(delay),
    );
}

pub async fn active_agent_pg_server(agent: &orbit_gateway_core::bus::fake::Agent) -> i64 {
    let now = Utc::now();
    db::insert_node("db", "10.0.0.5", &["database".into()], now)
        .await
        .expect("valid Gateway test fixture");
    db::set_role("db", "database", "active", now)
        .await
        .expect("valid Gateway test fixture");
    db::record_seal_key("db", &agent.seal_key("db"))
        .await
        .expect("valid Gateway test fixture");
    orbit_gateway_core::presence::test_seen("db", "0.1.0", now)
        .await
        .expect("valid Gateway test fixture");
    let pg_server = ddb::upsert_server("pg", "pgsql", "db", "18", 5432, now)
        .await
        .expect("valid Gateway test fixture")
        .expect("valid Gateway test fixture");
    ddb::root_password(pg_server, "pg-admin-secret")
        .await
        .expect("valid Gateway test fixture");
    ddb::set_server_active(pg_server, "10.0.0.5", Some("10.253.0.1"), now)
        .await
        .expect("valid Gateway test fixture");
    pg_server
}

pub async fn pg_with_instance(s: &TestState) -> i64 {
    let agent = s.bus.agent().expect("valid Gateway test fixture").clone();
    active_agent_pg_server(&agent).await;
    crate::instance_on("db", "shop", "laravel-app", "active").await
}

pub async fn create(s: &TestState, body: Value) -> Value {
    let (status, res) = call(s, Method::POST, "/api/v1/database-connections", Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(
        s,
        res["data"]["id"]
            .as_str()
            .expect("valid Gateway test fixture"),
    )
    .await
}

pub async fn destroy(s: &TestState, slug: &str) -> Value {
    let (status, res) = call(
        s,
        Method::DELETE,
        &format!("/api/v1/database-connections/{slug}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(
        s,
        res["data"]["id"]
            .as_str()
            .expect("valid Gateway test fixture"),
    )
    .await
}
