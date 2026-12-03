use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::{db::AnyTransaction, routing::Routing};
use orbit_executor_core::action::Action;
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::{Value, json};

use super::create::{
    finish, outside_scope, problem, reserved_role, system_database, system_database_error,
};
use super::server_create::{accepted, authorize, blocked, key, replay};
use super::{credentials, engine as worker, public_destroy};
use crate::{
    activity_http::{Answer, error, gateway_db, request_id},
    engine, firewall,
    firewall_ingress::PhpIngress,
};

pub(super) const KIND: &str = "database.destroy";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete(
            "/v1/database-connections/{database_connection}",
            public_destroy::dispatch,
        );
    });
}

pub(super) async fn destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
) -> Response {
    let request = request_id(&headers);
    let result = async {
        if let Some(answer) = authorize(peer).await? {
            return Ok(answer);
        }
        let writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        tx.query("update database_servers set id=id where 0").statement().await?;
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let Some(target) = connection(&mut tx, &slug).await? else {
            return Ok(connection_missing());
        };
        if let Some(answer) = public_destroy::dependency_guard(&mut tx, &slug, &target).await? {
            return Ok(answer);
        }
        let Some(server) = target.server_id else { return Ok(outside_scope()); };
        if target.database.as_deref().is_some_and(system_database) {
            return Ok(system_database_error());
        }
        if !target.standalone_postgres() {
            return Ok(outside_scope());
        }
        let (Some(node), Some(owner)) = (target.node_id, target.username.filter(|name| valid_identifier(name) && !reserved_role(name))) else {
            return Ok(ownership_unproven());
        };
        if create_name_conflict(&mut tx, server, target.id).await? {
            return Ok(ownership_unproven());
        }
        let exclusively_recorded = tx.query("select c.id from database_connections c where c.id=?
            and exists (select 1 from database_users u where u.database_connection_id=c.id and u.username=?)
            and not exists (select 1 from database_users u where u.database_connection_id=c.id and u.username<>?)
            and not exists (select 1 from database_connections other where other.id<>c.id and other.database_server_id=c.database_server_id
                and (other.database=c.database or other.username=? or exists
                    (select 1 from database_users u where u.database_connection_id=other.id and u.username=?)))")
            .bind(target.id).bind(&owner).bind(&owner).bind(&owner).bind(&owner)
            .scalar::<i64>().await?.is_some();
        if !exclusively_recorded {
            return Ok(ownership_unproven());
        }
        let Some(process) = tx.query(
            "select p.id from database_servers s join processes p on p.id=s.process_id
             where s.id=? and p.owner_type=? and p.owner_id=?"
        ).bind(server).bind(r"App\Models\Node").bind(node).scalar::<i64>().await? else {
            return Ok(ownership_unproven());
        };
        let Some(name) = target.process_name.as_ref().filter(|name|
            !name.is_empty() && name.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        ) else { return Ok(ownership_unproven()) };
        let container = format!("orbit-process-{process}-{name}");
        let Some(image) = target.process_image.as_deref() else { return Ok(ownership_unproven()) };
        let Some(database) = target.database.as_deref().filter(|name| name.len() <= 63) else {
            return Ok(ownership_unproven());
        };
        if owner.len() > 63 {
            return Ok(ownership_unproven());
        }
        let fence = format!("database_server:{server}");
        if tx.query("select id from operations where lock_key=? or (status in ('queued','running','waiting')
            and (lock_key in (?, ?) or (target_type='database_connection' and target_id=?)
                 or (target_type='database_server' and target_id=?))) limit 1")
            .bind(&fence).bind(format!("process:{process}")).bind(format!("database_connection:{}", target.id))
            .bind(target.id).bind(server).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        let recipient = credentials::recipient(node);
        let mut intent = json!({"server_id":server,"process_id":process,"connection_id":target.id,
            "container":container,"image":image,"database":database,"owner":owner,"recipient":recipient});
        let previous_drop = tx.query(
            "select dropped.output from operations operation
             join operation_engine_steps dropped on dropped.operation_id=operation.id
             where operation.kind='database.destroy' and operation.target_type='database_server'
               and operation.target_id=? and operation.node_id=? and operation.status in ('failed','cancelled','interrupted')
               and json_extract(operation.state,'$.engine.owner')='rust'
               and json_extract(operation.input,'$.connection_id')=?
               and json_extract(operation.input,'$.process_id')=?
               and json_extract(operation.input,'$.database')=?
               and json_extract(operation.input,'$.owner')=?
               and dropped.name='drop-database' and dropped.action='postgres.database.drop'
               and dropped.status='done' and dropped.first_order_expires_ms is not null
               and dropped.output is not null order by operation.id desc limit 1")
            .bind(server).bind(node).bind(target.id).bind(process).bind(database).bind(&owner)
            .scalar::<String>().await?;
        let (definition, actions, feature) = if let Some(previous_drop) = previous_drop {
            intent["recovery_binding"] = serde_json::from_str::<Value>(&previous_drop).map_err(|_| intent_invalid())?;
            (&RECOVERY, RECOVERY_ACTIONS.as_slice(), None)
        } else if let Some(created) = failed_create(&mut tx, server, node, &intent).await? {
            let Some((binding, original_run)) = created.binding() else {
                return Ok(ownership_unproven());
            };
            let before_database = binding["database_oid"].is_null();
            intent["create_binding"] = binding;
            intent["create_run"] = original_run;
            if before_database {
                (&CREATE_RECOVERY, RECOVERY_ACTIONS.as_slice(), Some("postgres.role.drop_create_binding"))
            } else {
                (&ENGINE, ACTIONS.as_slice(), Some("postgres.database.guard_create_binding"))
            }
        } else {
            (&ENGINE, ACTIONS.as_slice(), None)
        };
        if recipient.is_none() || !executor_ready_with(node, actions, feature).await {
            tx.rollback().await?;
            drop(writer);
            let action_names = actions.iter().map(|action| action.name()).collect::<Vec<_>>();
            return Ok(blocked(node, &action_names, "sealed PostgreSQL identity and guarded drop").await);
        }
        let now = engine::now();
        let keyed = key(&headers, &ingress);
        let operation = tx.query("insert into operations
            (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
             triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
            values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
            .bind(KIND).bind(server).bind(node).bind(intent.to_string()).bind(&request)
            .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
            .bind(&fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
        worker::record_start(&mut tx, operation, definition).await?;
        crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
        let data = firewall::operation_data(&mut tx, operation, false).await?;
        tx.commit().await?;
        drop(writer);
        if let Err(error) = engine::publish_start(operation).await {
            tracing::error!(operation, %error, "Database removal start publish was not confirmed");
        }
        Ok(accepted(data, &request))
    }.await;
    finish("database.destroy", &request, result)
}

#[derive(laravel::db::FromRow)]
struct FailedCreate {
    same_target: i64,
    attempt: Option<String>,
    inspected: Option<String>,
    role_absence: Option<String>,
    role: Option<String>,
    database: Option<String>,
}

impl FailedCreate {
    fn binding(&self) -> Option<(Value, Value)> {
        if self.same_target != 1 {
            return None;
        }
        let attempt = self.attempt.as_deref().filter(|attempt| {
            attempt.len() == 32
                && attempt
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })?;
        let parse = |text: Option<&str>| match text {
            Some(text) => serde_json::from_str::<Value>(text).ok(),
            None => Some(Value::Null),
        };
        let inspected = parse(self.inspected.as_deref())?;
        let original_run = if inspected.is_null() {
            Value::Null
        } else {
            json!({"id":inspected["id"].as_str()?,"started_at":inspected["started_at"].as_str()?,
                "port":5432,"user":"postgres"})
        };
        let role_absence = parse(self.role_absence.as_deref())?;
        let role = parse(self.role.as_deref())?;
        let database = parse(self.database.as_deref())?;
        let cluster = &role_absence["cluster"];
        if (!role.is_null() && (role["cluster"] != *cluster || role["role_oid"].as_u64()? < 16384))
            || (!database.is_null()
                && (database["cluster"] != *cluster
                    || role.is_null()
                    || database["role_oid"] != role["role_oid"]
                    || database["database_oid"].as_u64()? < 16384))
            || (!cluster.is_null() && original_run.is_null())
        {
            return None;
        }
        Some((
            json!({"attempt":attempt,"cluster":cluster,"role_oid":role["role_oid"],
            "database_oid":database["database_oid"]}),
            original_run,
        ))
    }
}

async fn failed_create(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
    intent: &Value,
) -> laravel::Result<Option<FailedCreate>> {
    tx.query(
        "select coalesce(o.target_id=? and o.node_id=?
            and json_extract(o.input,'$.process_id')=?
            and json_extract(o.input,'$.container')=?
            and json_extract(o.input,'$.database')=?
            and json_extract(o.input,'$.owner')=?
            and o.lock_key is null, 0) as same_target,
         json_extract(o.input,'$.create_attempt') as attempt,
         (select s.output from operation_engine_steps s where s.operation_id=o.id and s.name='inspect-container'
            and s.action='docker.container.read' and s.status='done' and s.first_order_expires_ms is not null) as inspected,
         (select s.output from operation_engine_steps s where s.operation_id=o.id and s.name='check-role-absence'
            and s.action='postgres.role.read' and s.status='done' and s.first_order_expires_ms is not null) as role_absence,
         (select s.output from operation_engine_steps s where s.operation_id=o.id and s.name in ('create-role','resume-create-role')
            and s.action='postgres.role.create' and s.status='done' and s.first_order_expires_ms is not null) as role,
         (select s.output from operation_engine_steps s where s.operation_id=o.id and s.name in ('create-database','resume-create-database')
            and s.action='postgres.database.create' and s.status='done' and s.first_order_expires_ms is not null) as database
         from operations o where o.kind='database.create' and o.target_type='database_server'
          and o.status in ('cancelled','failed')
          and json_extract(o.state,'$.engine.owner')='rust'
          and json_extract(o.input,'$.connection_id')=?
         order by o.id desc limit 1",
    )
    .bind(server).bind(node).bind(intent["process_id"].as_i64()).bind(intent["container"].as_str())
    .bind(intent["database"].as_str()).bind(intent["owner"].as_str()).bind(intent["connection_id"].as_i64())
    .select_one_as().await
}

pub(super) fn connection_missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

pub(super) fn ownership_unproven() -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.ownership_unproven",
        "The Database connection has no exclusive recorded owner.",
    )
}

pub(super) async fn create_name_conflict(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    connection: i64,
) -> laravel::Result<bool> {
    // Only a later successful create can resolve a recorded name conflict.
    let status = tx
        .query(
            "select status from operations where kind='database.create' and target_type='database_server'
            and target_id=? and json_extract(input,'$.connection_id')=?
            and (status='succeeded' or (status='failed' and error_code='database.name_conflict'))
            order by id desc limit 1",
        )
        .bind(server)
        .bind(connection)
        .scalar::<String>()
        .await?;
    Ok(status.as_deref() == Some("failed"))
}

pub(super) fn valid_identifier(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    pub id: i64,
    pub server_id: Option<i64>,
    pub node_id: Option<i64>,
    pub database: Option<String>,
    pub username: Option<String>,
    pub server_status: Option<String>,
    pub process_runtime: Option<String>,
    pub process_image: Option<String>,
    pub process_name: Option<String>,
    owner_instance_id: Option<i64>,
    pub(super) test_database: Option<String>,
    pub(super) test_processes: Option<i64>,
    driver: String,
    server_driver: Option<String>,
    pub(super) attached: i64,
}

impl Connection {
    pub fn standalone_postgres(&self) -> bool {
        self.driver == "pgsql"
            && self.server_driver.as_deref() == Some("pgsql")
            && self.server_status.as_deref() == Some("active")
            && self.process_runtime.as_deref() == Some("docker")
            && self.owner_instance_id.is_none()
            && self.test_database.is_none()
            && self.test_processes.is_none()
            && self.attached == 0
            && self.database.as_deref().is_some_and(valid_identifier)
    }
}

pub(super) async fn connection(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Connection>> {
    tx.query("select c.id,c.driver,c.database,c.username,c.owner_instance_id,c.test_database,c.test_processes,
        s.id as server_id,s.node_id,s.driver as server_driver,s.status as server_status,
        p.runtime as process_runtime,p.name as process_name,
        case when json_valid(p.runtime_config) then json_extract(p.runtime_config,'$.image') end as process_image,
        exists (select 1 from database_connection_targets t where t.database_connection_id=c.id) as attached
        from database_connections c left join database_servers s on s.id=c.database_server_id
        left join processes p on p.id=s.process_id where c.slug=?")
        .bind(slug).select_one_as().await
}

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_conflict_disproves_only_the_matching_reservation() -> laravel::Result<()> {
        use laravel::{
            config::database::{ConnectionConfig, Database},
            db::DatabaseManager,
        };
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query(
            "create table operations (id integer primary key, kind text, target_type text,
             target_id integer, status text, error_code text, input text, state text)",
        )
        .statement()
        .await?;
        for (connection, state) in [
            (10, json!({"engine":{"owner":"rust"}})),
            (11, json!({"engine":{"owner":"swamp"}})),
            (12, json!([])),
        ] {
            tx.query(
                "insert into operations (kind,target_type,target_id,status,error_code,input,state)
                values ('database.create','database_server',1,'failed','database.name_conflict',?,?)",
            )
            .bind(json!({"connection_id":connection}).to_string())
            .bind(state.to_string())
            .statement()
            .await?;
            assert!(create_name_conflict(&mut tx, 1, connection).await?);
            assert!(!create_name_conflict(&mut tx, 2, connection).await?);
        }
        assert!(!create_name_conflict(&mut tx, 1, 13).await?);
        tx.query(
            r#"insert into operations values
            (4,'database.create','database_server',1,'failed','database.owner_login_failed','{"connection_id":10}','[]'),
            (5,'database.create','database_server',2,'succeeded',null,'{"connection_id":10}','[]')"#,
        )
        .statement()
        .await?;
        assert!(create_name_conflict(&mut tx, 1, 10).await?);

        tx.query(
            r#"insert into operations values
            (6,'database.create','database_server',1,'succeeded',null,'{"connection_id":10}','[]')"#,
        )
        .statement()
        .await?;
        assert!(!create_name_conflict(&mut tx, 1, 10).await?);
        Ok(())
    }

    #[test]
    fn rejects_names_outside_catalog_identifier_scope() {
        assert!(valid_identifier("owner_42"));
        for bad in ["", "owner-42", "quoted\"owner", "owner.name"] {
            assert!(!valid_identifier(bad));
        }
    }
    #[test]
    fn failed_create_uses_only_bound_catalog_evidence() {
        let mut failure = FailedCreate {
            same_target: 1,
            attempt: Some("0123456789abcdef0123456789abcdef".into()),
            inspected: None,
            role_absence: None,
            role: None,
            database: None,
        };
        let (binding, run) = failure.binding().unwrap();
        assert!(run.is_null());
        assert!(binding["role_oid"].is_null() && binding["database_oid"].is_null());

        failure.inspected =
            Some(json!({"id":"docker", "started_at":"2026-12-02T00:00:00Z"}).to_string());
        failure.role_absence = Some(json!({"cluster":{"system_id":"7","epoch":23}}).to_string());
        failure.role =
            Some(json!({"cluster":{"system_id":"7","epoch":23},"role_oid":16400}).to_string());
        let (binding, run) = failure.binding().unwrap();
        assert_eq!(binding["role_oid"], 16400);
        assert!(binding["database_oid"].is_null());
        assert_eq!(run["id"], "docker");
        failure.database = Some(
            json!({"cluster":{"system_id":"7","epoch":23},"role_oid":16401,
            "database_oid":16402})
            .to_string(),
        );
        assert!(failure.binding().is_none());
        failure.database = None;
        failure.same_target = 0;
        assert!(failure.binding().is_none());
    }
    #[test]
    fn role_recovery_requires_the_original_container_run() {
        let id = "a".repeat(64);
        let mut observed = json!({
            "id":id, "started_at":"2026-12-02T00:00:00Z",
            "labels":{"orbit.managed":"true","orbit.container.kind":"process","orbit.process.id":"42"},
            "status":"running","image":"postgres:17"
        });
        let prior = json!({
            "run":{"id":id,"started_at":observed["started_at"],"port":5432,"user":"postgres"},
            "identity":{"system_id":"42","epoch":1000,"database_oid":16384,"role_oid":16385}
        });
        let intent = json!({"process_id":42,"image":"postgres:17","recovery_binding":prior});
        let verify = RECOVERY.steps[0].evidence;
        let output = |observed: &Value| Outcome::Output {
            stdout: observed.to_string(),
        };
        assert_eq!(verify(&intent, None, output(&observed)), Some(prior));
        observed["started_at"] = json!("2026-12-02T00:00:01Z");
        assert!(verify(&intent, None, output(&observed)).is_none());
    }
}

pub(super) const LABELS: [&str; 3] = ["orbit.managed", "orbit.container.kind", "orbit.process.id"];
const ACTIONS: [Action; 4] = [
    Action::DockerContainerRead,
    Action::PostgresDatabaseGuard,
    Action::PostgresDatabaseDrop,
    Action::PostgresRoleDrop,
];

async fn executor_ready_with(node: i64, actions: &[Action], feature: Option<&str>) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok())
        .is_some_and(|report| {
            actions.iter().all(|action| {
                report.actions.iter().any(|name| name == action.name())
                    && report.node_targets.iter().any(|name| name == action.name())
            }) && [
                "docker.container.read_membership",
                "docker.container.read_replay",
            ]
            .iter()
            .chain(feature.iter())
            .all(|name| report.features.iter().any(|feature| feature == name))
        })
}

