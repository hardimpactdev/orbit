use std::{net::SocketAddr, time::Duration};

use laravel::{
    axum::{
        Extension,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
    routing::Routing,
};
use orbit_executor_core::action::Action;
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::{Value, json};

use super::engine as worker;
use super::server_create::{accepted, authorize, blocked, key, missing, reject, replay, server};
use crate::{
    activity_http::{self, gateway_db},
    engine, firewall,
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database_server.destroy";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete(
            "/v1/database-servers/{slug}",
            super::server_close_public::dispatch,
        );
    });
}

pub(super) async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(KIND, &request, async {
        if let Some(denied) = authorize(peer).await? {
            return Ok(denied);
        }
        let writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        // Obtain the SQLite write reservation before checking replay and dependents.
        tx.query("update database_servers set id=id where 0").statement().await?;
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let Some(server) = server(&mut tx, &slug).await? else { return Ok(missing()) };
        if tx.query("select id from database_connections where database_server_id=? limit 1")
            .bind(server.id).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "database.server_in_use",
                "The server still holds databases. Destroy their connections first."));
        }
        if let Some(kind) = tx.query("select kind from operations where target_type='database_server'
             and target_id=? and status in ('queued','running','waiting')
             and kind in ('database_server.create','database_server.destroy') order by id limit 1")
            .bind(server.id).scalar::<String>().await? {
            return Ok(reject(StatusCode::CONFLICT, "database.server_busy", pending_message(&kind)));
        }
        let process = if let Some(id) = server.process_id {
            tx.query("select id, name, runtime, owner_type, owner_id from processes where id=?")
                .bind(id).select_one_as::<Process>().await?
        } else {
            None
        };
        if let Some(process) = &process
            && tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
                .bind(format!("process:{}", process.id)).scalar::<i64>().await?.is_some()
        {
            return Ok(reject(StatusCode::CONFLICT, "operation.target_busy",
                "An engine run holds a Process this removal would delete."));
        }
        if tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
            .bind(format!("database_server:{}", server.id)).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        let keyed = key(&headers, &ingress);
        let host_backed = process.is_some();
        let operation = if let Some(process) = process {
            let Some(name) = process.container(server.node_id) else {
                return Ok(reject(StatusCode::CONFLICT, "database.server_intent_invalid",
                    "Server removal does not match its admitted Node and Process."));
            };
            if !executor_ready(server.node_id).await {
                tx.rollback().await?;
                drop(writer);
                return Ok(blocked(server.node_id, &[Action::DockerContainerRead.name(), Action::DockerContainerEnsure.name()],
                    "authoritative Docker absence and deletion fenced by recorded ownership and exact container ID").await);
            }
            admit_container(&mut tx, server.id, server.node_id, process.id, &name, &request, keyed).await?
        } else {
            remove_record(&mut tx, server.id, server.node_id, &request, keyed).await?
        };
        let data = firewall::operation_data(&mut tx, operation, false).await?;
        tx.commit().await?;
        drop(writer);
        if host_backed
            && let Err(error) = engine::publish_start(operation).await
        {
            tracing::error!(operation, %error, "Database server removal start publish was not confirmed");
        }
        Ok(accepted(data, &request))
    }.await)
}

#[derive(laravel::db::FromRow)]
struct Process {
    id: i64,
    name: String,
    runtime: String,
    owner_type: String,
    owner_id: i64,
}

impl Process {
    fn container(&self, node: i64) -> Option<String> {
        let safe_name = self
            .name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && self
                .name
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && self
                .name
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'));
        let container = format!("orbit-process-{}-{}", self.id, self.name);
        (safe_name
            && container.len() <= 128
            && self.runtime == "docker"
            && self.id > 0
            && self.owner_type == r"App\Models\Node"
            && self.owner_id == node)
            .then_some(container)
    }
}

const OWNER_LABELS: [&str; 3] = ["orbit.managed", "orbit.container.kind", "orbit.process.id"];
const CONTRACT_FEATURES: [&str; 4] = [
    "docker.container.expected_id",
    "docker.container.read_presence",
    "docker.container.read_membership",
    "docker.container.read_replay",
];

