use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use crate::activity_http::gateway_db;
use crate::engine as bus;

use super::super::{engine, read, user_create};

pub(in crate::families::database) const KIND: &str = "database.create";

const fn step(
    name: &'static str,
    action: Action,
    order_input: fn(&Value, Option<&Value>) -> laravel::Result<Value>,
    evidence: fn(&Value, Option<&Value>, Outcome) -> Option<Value>,
) -> engine::StepDefinition {
    engine::StepDefinition {
        name,
        action,
        order_input,
        evidence,
        budget_ms: 60_000,
        resend_ms: 35_000,
        failure_code: match action {
            Action::PostgresLoginRead => |_| "database.owner_login_failed",
            _ => |code| match code {
                Some("postgres.name_conflict") => "database.name_conflict",
                _ => "database.server_admin_failed",
            },
        },
    }
}

pub(in crate::families::database) fn mutates(action: Action) -> bool {
    matches!(
        action,
        Action::PostgresRoleCreate
            | Action::PostgresRoleCredentialEnsure
            | Action::PostgresDatabaseCreate
            | Action::PostgresAclRestrict
    )
}

pub(in crate::families::database) fn recovery(
    spec: &engine::StepDefinition,
) -> Option<engine::StepDefinition> {
    let name = match spec.name {
        "create-role" => "resume-create-role",
        "set-credential" => "resume-set-credential",
        "create-database" => "resume-create-database",
        "revoke-database-public" => "resume-revoke-database-public",
        "revoke-schema-public" => "resume-revoke-schema-public",
        "grant-schema-owner" => "resume-grant-schema-owner",
        _ => return None,
    };
    Some(engine::StepDefinition { name, ..*spec })
}

pub(in crate::families::database) const ROLE_ABSENCE: &str = "check-role-absence";
pub(in crate::families::database) const DATABASE_ABSENCE: &str = "check-database-absence";

