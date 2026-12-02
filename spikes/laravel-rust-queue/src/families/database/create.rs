use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::{db::AnyTransaction, routing::Routing};
use orbit_executor_core::action::Action;
use orbit_nats::machine::NodeCapabilities;
use serde::Deserializer as _;
use serde::de::{MapAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, active_peer, error, gateway_access, gateway_db, request_id, respond},
    engine,
    firewall_ingress::PhpIngress,
};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/database-connections", create);
    });
}

async fn create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = request_id(&headers);
    let result = async {
        let mut tx = match admission(peer, &ingress, &headers, "database.create", &request).await? {
            Ok(tx) => tx,
            Err(answer) => return Ok(answer),
        };
        let input = match object(&body, &["slug", "driver", "node_id", "host", "port", "database", "path",
            "username", "password", "server", "instance_id", "patterns", "allow", "locale", "test_processes"]) {
            Ok(input) => input,
            Err(message) => return Ok(invalid("body", message)),
        };
        let Some(slug) = input.get("slug").and_then(Value::as_str).filter(|value| valid_slug(value)) else {
            return Ok(invalid("slug", "The slug must be a valid Database connection slug."));
        };
        if !input.contains_key("server") {
            return Ok(outside_scope());
        }
        let Some(server) = input.get("server").and_then(Value::as_str).filter(|value| valid_slug(value)) else {
            return Ok(invalid("server", "The server must be a valid Database server slug."));
        };
        if input.keys().any(|key| !matches!(key.as_str(), "slug" | "server")) {
            return Ok(outside_scope());
        }
        let Some(target) = tx.query("select s.id, s.node_id, s.driver, s.status, p.runtime as process_runtime
            from database_servers s left join processes p on p.id=s.process_id where s.slug=?")
            .bind(server).select_one_as::<Server>().await? else {
            return Ok(problem(StatusCode::NOT_FOUND, "database.server_missing",
                &format!("Database server [{server}] does not exist.")));
        };
        if target.status != "active" {
            return Ok(problem(StatusCode::CONFLICT, "database.server_inactive",
                &format!("Database server [{server}] is not active. Run database:server:create again to finish it.")));
        }
        if target.driver != "pgsql" || target.process_runtime.as_deref() != Some("docker") {
            return Ok(outside_scope());
        }
        if tx.query("select id from operations where status not in ('succeeded','failed','cancelled','interrupted')
                    and ((kind='database.destroy' and target_type='database_server' and target_id=?)
                    or (kind='instance.destroy' and exists
                        (select 1 from json_each(input,'$.direct_destroy.database.servers') as s
                         where s.type='object' and json_extract(s.value,'$.server_id')=?))) limit 1")
            .bind(target.id).bind(target.id).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database.server_in_use",
                "Database removal is unfinished on this server."));
        }
        let database = slug.replace('-', "_");
        if system_database(&database) {
            return Ok(system_database_error());
        }
        if tx.query("select id from database_connections where slug=?").bind(slug)
            .scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database.slug_conflict",
                &format!("Database connection [{slug}] already exists.")));
        }
        if tx.query("select id from database_connections where database_server_id=?
                     and (database=? or (test_processes is not null and test_database is not null and exists
                         (with recursive slots(n) as (select 1 union all select n+1 from slots where n<32)
                          select 1 from slots where n<=test_processes and (test_database=? or test_database || '_test_' || n=?)))) limit 1")
            .bind(target.id).bind(&database).bind(&database).bind(&database).scalar::<i64>().await?.is_some() {
            return Ok(name_conflict(server, &database));
        }
        if reserved_role(&database) {
            return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, "database.user_reserved",
                &format!("User [{database}] is the server's admin login or a system role. Orbit never makes or changes it.")));
        }
        // Short names use the database name verbatim. Longer names are refused at the
        // executor gate without generating a role or reserving any names.
        if database.len() <= 32 && tx.query("select c.id from database_connections c
                where c.database_server_id=? and (c.username=? or exists
                    (select 1 from database_users u where u.database_connection_id=c.id and u.username=?)) limit 1")
            .bind(target.id).bind(&database).bind(&database).scalar::<i64>().await?.is_some() {
            return Ok(name_conflict(server, &database));
        }
        drop(tx);
        Ok(executor_unavailable(target.node_id, &[Action::DockerContainerRead, Action::PostgresRoleEnsure,
            Action::PostgresDatabaseEnsure], "PostgreSQL create").await)
    }.await;
    finish("database.create", &request, result)
}