async fn executor_ready(node: i64) -> bool {
    tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|row| serde_json::from_value::<NodeCapabilities>(row).ok())
        .is_some_and(|report| {
            [Action::DockerContainerRead, Action::DockerContainerEnsure]
                .iter()
                .all(|action| {
                    report.actions.iter().any(|entry| entry == action.name())
                        && report
                            .node_targets
                            .iter()
                            .any(|entry| entry == action.name())
                })
                && CONTRACT_FEATURES
                    .iter()
                    .all(|feature| report.features.iter().any(|entry| entry == feature))
        })
}

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.server_intent_invalid")
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| {
        intent["server_id"]
            .as_i64()
            .map(|id| format!("database_server:{id}"))
    },
    steps: &[
        worker::StepDefinition {
            name: "inspect-container",
            action: Action::DockerContainerRead,
            budget_ms: 30_000,
            resend_ms: 10_000,
            order_input: inspect_input,
            evidence: inspect_evidence,
            failure_code: |_| "database.server_remove_failed",
        },
        worker::StepDefinition {
            name: "remove-container",
            action: Action::DockerContainerEnsure,
            budget_ms: 120_000,
            resend_ms: 100_000,
            order_input: remove_input,
            evidence: remove_evidence,
            failure_code: removal_failure,
        },
    ],
    project: |tx, intent, _| Box::pin(project_success(tx, intent)),
    project_failure: Some(|tx, intent, status, step, code| {
        Box::pin(project_failure(tx, intent, status, step, code))
    }),
};

fn inspect_input(intent: &Value, _: Option<&Value>) -> laravel::Result<Value> {
    let name = intent["container"].as_str().ok_or_else(intent_invalid)?;
    Ok(
        json!({"name":name, "timeout_seconds":5, "presence":true, "replay":"first", "labels":OWNER_LABELS}),
    )
}

fn inspect_evidence(intent: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    let observed: Value = serde_json::from_str(&stdout).ok()?;
    if observed.is_null() {
        return Some(json!({"expected_id":null}));
    }
    let id = observed["id"].as_str().filter(|id| full_id(id))?;
    let process = intent["process_id"].as_i64()?.to_string();
    let labels = &observed["labels"];
    if labels[OWNER_LABELS[0]] != "true"
        || labels[OWNER_LABELS[1]] != "process"
        || labels[OWNER_LABELS[2]].as_str() != Some(&process)
    {
        return None;
    }
    Some(json!({"expected_id":id}))
}

fn full_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn remove_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let name = intent["container"].as_str().ok_or_else(intent_invalid)?;
    let expected = previous
        .and_then(|proof| proof.get("expected_id"))
        .ok_or_else(intent_invalid)?;
    if !expected.is_null() && !expected.as_str().is_some_and(full_id) {
        return Err(intent_invalid());
    }
    Ok(
        json!({"name":name, "state":"absent", "expected_id":expected, "force":true, "timeout_seconds":90}),
    )
}

fn remove_evidence(_: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    matches!(outcome, Outcome::Applied { changes: 0 | 1 }).then(|| json!({"backend":"absent"}))
}

fn removal_failure(executor_code: Option<&str>) -> &'static str {
    match executor_code {
        Some("docker.readback_mismatch") => "database.server_remove_incomplete",
        _ => "database.server_remove_failed",
    }
}

async fn admit_container(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
    process: i64,
    container: &str,
    request: &str,
    keyed: Option<(&str, &str)>,
) -> laravel::Result<i64> {
    let now = timestamp();
    let input = json!({"server_id":server,"process_id":process,"container":container});
    let operation = tx.query("insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, status, sequence, attempts,
         triggered_by, request_id, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(input.to_string()).bind(request)
        .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
        .bind(format!("database_server:{server}")).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(intent_invalid)?;
    tx.query("update database_servers set status='removing', updated_at=? where id=?")
        .bind(&now)
        .bind(server)
        .statement()
        .await?;
    worker::record_start(tx, operation, &ENGINE).await?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    Ok(operation)
}

async fn project_success(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<Value> {
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
    let deleted = tx
        .query("delete from database_servers where id=? and process_id=?")
        .bind(server)
        .bind(process)
        .statement()
        .await?;
    if deleted.rows_affected() != 1 {
        return Err(intent_invalid());
    }
    tx.query("delete from processes where id=?")
        .bind(process)
        .statement()
        .await?;
    Ok(json!({"backend":"absent"}))
}

async fn project_failure(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
    status: &str,
    step: &str,
    code: &str,
) -> laravel::Result<&'static str> {
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
    let name = match step {
        "remove-container" if code == "database.server_remove_incomplete" => "Check it is gone",
        "inspect-container" | "remove-container" => "Remove the container",
        _ => return Err(intent_invalid()),
    };
    tx.query(
        "update database_servers set status='failed', error_code=?, failed_step=?, updated_at=?
              where id=? and process_id=?",
    )
    .bind(code)
    .bind((status == "failed").then_some(name))
    .bind(timestamp())
    .bind(server)
    .bind(process)
    .statement()
    .await?;
    Ok(name)
}

fn timestamp() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub(super) fn pending_message(kind: &str) -> &'static str {
    if kind == "database_server.create" {
        "The server has an unfinished create intent."
    } else {
        "The server has an unfinished removal intent."
    }
}