pub(in crate::families::database) static ENGINE: engine::Definition = engine::Definition {
    kind: KIND,
    fence: |intent| {
        intent["server_id"]
            .as_i64()
            .map(|id| format!("database_server:{id}"))
    },
    steps: &[
        read::INSPECT,
        step(
            ROLE_ABSENCE,
            Action::PostgresRoleRead,
            |intent, previous| {
                Ok(json!({"run":read::run(intent, previous, 5432)?, "role":intent["owner"]}))
            },
            |_, previous, outcome| {
                let output = read::output(outcome)?;
                if !output.get("role_oid")?.is_null() {
                    oid(&output["role_oid"])?;
                    return Some(json!({"name_taken":true}));
                }
                let mut proof = previous?.clone();
                proof["cluster"] = json!({
                    "system_id":output["system_id"].as_str()?.parse::<u64>().ok()?.to_string(),
                    "epoch":output["epoch"].as_i64().filter(|epoch| *epoch > 0)?,
                });
                Some(proof)
            },
        ),
        step(
            DATABASE_ABSENCE,
            Action::PostgresDatabaseRead,
            |intent, previous| {
                let proof = previous.ok_or_else(read::intent_invalid)?;
                Ok(
                    json!({"run":read::run(intent, previous, 5432)?, "cluster":proof["cluster"],
                    "database":intent["database"]}),
                )
            },
            |_, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                if output["cluster"] != proof["cluster"] {
                    return None;
                }
                if !output.get("database_oid")?.is_null() {
                    oid(&output["database_oid"])?;
                    return Some(json!({"name_taken":true}));
                }
                Some(proof.clone())
            },
        ),
        step(
            "create-role",
            Action::PostgresRoleCreate,
            |intent, previous| {
                let mut input = role_input(intent, previous)?;
                add_attempt(intent, &mut input);
                Ok(input)
            },
            |_, previous, outcome| {
                let mut proof = previous?.clone();
                let output = read::output(outcome)?;
                oid(&output["role_oid"])?;
                if output["cluster"] != proof["cluster"] {
                    return None;
                }
                proof["role_oid"] = output["role_oid"].clone();
                Some(proof)
            },
        ),
        step(
            "set-credential",
            Action::PostgresRoleCredentialEnsure,
            |intent, previous| {
                let mut input = role_input(intent, previous)?;
                input["role_oid"] = previous.ok_or_else(read::intent_invalid)?["role_oid"].clone();
                Ok(input)
            },
            |_, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                (output["cluster"] == proof["cluster"]
                    && output["role_oid"] == proof["role_oid"]
                    && output["assigned"] == true)
                    .then(|| proof.clone())
            },
        ),
        step(
            "create-database",
            Action::PostgresDatabaseCreate,
            |intent, previous| {
                let mut input = role_input(intent, previous)?;
                input["database"] = intent["database"].clone();
                add_attempt(intent, &mut input);
                input["role_oid"] = previous.ok_or_else(read::intent_invalid)?["role_oid"].clone();
                Ok(input)
            },
            |_, previous, outcome| {
                let mut proof = previous?.clone();
                let output = read::output(outcome)?;
                oid(&output["database_oid"])?;
                if output["cluster"] != proof["cluster"] || output["role_oid"] != proof["role_oid"]
                {
                    return None;
                }
                proof["database_oid"] = output["database_oid"].clone();
                Some(proof)
            },
        ),
        step(
            "revoke-database-public",
            Action::PostgresAclRestrict,
            |intent, proof| acl_input(intent, proof, "database_public"),
            acl_evidence,
        ),
        step(
            "revoke-schema-public",
            Action::PostgresAclRestrict,
            |intent, proof| acl_input(intent, proof, "schema_public"),
            acl_evidence,
        ),
        step(
            "grant-schema-owner",
            Action::PostgresAclRestrict,
            |intent, proof| acl_input(intent, proof, "schema_owner"),
            acl_evidence,
        ),
        step(
            "attest-login",
            Action::PostgresLoginRead,
            |intent, previous| {
                let proof = previous.ok_or_else(read::intent_invalid)?;
                Ok(
                    json!({"run":read::run(intent, previous, 5432)?, "database":intent["database"],
                    "schema":"public", "role":intent["owner"], "role_oid":proof["role_oid"],
                    "owner_oid":proof["role_oid"], "database_oid":proof["database_oid"],
                    "schema_oid":proof["schema_oid"], "epoch":proof["cluster"]["epoch"]}),
                )
            },
            |_, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                (output["authenticated"] == true
                    && output["database_oid"] == proof["database_oid"]
                    && output["role_oid"] == proof["role_oid"]
                    && output["epoch"] == proof["cluster"]["epoch"])
                    .then_some(output)
            },
        ),
    ],
    project: |tx, intent, proof| {
        Box::pin(async move {
            if proof["authenticated"] != true {
                return Err(read::intent_invalid());
            }
            if std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty()) {
                tx.query(
                    "insert into rust_firewall_notices (type, fleet, notice)
                values ('database.created', 1, json_object('id', ?))",
                )
                .bind(
                    intent["connection_id"]
                        .as_i64()
                        .ok_or_else(read::intent_invalid)?,
                )
                .statement()
                .await?;
            }
            Ok(json!({"backend":"active"}))
        })
    },
    project_failure: Some(|_, _, _, failed, _| {
        Box::pin(async move {
            Ok(if failed == "attest-login" {
                "Check the owner login"
            } else {
                "Create owner and databases"
            })
        })
    }),
};

fn oid(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|oid| *oid != 0)
}

fn add_attempt(intent: &Value, input: &mut Value) {
    if let Some(attempt) = intent.get("create_attempt") {
        input["attempt"] = attempt.clone();
    }
}

fn role_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    Ok(
        json!({"run":read::run(intent, previous, 5432)?, "cluster":proof["cluster"], "role":intent["owner"]}),
    )
}

fn acl_input(
    intent: &Value,
    previous: Option<&Value>,
    restriction: &str,
) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    Ok(
        json!({"run":read::run(intent, previous, 5432)?, "cluster":proof["cluster"],
        "database":intent["database"], "database_oid":proof["database_oid"],
        "owner":intent["owner"], "owner_oid":proof["role_oid"], "schema_oid":proof["schema_oid"],
        "restriction":restriction}),
    )
}