const RECOVERY_ACTIONS: [Action; 2] = [Action::DockerContainerRead, Action::PostgresRoleDrop];

const INSPECT_STEP: worker::StepDefinition = worker::StepDefinition {
    name: "inspect-run",
    action: Action::DockerContainerRead,
    budget_ms: 30_000,
    resend_ms: 10_000,
    order_input: |intent, _| {
        Ok(json!({
            "name": intent["container"].as_str().ok_or_else(intent_invalid)?,
            "labels": LABELS, "timeout_seconds": 5, "replay": "first"
        }))
    },
    evidence: run_evidence,
    failure_code: failure,
};

const DROP_ROLE_STEP: worker::StepDefinition = worker::StepDefinition {
    name: "drop-role",
    action: Action::PostgresRoleDrop,
    budget_ms: 90_000,
    resend_ms: 40_000,
    order_input: postgres_input,
    evidence: drop_evidence,
    failure_code: failure,
};

pub(super) static RECOVERY: worker::Definition = worker::Definition {
    steps: &[
        worker::StepDefinition {
            evidence: |intent, previous, outcome| {
                let live = run_evidence(intent, previous, outcome)?;
                let approved = intent.get("recovery_binding")?;
                (live.get("run")? == approved.get("run")? && approved.get("identity")?.is_object())
                    .then(|| approved.clone())
            },
            ..INSPECT_STEP
        },
        worker::StepDefinition {
            order_input: |intent, previous| {
                let mut input = postgres_input(intent, previous)?;
                input["confirm_role_absence"] = json!(true);
                Ok(input)
            },
            ..DROP_ROLE_STEP
        },
    ],
    ..ENGINE
};

