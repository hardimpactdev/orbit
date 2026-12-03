//! Candidate admission for the fixed PostgreSQL tables operation. The other
//! database candidates share the authorization, replay and executor gate here.
use std::net::SocketAddr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::db::AnyTransaction;
use laravel::routing::Routing;
use orbit_executor_core::{action::Action, seal};
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::Value;

use super::engine as worker;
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
        route.get(
            "/v1/database-connections/{database_connection}/tables",
            tables,
        );
    });
}

async fn tables(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    headers: HeaderMap,
) -> Response {
    handle(peer, &slug, ingress, &headers, TABLES, |_| {
        Ok(json!({"mode":"tables","table":null}))
    })
    .await
}

pub(super) struct Candidate {
    pub kind: &'static str,
    pub driver: &'static str,
    pub definition: &'static worker::Definition,
}

const TABLES: Candidate = Candidate {
    kind: "database.read",
    driver: "pgsql",
    definition: &ENGINE,
};

#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    id: i64,
    driver: String,
    pub database: Option<String>,
    node_id: Option<i64>,
    connection_node_id: Option<i64>,
    server_id: Option<i64>,
    process_id: Option<i64>,
    process_name: Option<String>,
    username: Option<String>,
    credentials: Option<String>,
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
    validate: impl FnOnce(&Connection) -> Result<Value, Answer>,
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
    validate: impl FnOnce(&Connection) -> Result<Value, Answer>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = gateway_nodes_access(&caller).await? {
        return Ok(answer);
    }
    let writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update database_connections set id=id where 0")
        .statement()
        .await?;
    let connection = tx
        .query(
            "select c.id, c.driver, c.database, c.node_id as connection_node_id, c.username,
                s.id as server_id, p.id as process_id, p.name as process_name,
                case when c.driver='redis' then s.root_password else c.password end as credentials,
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
    let keys = headers.get_all("idempotency-key");
    let mut keys = keys.iter();
    let mut keyed = None;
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
        keyed = Some((key, fingerprint));
    }

    let Some(node) = connection
        .node_id
        .filter(|_| connection.driver == candidate.driver)
    else {
        return Ok(outside_scope());
    };
    let mut intent = match validate(&connection) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let (Some(server), Some(process), Some(name), Some(database), Some(ciphertext)) = (
        connection.server_id,
        connection.process_id,
        connection.process_name,
        connection.database,
        connection.credentials,
    ) else {
        return Ok(outside_scope());
    };
    let user = if candidate.driver == "redis" {
        "default".to_owned()
    } else {
        let Some(user) = connection.username else {
            return Ok(outside_scope());
        };
        user
    };
    if credential(&ciphertext).is_none() {
        return Ok(executor_unavailable("credentials_unavailable"));
    }
    let report = tokio::time::timeout(std::time::Duration::from_secs(3), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    let action = candidate.definition.steps[1].action;
    if !advertises(report.as_ref(), action.name()) {
        return Ok(executor_unavailable("missing_capability"));
    }
    if recipient(node).is_none()
        || (action == Action::PostgresCatalogRead && catalog_keys().is_none())
    {
        return Ok(executor_unavailable("recipient_unavailable"));
    }
    let fence = format!("database_connection:{}", connection.id);
    if tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
        and (lock_key in (?,?,?) or (target_type='database_connection' and target_id=?)) limit 1",
        )
        .bind(&fence)
        .bind(format!("database_server:{server}"))
        .bind(format!("process:{process}"))
        .bind(connection.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        ));
    }
    let now = engine::now();
    if let Some(assignment) = intent
        .as_object_mut()
        .and_then(|input| input.remove("assignment"))
    {
        let encrypted = laravel::crypt::encrypt_string(&assignment.to_string())
            .map_err(|_| intent_invalid())?;
        let id = tx
            .query(
                "insert into database_execution_intents
            (target_type,target_id,node_id,payload,created_at,updated_at)
            values ('database_connection',?,?,?,?,?) returning id",
            )
            .bind(connection.id)
            .bind(node)
            .bind(encrypted)
            .bind(&now)
            .bind(&now)
            .insert_returning_id()
            .await?
            .ok_or_else(intent_invalid)?;
        intent["intent_id"] = json!(id);
    }
    intent["connection_id"] = json!(connection.id);
    intent["connection_node_id"] = json!(connection.connection_node_id);
    intent["driver"] = json!(candidate.driver);
    intent["server_id"] = json!(server);
    intent["node_id"] = json!(node);
    intent["process_id"] = json!(process);
    intent["container"] = json!(format!("orbit-process-{process}-{name}"));
    intent["database"] = json!(database);
    intent["user"] = json!(user);
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(candidate.kind).bind(connection.id).bind(node).bind(intent.to_string()).bind(request)
        .bind(keyed.as_ref().map(|(key,_)| *key)).bind(keyed.as_ref().map(|(_,digest)| digest.as_str()))
        .bind(fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
    worker::record_start(&mut tx, id, candidate.definition).await?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let data = operation_data(&mut tx, id, false).await?;
    tx.commit().await?;
    drop(writer);
    if engine::publish_start(id).await.is_err() {
        tracing::error!(
            operation = id,
            "Database connection start publish was not confirmed"
        );
    }
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":data,"meta":{"request_id":request}}),
        None,
    ))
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
            && report
                .features
                .iter()
                .any(|name| name == "docker.container.read_membership")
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
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
mod tests {
    use super::*;