fn acl_evidence(_: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let mut proof = previous?.clone();
    let output = read::output(outcome)?;
    oid(&output["schema_oid"])?;
    if output["cluster"] != proof["cluster"]
        || output["database_oid"] != proof["database_oid"]
        || output["owner_oid"] != proof["role_oid"]
        || (!proof["schema_oid"].is_null() && output["schema_oid"] != proof["schema_oid"])
    {
        return None;
    }
    proof["schema_oid"] = output["schema_oid"].clone();
    Some(proof)
}

pub(in crate::families::database) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    let admin = user_create::held_admin(intent).await?;
    if action == Action::DockerContainerRead {
        return Ok(None);
    }
    let recipient = intent["recipient"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let owner = if matches!(
        action,
        Action::PostgresLoginRead | Action::PostgresRoleCredentialEnsure
    ) {
        let encrypted = gateway_db()?.query(
            "select payload from database_execution_intents where id=? and target_type='database_server' and target_id=? and node_id=?"
        )
            .bind(intent["intent_id"].as_i64()).bind(intent["server_id"].as_i64()).bind(intent["node_id"].as_i64())
            .scalar::<String>().await?.ok_or_else(read::intent_invalid)?;
        let plain =
            laravel::crypt::decrypt_string(&encrypted).map_err(|_| read::intent_invalid())?;
        let data: Value = serde_json::from_str(&plain).map_err(|_| read::intent_invalid())?;
        let protected = &data["commands"]["database-apply"]["input"]["payload"];
        let password = protected["password"]
            .as_str()
            .ok_or_else(read::intent_invalid)?;
        let salt = protected["salt"]
            .as_str()
            .ok_or_else(read::intent_invalid)?;
        let salt: [u8; 16] =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, salt)
                .map_err(|_| read::intent_invalid())?
                .try_into()
                .map_err(|_| read::intent_invalid())?;
        Some((password.to_owned(), salt))
    } else {
        None
    };
    let secret = match (action, owner) {
        (Action::PostgresLoginRead, Some((password, _))) => json!({"password":password}),
        (Action::PostgresRoleCredentialEnsure, Some((password, salt))) => json!({
            "password":laravel::crypt::decrypt_string(&admin).map_err(|_| read::intent_invalid())?,
            "verifier":user_create::scram(password.as_bytes(), &salt),
        }),
        _ => {
            json!({"password":laravel::crypt::decrypt_string(&admin).map_err(|_| read::intent_invalid())?})
        }
    };
    Ok(Some((recipient.to_owned(), secret)))
}

pub(super) async fn admit(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<()> {
    engine::record_start(tx, id, &ENGINE).await?;
    crate::firewall_notices::operation(tx, id, true, true).await
}

pub(super) async fn publish(id: i64) {
    if bus::publish_start(id).await.is_err() {
        tracing::error!(
            operation = id,
            "Database create start publish was not confirmed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(facts: Value) -> Outcome {
        Outcome::Output {
            stdout: facts.to_string(),
        }
    }

    #[test]
    fn acl_accepts_only_the_database_and_schema_bound_by_previous_receipts() {
        let proof = json!({"cluster":{"system_id":"12","epoch":42},"role_oid":110,
            "database_oid":112,"schema_oid":114});
        let intent = json!({});
        let mut facts = json!({"cluster":proof["cluster"],"owner_oid":110,
            "database_oid":112,"schema_oid":114});
        assert_eq!(
            acl_evidence(&intent, Some(&proof), output(facts.clone())),
            Some(proof.clone())
        );
        for field in ["owner_oid", "database_oid", "schema_oid"] {
            let mut foreign_receipt = facts.clone();
            foreign_receipt[field] = json!(999);
            assert!(acl_evidence(&intent, Some(&proof), output(foreign_receipt)).is_none());
        }
        facts["cluster"]["epoch"] = json!(43);
        assert!(acl_evidence(&intent, Some(&proof), output(facts)).is_none());
    }
}