async fn remove_record(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
    request: &str,
    keyed: Option<(&str, &str)>,
) -> laravel::Result<i64> {
    let now = timestamp();
    let input = json!({"server_id":server,"process_id":null,"container":null});
    let result = json!({"backend":"absent"});
    let operation = tx.query("insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, result, status, sequence, attempts,
         triggered_by, request_id, idempotency_key, idempotency_fingerprint, started_at, finished_at, created_at, updated_at)
        values (1,?,'database_server',?,?,?,'[]',?,'succeeded',2,0,'operator',?,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(input.to_string()).bind(result.to_string()).bind(request)
        .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
        .bind(&now).bind(&now).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| laravel::abort_with(500, "database removal operation vanished"))?;
    let deleted = tx
        .query("delete from database_servers where id=? and
                (process_id is null or not exists (select 1 from processes where processes.id=database_servers.process_id))")
        .bind(server)
        .statement()
        .await?;
    if deleted.rows_affected() != 1 {
        return Err(laravel::abort_with(
            500,
            "database server changed during record removal",
        ));
    }
    Ok(operation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_removal_and_keyed_receipt_commit_together() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap();
        app.scope(async || {
            let conn = gateway_db().unwrap();
            conn.query("create table database_servers (id integer primary key, process_id integer)")
                .statement().await.unwrap();
            conn.query("create table operations (
                id integer primary key, operation_version integer, kind text, target_type text, target_id integer,
                node_id integer, input text, state text, result text, status text, sequence integer, attempts integer,
                triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text,
                started_at text, finished_at text, created_at text, updated_at text)")
                .statement().await.unwrap();
            conn.query("create table processes (id integer primary key)").statement().await.unwrap();
            conn.query("insert into processes values (9)").statement().await.unwrap();
            conn.query("insert into database_servers values (1,null), (2,9)").statement().await.unwrap();

            let mut tx = conn.begin().await.unwrap();
            let id = remove_record(&mut tx, 1, 3, "request", Some(("key", "digest"))).await.unwrap();
            tx.commit().await.unwrap();
            assert_eq!(conn.query("select id from database_servers where id=1").scalar::<i64>().await.unwrap(), None);
            assert_eq!(conn.query("select sequence from operations where id=? and status='succeeded'
                and idempotency_key='key' and idempotency_fingerprint='digest' and result=?")
                .bind(id).bind(json!({"backend":"absent"}).to_string()).scalar::<i64>().await.unwrap(), Some(2));

            let mut tx = conn.begin().await.unwrap();
            assert!(remove_record(&mut tx, 2, 3, "request", None).await.is_err());
            tx.rollback().await.unwrap();
            assert_eq!(conn.query("select count(*) from operations").scalar::<i64>().await.unwrap(), Some(1));
            assert_eq!(conn.query("select process_id from database_servers where id=2").scalar::<i64>().await.unwrap(), Some(9));
        }).await;
    }

    #[test]
    fn read_receipt_only_binds_owned_immutable_identity_or_authoritative_absence() {
        let intent = json!({"process_id":9,"container":"example"});
        let id = "a".repeat(64);
        let receipt = |labels: Value| Outcome::Output {
            stdout: json!({"id":id,"labels":labels}).to_string(),
        };
        let observed = inspect_evidence(
            &intent,
            None,
            receipt(json!({
                "orbit.managed":"true", "orbit.container.kind":"process", "orbit.process.id":"9"
            })),
        )
        .unwrap();
        assert_eq!(
            remove_input(&intent, Some(&observed)).unwrap()["expected_id"],
            id
        );
        assert!(inspect_evidence(&intent, None, receipt(json!({
            "orbit.managed":"true", "orbit.container.kind":"process", "orbit.process.id":"19"
        }))).is_none());
        assert!(inspect_evidence(&intent, None, Outcome::Applied { changes: 0 }).is_none());
        let absent = inspect_evidence(
            &intent,
            None,
            Outcome::Output {
                stdout: "null".into(),
            },
        )
        .unwrap();
        assert_eq!(
            remove_input(&intent, Some(&absent)).unwrap()["expected_id"],
            Value::Null
        );
        assert!(remove_input(&intent, Some(&json!({}))).is_err());
    }

    #[test]
    fn pending_server_intents_keep_distinct_stock_messages() {
        assert_eq!(
            pending_message("database_server.create"),
            "The server has an unfinished create intent."
        );
        assert_eq!(
            pending_message(KIND),
            "The server has an unfinished removal intent."
        );
    }
}