    #[test]
    fn executor_report_requires_both_actions_and_first_answer_replay() {
        let mut report: NodeCapabilities = serde_json::from_value(json!({
            "actions": ["docker.container.read"],
            "node_targets": [],
            "features": ["docker.container.read_replay", "docker.container.read_membership"],
            "version": "test",
            "clock_synchronized": true
        }))
        .unwrap();
        assert!(!advertises(None, ENGINE.steps[1].action.name()));
        assert!(!advertises(Some(&report), ENGINE.steps[1].action.name()));
        report
            .actions
            .push(ENGINE.steps[1].action.name().to_owned());
        assert!(advertises(Some(&report), ENGINE.steps[1].action.name()));
        report.features.clear();
        assert!(!advertises(Some(&report), ENGINE.steps[1].action.name()));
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

pub(super) fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.connection_intent_invalid")
}

pub(super) fn recipient(node: i64) -> Option<String> {
    std::env::var(format!("SPIKE_DATABASE_RECIPIENT_{node}"))
        .ok()
        .filter(|key| seal::contributory(key))
}

fn credential(ciphertext: &str) -> Option<String> {
    laravel::crypt::decrypt_string(ciphertext)
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= 1024 && !value.contains('\0'))
}

fn catalog_keys() -> Option<(String, [u8; 32])> {
    let public = std::env::var("SPIKE_DATABASE_CATALOG_PUBLIC").ok()?;
    let path = std::env::var_os("SPIKE_DATABASE_CATALOG_KEY_FILE")?;
    let private = std::fs::read_to_string(path).ok()?;
    let private = STANDARD.decode(private.trim()).ok()?.try_into().ok()?;
    seal::contributory(&public).then_some((public, private))
}

pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if !matches!(
        action,
        Action::PostgresCatalogRead | Action::PostgresRowUpdate | Action::ValkeyConfigRead
    ) {
        return Ok(None);
    }
    let id = intent["connection_id"]
        .as_i64()
        .ok_or_else(intent_invalid)?;
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let node = intent["node_id"].as_i64().ok_or_else(intent_invalid)?;
    let recipient = recipient(node).ok_or_else(intent_invalid)?;
    let db = gateway_db()?;
    let ciphertext = db
        .query(
            "select case when c.driver='redis' then s.root_password else c.password end
         from database_connections c join database_servers s on s.id=c.database_server_id
         where c.id=? and s.id=? and s.node_id=? and s.process_id=?",
        )
        .bind(id)
        .bind(server)
        .bind(node)
        .bind(intent["process_id"].as_i64().ok_or_else(intent_invalid)?)
        .scalar::<String>()
        .await?
        .ok_or_else(intent_invalid)?;
    let password = credential(&ciphertext).ok_or_else(intent_invalid)?;
    let mut secret = json!({"password":password});
    if action == Action::PostgresRowUpdate {
        let encrypted = db
            .query(
                "select payload from database_execution_intents
            where id=? and target_type='database_connection' and target_id=? and node_id=?",
            )
            .bind(intent["intent_id"].as_i64().ok_or_else(intent_invalid)?)
            .bind(id)
            .bind(node)
            .scalar::<String>()
            .await?
            .ok_or_else(intent_invalid)?;
        let decrypted = laravel::crypt::decrypt_string(&encrypted).map_err(|_| intent_invalid())?;
        let assignment: Value = serde_json::from_str(&decrypted).map_err(|_| intent_invalid())?;
        for key in ["key", "value"] {
            secret[key] = json!(assignment[key].as_i64().ok_or_else(intent_invalid)?);
        }
    }
    Ok(Some((recipient, secret)))
}

pub(super) const INSPECT: worker::StepDefinition = worker::StepDefinition {
    name: "inspect-container",
    action: Action::DockerContainerRead,
    budget_ms: 30_000,
    resend_ms: 10_000,
    order_input: |intent, _| {
        Ok(
            json!({"name":intent["container"],"timeout_seconds":5,"replay":"first",
        "labels":["orbit.managed","orbit.container.kind","orbit.process.id"]}),
        )
    },
    evidence: super::server_close::inspect_evidence,
    failure_code: |_| "database.server_command_failed",
};

pub(super) fn fence(intent: &Value) -> Option<String> {
    intent["connection_id"]
        .as_i64()
        .map(|id| format!("database_connection:{id}"))
}

pub(super) fn run(intent: &Value, previous: Option<&Value>, port: u16) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(intent_invalid)?;
    Ok(json!({"id":proof["id"],"started_at":proof["started_at"],"port":port,"user":intent["user"]}))
}

pub(super) fn output(outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    serde_json::from_str(&stdout).ok()
}

pub(super) fn same_run(previous: Option<&Value>, output: &Value) -> Option<()> {
    let proof = previous?;
    (proof["id"] == output["id"] && proof["started_at"] == output["started_at"]).then_some(())
}

pub(super) fn project_result<'a>(
    _: &'a mut AnyTransaction<'_>,
    _: &'a Value,
    proof: &'a Value,
) -> worker::Projection<'a> {
    Box::pin(async move { Ok(proof.clone()) })
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: "database.read",
    fence,
    steps: &[
        INSPECT,
        worker::StepDefinition {
            name: "read-tables",
            action: Action::PostgresCatalogRead,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, previous| {
                let (public, _) = catalog_keys().ok_or_else(intent_invalid)?;
                Ok(
                    json!({"run":run(intent, previous, 5432)?,"database":intent["database"],
                "selector":"tables_current_schema","seal_to":public}),
                )
            },
            evidence: |intent, previous, outcome| {
                let output = output(outcome)?;
                same_run(previous, &output)?;
                if output["database"] != intent["database"] {
                    return None;
                }
                let (_, private) = catalog_keys()?;
                let clear = seal::unseal(private, output["sealed"].as_str()?).ok()?;
                let catalog: Value = serde_json::from_slice(&clear).ok()?;
                let tables = catalog["tables"].as_array()?;
                if catalog["truncated"] != false
                    || tables.len() > 500
                    || !tables.iter().all(Value::is_string)
                {
                    return None;
                }
                Some(json!({"tables":tables}))
            },
            failure_code: |_| "database.query_failed",
        },
    ],
    project: project_result,
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok("Run the read") })),
};