#[derive(laravel::db::FromRow)]
struct Server {
    id: i64,
    node_id: i64,
    driver: String,
    status: String,
    process_runtime: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Replay {
    id: i64,
    fingerprint: Option<String>,
}

/// The Unix ingress supplies PHP's trusted caller and fingerprint. Replay is a
/// read of an existing intent and precedes target lookup and request validation.
pub(super) async fn admission(
    peer: SocketAddr,
    ingress: &PhpIngress,
    headers: &HeaderMap,
    kind: &'static str,
    request: &str,
) -> laravel::Result<Result<AnyTransaction<'static>, Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    if let Some(answer) = gateway_access(&caller).await? {
        return Ok(Err(answer));
    }
    let mut tx = gateway_db()?.begin().await?;
    if headers.contains_key("idempotency-key") {
        let key = headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok());
        let Some(key) = key.filter(|value| valid_key(value)) else {
            return Ok(Err(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            )));
        };
        if headers.get_all("idempotency-key").iter().count() != 1 || ingress.fingerprint.is_none() {
            return Ok(Err(invalid(
                "Idempotency-Key",
                "The request must have one trusted idempotency identity.",
            )));
        }
        let existing = tx.query("select id,idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
            union all select a.operation_id,a.fingerprint from operation_idempotency_aliases a
            join operations o on o.id=a.operation_id and o.kind=a.kind where a.kind=? and a.key=? limit 1")
            .bind(kind).bind(key).bind(kind).bind(key).select_one_as::<Replay>().await?;
        if let Some(existing) = existing {
            if existing.fingerprint != ingress.fingerprint {
                return Ok(Err(problem(
                    StatusCode::CONFLICT,
                    "operation.idempotency_conflict",
                    "This operation kind already has the Idempotency-Key with another target or input.",
                )));
            }
            let data = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
            return Ok(Err((
                StatusCode::ACCEPTED,
                json!({"data":data,"meta":{"request_id":request}}),
                None,
            )));
        }
    }
    Ok(Ok(tx))
}

pub(super) fn object(body: &[u8], allowed: &[&str]) -> Result<Map<String, Value>, &'static str> {
    const MALFORMED: &str = "The request body must be a valid JSON object.";
    const DUPLICATE: &str = "The request body contains duplicate top-level keys.";
    const UNKNOWN: &str = "The request body contains unsupported top-level keys.";

    struct ObjectVisitor;

    impl<'de> Visitor<'de> for ObjectVisitor {
        type Value = (Map<String, Value>, bool);

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            let mut duplicate = false;
            while let Some((key, value)) = source.next_entry()? {
                duplicate |= fields.insert(key, value).is_some();
            }
            Ok((fields, duplicate))
        }
    }

    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let mut decoder = serde_json::Deserializer::from_slice(body);
    let (fields, duplicate) = decoder
        .deserialize_map(ObjectVisitor)
        .map_err(|_| MALFORMED)?;
    decoder.end().map_err(|_| MALFORMED)?;
    if duplicate {
        return Err(DUPLICATE);
    }
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(UNKNOWN);
    }
    Ok(fields)
}

pub(super) fn valid_slug(value: &str) -> bool {
    value.len() <= 63
        && value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn valid_key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
}

pub(super) fn system_database(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "mysql" | "sys" | "performance_schema" | "information_schema" | "postgres"
    ) || name.starts_with("template")
}

