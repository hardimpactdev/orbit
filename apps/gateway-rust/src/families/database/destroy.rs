//! `DELETE /api/v1/database-connections/{database_connection}`: the route, the connection it names, and the exact-run
//! evidence helpers `database.import` shares. The managed removal runs on the executor ([`worker`]); its admission is in
//! `public_destroy.rs`.

use laravel::axum::http::StatusCode;
use laravel::{db::AnyTransaction, routing::Routing};
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use super::public_destroy;
use crate::activity_http::{Answer, error};

pub(super) mod worker;

pub(super) const KIND: &str = "database.destroy";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete(
            "/v1/database-connections/{database_connection}",
            public_destroy::dispatch,
        );
    });
}

pub(super) fn connection_missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

/// The connection a removal names, with its server and whether an Instance attaches it.
#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    pub id: i64,
    pub server_id: Option<i64>,
    pub database: Option<String>,
    pub username: Option<String>,
    pub(super) test_database: Option<String>,
    pub(super) test_processes: Option<i64>,
    pub(super) attached: i64,
}

pub(super) async fn connection(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Connection>> {
    tx.query("select c.id,c.database,c.username,c.test_database,c.test_processes,c.database_server_id as server_id,
        exists (select 1 from database_connection_targets t where t.database_connection_id=c.id) as attached
        from database_connections c where c.slug=?")
        .bind(slug).select_one_as().await
}

pub(super) const LABELS: [&str; 3] = ["orbit.managed", "orbit.container.kind", "orbit.process.id"];

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.destroy_intent_invalid")
}

fn output(outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    serde_json::from_str(&stdout).ok()
}

pub(super) fn run_evidence(intent: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let seen = output(outcome)?;
    let id = seen["id"].as_str().filter(|id| {
        id.len() == 64
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })?;
    let start = seen["started_at"]
        .as_str()
        .filter(|start| start.ends_with('Z'))?;
    let process_id = intent["process_id"].as_i64()?.to_string();
    if seen["labels"][LABELS[0]] != "true"
        || seen["labels"][LABELS[1]] != "process"
        || seen["labels"][LABELS[2]] != process_id.as_str()
        || seen["status"] != "running"
        || seen["image"] != intent["image"]
    {
        return None;
    }
    let run = json!({"id":id,"started_at":start,"port":5432,"user":"postgres"});
    if intent
        .get("create_run")
        .is_some_and(|expected| !expected.is_null() && *expected != run)
    {
        return None;
    }
    Some(json!({"run":run}))
}

pub(super) fn postgres_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let previous = previous.ok_or_else(intent_invalid)?;
    let run = previous.get("run").ok_or_else(intent_invalid)?;
    let mut input = json!({
        "run":run,
        "database":intent["database"].as_str().ok_or_else(intent_invalid)?,
        "owner":intent["owner"].as_str().ok_or_else(intent_invalid)?,
    });
    if let Some(identity) = previous.get("identity") {
        input["identity"] = identity.clone();
    }
    Ok(input)
}

pub(super) fn guard_evidence(
    _: &Value,
    previous: Option<&Value>,
    outcome: Outcome,
) -> Option<Value> {
    let read = output(outcome)?;
    let system_id: u64 = read["system_id"].as_str()?.parse().ok()?;
    let epoch = read["epoch"].as_i64()?;
    let database_oid = u32::try_from(read["database_oid"].as_u64()?).ok()?;
    let role_oid = u32::try_from(read["role_oid"].as_u64()?).ok()?;
    if system_id == 0 || epoch <= 0 || database_oid < 16384 || role_oid < 16384 {
        return None;
    }
    let identity = json!({"system_id": system_id.to_string(), "epoch":epoch, "database_oid":database_oid, "role_oid":role_oid});
    Some(json!({"run":previous?.get("run")?, "identity":identity}))
}
