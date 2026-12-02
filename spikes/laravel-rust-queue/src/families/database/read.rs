//! Candidate admission for the fixed PostgreSQL tables operation. The other
//! database candidates share the authorization, replay and executor gate here.
use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::routing::Routing;
use orbit_nats::machine::NodeCapabilities;
use serde_json::json;

use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_db, gateway_nodes_access, request_id, respond,
    },
    engine,
    firewall::operation_data,
    firewall_ingress::PhpIngress,
};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.get("/v1/database-connections/{database_connection}/tables", tables);
    });
}

async fn tables(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    headers: HeaderMap,
) -> Response {
    handle(peer, &slug, ingress, &headers, TABLES, |_| Ok(())).await
}

pub(super) struct Candidate {
    pub kind: &'static str,
    pub driver: &'static str,
    pub action: &'static str,
}

const TABLES: Candidate = Candidate {
    kind: "database.read",
    driver: "pgsql",
    action: "postgres.catalog.read",
};

#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    id: i64,
    driver: String,
    pub database: Option<String>,
    node_id: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct StoredOperation {
    id: i64,
    idempotency_fingerprint: Option<String>,
    target_id: i64,
    target_type: String,
}

pub(super) async fn handle(
    peer: SocketAddr,
    slug: &str,
    ingress: Option<Extension<PhpIngress>>,
    headers: &HeaderMap,
    candidate: Candidate,
    validate: impl FnOnce(&Connection) -> Result<(), Answer>,
) -> Response {
    let request = request_id(headers);
    let answer = admit(peer, slug, ingress, headers, &request, candidate, validate)
        .await
        .unwrap_or_else(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
    respond(answer.0, &request, answer.1)
}

// The stock controller authorizes against the active Gateway before admitting
// any of these operations. The managed server supplies placement, not authority.
async fn admit(
    peer: SocketAddr,
    slug: &str,
    ingress: Option<Extension<PhpIngress>>,
    headers: &HeaderMap,
    request: &str,
    candidate: Candidate,
    validate: impl FnOnce(&Connection) -> Result<(), Answer>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let db = gateway_db()?;
    let connection = db
        .query(
            "select c.id, c.driver, c.database,
                case when c.owner_instance_id is null and s.status = 'active'
                     and n.status = 'active' and s.driver = c.driver and p.runtime = 'docker'
                     and p.owner_type = ? and p.owner_id = s.node_id
                     and p.status = 'active' and p.desired_state = 'running'
                     and p.id > 0 and p.name glob '[a-z0-9]*' and p.name glob '*[a-z0-9]'
                     and p.name not glob '*[^a-z0-9-]*'
                     and case when json_valid(p.runtime_config)
                         then json_type(p.runtime_config, '$.image') = 'text'
                            and json_extract(p.runtime_config, '$.image') <> '' else 0 end
                     and c.database is not null and c.database <> ''
                     and (c.driver <> 'pgsql' or
                        (c.username is not null and c.username <> '' and c.password is not null))
                     and (c.driver <> 'redis' or s.root_password <> '')
                then s.node_id end as node_id
             from database_connections c
             left join database_servers s on s.id = c.database_server_id
             left join processes p on p.id = s.process_id
             left join nodes n on n.id = s.node_id
             where c.slug = ?",
        )
        .bind(r"App\Models\Node")
        .bind(slug.to_owned())
        .select_one_as::<Connection>()
        .await?;
    let Some(connection) = connection else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ));
    };
    if let Some(answer) = gateway_nodes_access(&caller).await? {
        return Ok(answer);
    }

    let keys = headers.get_all("idempotency-key");
    let mut keys = keys.iter();
    if let Some(header) = keys.next() {
        let key = header.to_str().ok().filter(|key| valid_key(key));
        let Some(key) = key.filter(|_| keys.next().is_none()) else {
            return Ok(validation(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            ));
        };
        // The private listener installs the fingerprint made by PHP from the
        // original request. A TCP caller cannot supply this trusted value.
        let Some(fingerprint) = ingress.and_then(|Extension(ingress)| ingress.fingerprint) else {
            return Ok(validation(
                "Idempotency-Key",
                "A keyed request requires PHP Gateway ingress.",
            ));
        };
        let mut tx = db.begin().await?;
        let existing = tx
            .query(
                "select id, idempotency_fingerprint, target_id, target_type from operations
                 where kind = ? and idempotency_key = ? limit 1",
            )
            .bind(candidate.kind)
            .bind(key.to_owned())
            .select_one_as::<StoredOperation>()
            .await?;
        if let Some(existing) = existing {
            if existing.idempotency_fingerprint.as_deref() != Some(fingerprint.as_str())
                || existing.target_type != "database_connection"
                || existing.target_id != connection.id
            {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "operation.idempotency_conflict",
                    "This operation kind already has the Idempotency-Key with another target or input.",
                    json!({}),
                ));
            }
            let data = operation_data(&mut tx, existing.id, true).await?;
            tx.commit().await?;
            return Ok((
                StatusCode::ACCEPTED,
                json!({"data": data, "meta": {"request_id": request}}),
                None,
            ));
        }
    }

    if let Err(answer) = validate(&connection) {
        return Ok(answer);
    }
    let Some(node) = connection
        .node_id
        .filter(|_| connection.driver == candidate.driver)
    else {
        return Ok(outside_scope());
    };

    // The operation must have a usable complete executor path before the
    // Gateway can create an intent, take a fence or send the Docker read.
    let report = tokio::time::timeout(std::time::Duration::from_secs(3), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    if !advertises(report.as_ref(), candidate.action) {
        return Ok(executor_unavailable("missing_capability"));
    }
    // A report alone cannot enable execution. There is still no deployed
    // sealed credential contract, operation worker or cross-runtime fence.
    Ok(executor_unavailable("worker_unavailable"))
}

fn advertises(report: Option<&NodeCapabilities>, action: &str) -> bool {
    report.is_some_and(|report| {
        report
            .actions
            .iter()
            .any(|name| name == "docker.container.read")
            && report
                .features
                .iter()
                .any(|name| name == "docker.container.read_replay")
            && report.actions.iter().any(|name| name == action)
    })
}

fn executor_unavailable(reason: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot execute this database operation through the candidate Gateway.",
        json!({"reason": reason}),
    )
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub(super) fn validation(field: &'static str, message: &'static str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({(field): [message]}),
    )
}

pub(super) fn outside_scope() -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.candidate_scope_unsupported",
        "This database request is outside the candidate operation scope.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executor_report_requires_both_actions_and_first_answer_replay() {
        let mut report: NodeCapabilities = serde_json::from_value(json!({
            "actions": ["docker.container.read"],
            "node_targets": [],
            "features": ["docker.container.read_replay"],
            "version": "test",
            "clock_synchronized": true
        }))
        .unwrap();
        assert!(!advertises(None, TABLES.action));
        assert!(!advertises(Some(&report), TABLES.action));
        report.actions.push(TABLES.action.to_owned());
        assert!(advertises(Some(&report), TABLES.action));
        report.features.clear();
        assert!(!advertises(Some(&report), TABLES.action));
    }

    #[test]
    fn keys_follow_the_gateway_header_alphabet_and_limit() {
        assert!(valid_key("db:tables_1.2-a"));
        for key in ["", "a,b", "a b", "á"] {
            assert!(!valid_key(key));
        }
        assert!(!valid_key(&"a".repeat(129)));
    }
}