pub(super) fn reserved_role(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "postgres"
            | "public"
            | "none"
            | "current_user"
            | "session_user"
            | "current_role"
            | "system_user"
    ) || name.starts_with("pg_")
}

pub(super) fn system_database_error() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.system_database",
        "System databases and prefixes cannot be removed.",
    )
}

fn name_conflict(server: &str, name: &str) -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.name_conflict",
        &format!("Database server [{server}] already has a database or user named [{name}]."),
    )
}

pub(super) fn outside_scope() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.candidate_scope",
        "This database request is outside the Rust candidate scope.",
    )
}

pub(super) fn problem(status: StatusCode, code: &'static str, message: &str) -> Answer {
    error(status, code, message, json!({}))
}

pub(super) fn invalid(field: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({(field): [message]}),
    )
}

pub(super) fn finish(kind: &str, request: &str, result: laravel::Result<Answer>) -> Response {
    let (status, body, _) = result.unwrap_or_else(|_| {
        tracing::warn!(
            kind,
            "Database candidate admission could not read Gateway state"
        );
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
        )
    });
    respond(status, request, body)
}

/// ADR 0275 capability lookup uses the shared engine's NATS subject contract.
/// Even a complete report of landed actions cannot attest the missing guards.
pub(super) async fn executor_unavailable(node: i64, actions: &[Action], operation: &str) -> Answer {
    let report =
        tokio::time::timeout(std::time::Duration::from_secs(2), engine::node_report(node)).await;
    let report = report
        .ok()
        .and_then(Result::ok)
        .and_then(|value| serde_json::from_value::<NodeCapabilities>(value).ok());
    let reason = if reports_actions(report.as_ref(), actions) {
        "The guarded executor contract is unavailable."
    } else {
        "The required Node executor capabilities are unavailable."
    };
    problem(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        &format!("{operation}: {reason}"),
    )
}

fn reports_actions(report: Option<&NodeCapabilities>, required: &[Action]) -> bool {
    report.is_some_and(|report| {
        required.iter().all(|action| {
            let name = action.name();
            report.actions.iter().any(|action| action == name)
                && report.node_targets.iter().any(|target| target == name)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_ambiguous_request_objects() {
        assert!(object(br#"{"slug":"fixture"}"#, &["slug"]).is_ok());
        assert!(object(br#"{"slug":"first","slu\u0067":"second"}"#, &["slug"]).is_err());
        assert!(object(br#"{"extra":true}"#, &["slug"]).is_err());
        assert!(object(br#"[] "#, &["slug"]).is_err());
        assert!(object(br#"{}{}"#, &["slug"]).is_err());
    }

    #[test]
    fn validates_slugs_and_keys() {
        assert!(valid_slug("db-42"));
        for bad in ["", "A", "two--parts", "dash-", "-dash", "a_b"] {
            assert!(!valid_slug(bad));
        }
        assert!(valid_key("db:retry-1.0_test"));
        assert!(!valid_key("split key"));
        assert!(!valid_key(&"a".repeat(129)));
    }

    #[test]
    fn rejects_system_names() {
        assert!(system_database("POSTGRES"));
        assert!(system_database("template_other"));
        assert!(reserved_role("PG_other"));
        assert!(!reserved_role("project_pg_user"));
    }

    #[test]
    fn requires_node_target_capability() {
        let required = [Action::DockerContainerRead, Action::PostgresRoleEnsure];
        let actions = required
            .iter()
            .map(|action| action.name().to_owned())
            .collect();
        let mut report = NodeCapabilities {
            actions,
            node_targets: vec![Action::DockerContainerRead.name().to_owned()],
            features: vec![],
            version: "fixture".into(),
            clock_synchronized: None,
        };
        assert!(!reports_actions(None, &required));
        assert!(!reports_actions(Some(&report), &required));
        report.node_targets.clone_from(&report.actions);
        assert!(reports_actions(Some(&report), &required));
    }
}