pub(super) static CREATE_RECOVERY: worker::Definition = worker::Definition {
    steps: &[
        INSPECT_STEP,
        worker::StepDefinition {
            order_input: |intent, previous| {
                let mut input = postgres_input(intent, previous)?;
                input["create_binding"] = intent["create_binding"].clone();
                Ok(input)
            },
            evidence: |intent, _, outcome| {
                let result = output(outcome)?;
                (result["absent"] == true && result["create_binding"] == intent["create_binding"])
                    .then_some(result)
            },
            ..DROP_ROLE_STEP
        },
    ],
    ..ENGINE
};

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| Some(format!("database_server:{}", intent["server_id"].as_i64()?)),
    steps: &[
        INSPECT_STEP,
        worker::StepDefinition {
            name: "guard-database",
            action: Action::PostgresDatabaseGuard,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: |intent, previous| {
                let mut input = postgres_input(intent, previous)?;
                input["fence_before_check"] = json!(true);
                if let Some(binding) = intent.get("create_binding") {
                    input["create_binding"] = binding.clone();
                }
                Ok(input)
            },
            evidence: guard_evidence,
            failure_code: failure,
        },
        worker::StepDefinition {
            name: "drop-database",
            action: Action::PostgresDatabaseDrop,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: |intent, previous| {
                let mut input = postgres_input(intent, previous)?;
                input["fence_journal"] =
                    json!({"schema":"orbit_admin", "table":"database_removal_fences"});
                Ok(input)
            },
            evidence: drop_evidence,
            failure_code: failure,
        },
        DROP_ROLE_STEP,
    ],
    project: |tx, intent, _| {
        Box::pin(async move {
            let connection = intent["connection_id"]
                .as_i64()
                .ok_or_else(intent_invalid)?;
            super::notices::connection(tx, "database.deleted", connection).await?;
            let deleted = tx
                .query(
                    "delete from database_connections where id=? and database_server_id=?
                and database=? and username=?",
                )
                .bind(connection)
                .bind(intent["server_id"].as_i64().ok_or_else(intent_invalid)?)
                .bind(intent["database"].as_str().ok_or_else(intent_invalid)?)
                .bind(intent["owner"].as_str().ok_or_else(intent_invalid)?)
                .statement()
                .await?;
            if deleted.rows_affected() != 1 {
                return Err(intent_invalid());
            }
            Ok(json!({"backend":"absent"}))
        })
    },
    project_failure: Some(|_, _, _, step, code| {
        Box::pin(async move {
            Ok(match (step, code) {
                (_, "database.destroy_incomplete") => "Check they are gone",
                (_, "database.in_use") | ("drop-database" | "drop-role", _) => {
                    "Drop databases and users"
                }
                _ => "Fence new clients",
            })
        })
    }),
};

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.destroy_intent_invalid")
}

fn failure(code: Option<&str>) -> &'static str {
    match code {
        Some("postgres.in_use") => "database.in_use",
        Some("postgres.drop_incomplete") => "database.destroy_incomplete",
        Some("postgres.identity_mismatch") => "database.ownership_unproven",
        _ => "database.server_admin_failed",
    }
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

fn drop_evidence(_: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let previous = previous?;
    let read = output(outcome)?;
    (read["absent"] == true && read.get("identity")? == previous.get("identity")?)
        .then(|| previous.clone())
}
