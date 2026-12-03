use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::routing::Routing;
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use super::{
    create::{finish, invalid, object, outside_scope, problem},
    credentials,
    destroy::{
        LABELS, connection, connection_missing, executor_ready, guard_evidence, postgres_input,
        run_evidence, valid_identifier,
    },
    engine as worker,
    server_create::{accepted, authorize, blocked, key, replay},
};
use crate::{
    activity_http::{Answer, gateway_db, request_id},
    engine, firewall,
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database.import";
const ACTIONS: [Action; 3] = [
    Action::DockerContainerRead,
    Action::PostgresDatabaseGuard,
    Action::PostgresPlainLoad,
];

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-connections/{database_connection}/import",
            import,
        );
    });
}

async fn import(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = request_id(&headers);
    let result = async {
        if let Some(answer) = authorize(peer).await? {
            return Ok(answer);
        }
        let writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        tx.query("update database_connections set id=id where 0").statement().await?;
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let Some(target) = connection(&mut tx, &slug).await? else {
            return Ok(connection_missing());
        };
        let input = match object(&body, &["file"]) {
            Ok(input) => input,
            Err(message) => return Ok(invalid("body", message)),
        };
        let Some(file) = input.get("file").and_then(serde_json::Value::as_str)
            .filter(|file| !file.trim().is_empty() && file.chars().count() <= 1024) else {
            return Ok(invalid("file", "The file must be a non-empty string of at most 1024 characters."));
        };
        if !target.sql_driver() || target.server_status.as_deref() != Some("active")
            || !target.username.as_deref().is_some_and(valid_identifier)
            || !target.database.as_deref().is_some_and(valid_identifier)
            || !target.process_image.as_deref().is_some_and(valid_image)
            || !target.process_name.as_deref().is_some_and(valid_process_name) {
            return Ok(unsupported());
        }
        let ciphertext = tx.query("select password from database_connections where id=? and password is not null")
            .bind(target.id).scalar::<String>().await?;
        let Some(ciphertext) = ciphertext.filter(|value| !value.is_empty()) else {
            return Ok(unsupported());
        };
        // Propagate no decryption details or plaintext into an error, intent or log.
        match laravel::crypt::decrypt_string(&ciphertext) {
            Ok(password) if password.is_empty() => return Ok(unsupported()),
            Ok(_) => {}
            Err(_) => return Ok(problem(StatusCode::INTERNAL_SERVER_ERROR,
                "database.credentials_unavailable", "The Gateway could not decrypt the database credentials.")),
        }
        if !valid_path(file) {
            return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, "database.import_path_invalid",
                "The file must be an absolute path ending in .sql or .sql.gz, with only letters, digits, \".\", \"_\", \"-\" and \"/\", and no \".\" or \"..\" part."));
        }
        if !target.standalone_postgres() || !file.ends_with(".sql") {
            return Ok(outside_scope());
        }
        let (Some(node), Some(server), Some(database), Some(owner), Some(image), Some(name)) = (
            target.node_id, target.server_id, target.database.as_deref(), target.username.as_deref(),
            target.process_image.as_deref(), target.process_name.as_deref()
        ) else { return Ok(unsupported()) };
        if database.len() > 63 || owner.len() > 63
            || super::create::system_database(database) || super::create::reserved_role(owner) {
            return Ok(outside_scope());
        }
        let process = tx.query("select p.id from database_servers s join processes p on p.id=s.process_id
                where s.id=? and p.owner_type=? and p.owner_id=?")
            .bind(server).bind(r"App\Models\Node").bind(node).scalar::<i64>().await?;
        let file_account = tx.query("select user from nodes where id=?")
            .bind(node).scalar::<String>().await?;
        let (Some(process), Some(file_account)) = (process, file_account) else { return Ok(unsupported()) };
        let fence = format!("database_server:{server}");
        if tx.query("select id from operations where status in ('queued','running','waiting')
            and (lock_key in (?, ?, ?) or (target_type='database_connection' and target_id=?)
                 or (target_type='database_server' and target_id=?)) limit 1")
            .bind(&fence).bind(format!("process:{process}")).bind(format!("database_connection:{}", target.id))
            .bind(target.id).bind(server).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        let recipient = credentials::recipient(node);
        let intent = json!({"server_id":server,"process_id":process,"connection_id":target.id,
            "container":format!("orbit-process-{process}-{name}"),"image":image,"database":database,"owner":owner,
            "recipient":recipient,"file":file,"file_account":file_account,"driver":"pgsql"});
        if recipient.is_none() || !executor_ready(node, &ACTIONS).await {
            tx.rollback().await?;
            drop(writer);
            return Ok(blocked(node, &ACTIONS.map(Action::name), "sealed PostgreSQL identity and guarded plain pg_dump").await);
        }
        let now = engine::now();
        let keyed = key(&headers, &ingress);
        let operation = tx.query("insert into operations
            (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
             triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
            values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
            .bind(KIND).bind(target.id).bind(node).bind(intent.to_string()).bind(&request)
            .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
            .bind(&fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
        worker::record_start(&mut tx, operation, &ENGINE).await?;
        crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
        let data = firewall::operation_data(&mut tx, operation, false).await?;
        tx.commit().await?;
        drop(writer);
        if let Err(error) = engine::publish_start(operation).await {
            tracing::error!(operation, %error, "Database import start publish was not confirmed");
        }
        Ok(accepted(data, &request))
    }.await;
    finish("database.import", &request, result)
}

fn unsupported() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.import_unsupported",
        "The connection is not a MySQL or PostgreSQL database on an active Database server.",
    )
}

fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && path.strip_prefix('/').is_some_and(|relative| {
            relative.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            })
        })
        && (path.rsplit('/').next().is_some_and(|file| {
            file.strip_suffix(".sql")
                .or_else(|| file.strip_suffix(".sql.gz"))
                .is_some_and(|stem| !stem.is_empty())
        }))
}

fn valid_image(image: &str) -> bool {
    image
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/:@-".contains(&c))
}

fn valid_process_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| Some(format!("database_server:{}", intent["server_id"].as_i64()?)),
    steps: &[
        worker::StepDefinition {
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
        },
        worker::StepDefinition {
            name: "guard-database",
            action: Action::PostgresDatabaseGuard,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: postgres_input,
            evidence: guard_evidence,
            failure_code: failure,
        },
        worker::StepDefinition {
            name: "load-dump",
            action: Action::PostgresPlainLoad,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: |intent, previous| {
                let mut input = postgres_input(intent, previous)?;
                input["path"] = json!(intent["file"].as_str().ok_or_else(intent_invalid)?);
                input["file_account"] =
                    json!(intent["file_account"].as_str().ok_or_else(intent_invalid)?);
                Ok(input)
            },
            evidence: loaded,
            failure_code: failure,
        },
    ],
    project: |_, _, proof| Box::pin(async move { Ok(proof.clone()) }),
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok("Load the dump") })),
};

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.import_intent_invalid")
}

fn failure(code: Option<&str>) -> &'static str {
    match code {
        Some("postgres.dump_file_refused") => "database.import_file_refused",
        Some("postgres.load_login_failed") => "database.import_login_failed",
        Some("postgres.load_not_empty") => "database.not_empty",
        _ => "database.import_failed",
    }
}

fn loaded(_: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    let read: Value = serde_json::from_str(&stdout).ok()?;
    let bytes = read["bytes_read"].as_u64()?;
    let tables = read["tables"].as_u64()?;
    (read["exit_code"] == 0
        && (1..=2 * 1024 * 1024).contains(&bytes)
        && (1..=128).contains(&tables))
    .then(|| json!({"exit_code":0, "bytes_read":bytes, "tables":tables}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stock_dump_path_without_normalizing_it() {
        for good in [
            "/home/orbit/dump-04.sql",
            "/dir/backup.sql.gz",
            "/a/.backup.sql",
        ] {
            assert!(valid_path(good));
        }
        for bad in [
            "dump.sql",
            "/dump.sql\n",
            "/dir/../dump.sql",
            "/dir/./dump.sql",
            "/dir//dump.sql",
            "/.sql",
            "/bad path.sql",
            "/dump.SQL",
            "/a.sql.gz.tmp",
        ] {
            assert!(!valid_path(bad), "{bad}");
        }
    }

    #[test]
    fn validates_the_stock_container_name_and_image_inputs() {
        assert!(valid_image("registry.example.net/db/pg:17"));
        assert!(!valid_image("-postgres"));
        assert!(valid_process_name("database-pg"));
        assert!(!valid_process_name("database-pg-"));
    }
}
