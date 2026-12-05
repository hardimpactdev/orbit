//! `database.create` on the executor: one engine run per managed PostgreSQL or MySQL create, through the driver-neutral
//! sqlx actions of the Node's host family. Valkey has no create action yet and is refused at admission.

use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use crate::activity_http::gateway_db;
use crate::engine as bus;

use super::super::{engine, read, user_create};

pub(in crate::families::database) const KIND: &str = "database.create";

/// The actions a Node must report, as Node targets, to run a create.
pub(in crate::families::database) const REQUIRED: &[Action] = &[
    Action::DockerContainerRead,
    Action::DatabaseOwnerRead,
    Action::DatabaseOwnerCreate,
    Action::DatabaseSchemaCreate,
    Action::DatabaseLoginRead,
];

/// The capability features those actions need: the exact-run container read and the attempt-tagged writes.
pub(in crate::families::database) const FEATURES: &[&str] = &[
    "docker.container.read_membership",
    "docker.container.read_replay",
    "database.owner.create_attempt",
    "database.schema.create_attempt",
];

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
            Action::DatabaseLoginRead => |_| "database.owner_login_failed",
            _ => |code| match code {
                Some("database.name_conflict") => "database.name_conflict",
                _ => "database.server_admin_failed",
            },
        },
    }
}

pub(in crate::families::database) fn mutates(action: Action) -> bool {
    matches!(
        action,
        Action::DatabaseOwnerCreate | Action::DatabaseSchemaCreate
    )
}

/// A create step whose outcome is unknown runs again under its recovery name, with the same attempt: the action answers
/// what that attempt already made.
pub(in crate::families::database) fn recovery(
    spec: &engine::StepDefinition,
) -> Option<engine::StepDefinition> {
    let name = match spec.name {
        "create-owner" => "resume-create-owner",
        "create-database" => "resume-create-database",
        _ => return None,
    };
    Some(engine::StepDefinition { name, ..*spec })
}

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
            "check-names",
            Action::DatabaseOwnerRead,
            |intent, previous| {
                Ok(
                    json!({"run":run(intent, previous, true)?, "driver":intent["driver"],
                    "owner":intent["owner"], "databases":intent["databases"],
                    "attempt":intent["create_attempt"], "test_prefix":intent["test_prefix"],
                    "adopt_owner":adopt(intent)}),
                )
            },
            names_evidence,
        ),
        step(
            "create-owner",
            Action::DatabaseOwnerCreate,
            |intent, previous| {
                Ok(
                    json!({"run":run(intent, previous, true)?, "driver":intent["driver"],
                    "server":server(previous)?, "owner":intent["owner"],
                    "attempt":intent["create_attempt"], "adopt_owner":adopt(intent)}),
                )
            },
            |intent, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                (output["server"] == proof["server"]
                    && output["owner"] == intent["owner"]
                    && output["open"] == true)
                    .then(|| proof.clone())
            },
        ),
        step(
            "create-database",
            Action::DatabaseSchemaCreate,
            |intent, previous| {
                Ok(
                    json!({"run":run(intent, previous, true)?, "driver":intent["driver"],
                    "server":server(previous)?, "owner":intent["owner"],
                    "attempt":intent["create_attempt"], "databases":intent["databases"],
                    "test_prefix":intent["test_prefix"], "locale":intent["locale"],
                    "adopt_owner":adopt(intent)}),
                )
            },
            |intent, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                (output["server"] == proof["server"]
                    && output["owner"] == intent["owner"]
                    && output["databases"] == intent["databases"])
                    .then(|| proof.clone())
            },
        ),
        step(
            "attest-login",
            Action::DatabaseLoginRead,
            |intent, previous| {
                Ok(
                    json!({"run":run(intent, previous, false)?, "driver":intent["driver"],
                    "database":intent["databases"][0]}),
                )
            },
            login_evidence,
        ),
    ],
    project: |tx, intent, proof| {
        Box::pin(async move {
            if proof["authenticated"] != true || proof["password_required"] != true {
                return Err(read::intent_invalid());
            }
            let connection = intent["connection_id"]
                .as_i64()
                .ok_or_else(read::intent_invalid)?;
            if let Some(instance) = intent["attach_instance"].as_i64() {
                attach(tx, instance, connection).await?;
            }
            super::super::notices::connection(tx, "database.created", connection).await?;
            Ok(json!({"backend":"active"}))
        })
    },
    project_failure: Some(|tx, intent, _, failed, code| {
        Box::pin(async move {
            if releases_reservation(intent, failed, code) {
                release(tx, intent).await?;
            }
            Ok(if failed == "attest-login" {
                "Check the owner login"
            } else {
                "Create owner and databases"
            })
        })
    }),
};

/// A create that ends before it changed anything on the server gives back the connection it reserved: any failure at the
/// inspect or the name check (the name may be someone else's, and nothing was checked or made yet), and the owner create's
/// own refusal of a foreign name. A recorded owner is then always one Orbit made or accepted. A repair's existing
/// connection is never removed. The Operation stays for audit.
pub(super) fn releases_reservation(intent: &Value, failed: &str, code: &str) -> bool {
    intent["reserved_connection"] == true
        && (matches!(failed, "inspect-container" | "check-names")
            || (code == "database.name_conflict"
                && matches!(failed, "create-owner" | "resume-create-owner")))
}

/// Only a reservation that still exists and no Instance attaches is removed.
fn releasable(held: Option<i64>, targeted: Option<i64>) -> bool {
    held.is_some() && targeted.is_none()
}

async fn release(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<()> {
    let connection = intent["connection_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let held = tx
        .query("select id from database_connections where id=? and database_server_id=?")
        .bind(connection)
        .bind(intent["server_id"].as_i64())
        .scalar::<i64>()
        .await?;
    // An attached connection stays, as PHP keeps one with targets: its Instance names it.
    let targeted = tx
        .query("select 1 from database_connection_targets where database_connection_id=? limit 1")
        .bind(connection)
        .scalar::<i64>()
        .await?;
    if !releasable(held, targeted) {
        return Ok(());
    }
    super::super::notices::connection(tx, "database.deleted", connection).await?;
    tx.query("delete from database_users where database_connection_id=?")
        .bind(connection)
        .statement()
        .await?;
    tx.query("delete from database_connections where id=?")
        .bind(connection)
        .statement()
        .await?;
    Ok(())
}

/// The exact run the inspect step attested, at the server's published endpoint. The owner's login uses the owner's name.
fn run(intent: &Value, previous: Option<&Value>, admin: bool) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    let user = if admin {
        &intent["user"]
    } else {
        &intent["owner"]
    };
    Ok(json!({"id":proof["id"], "started_at":proof["started_at"],
        "container_port":intent["container_port"], "host":intent["host"],
        "port":intent["port"], "user":user}))
}

/// Whether the Gateway recorded the owner before this create: the executor then adopts a plain owner of that name.
fn adopt(intent: &Value) -> bool {
    intent["adopt_owner"] == true
}

fn server(previous: Option<&Value>) -> laravel::Result<Value> {
    previous
        .and_then(|proof| proof["server"].as_str())
        .map(|server| json!(server))
        .ok_or_else(read::intent_invalid)
}

/// The name check: the owner and each planned database are free, or this attempt's own. The server's identity binds
/// the later writes to the same server.
fn names_evidence(intent: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let mut proof = previous?.clone();
    let output = read::output(outcome)?;
    let server = output["server"].as_str().filter(|server| {
        (server.starts_with("pgsql:") || server.starts_with("mysql:")) && server.len() <= 128
    })?;
    if !matches!(output["owner"].as_str(), Some("absent" | "own")) {
        return None;
    }
    let databases = output["databases"].as_array()?;
    let planned = intent["databases"].as_array()?;
    if databases.len() != planned.len()
        || !databases.iter().zip(planned).all(|(found, name)| {
            found["name"] == *name && matches!(found["state"].as_str(), Some("absent" | "own"))
        })
    {
        return None;
    }
    proof["server"] = json!(server);
    Some(proof)
}

fn login_evidence(intent: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    previous?;
    let output = read::output(outcome)?;
    let owner = intent["owner"].as_str()?;
    let user = match intent["driver"].as_str()? {
        "pgsql" => owner.to_owned(),
        "mysql" => format!("{owner}@%"),
        _ => return None,
    };
    (output["authenticated"] == true
        && output["password_required"] == true
        && output["user"] == user
        && output["database"] == intent["databases"][0])
        .then_some(output)
}

/// PHP's attach projection for an Instance create: the `DB` attachment over WireGuard, and the six connection keys in the
/// Instance's stored environment, replacing what was there. No Node work.
async fn attach(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    connection: i64,
) -> laravel::Result<()> {
    let (driver, host, port, database, username, password) = tx
        .query(
            r#"select driver,host,port,"database",username,password from database_connections
            where id=? and owner_instance_id=?"#,
        )
        .bind(connection)
        .bind(instance)
        .select_one_as::<(
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
        )>()
        .await?
        .ok_or_else(read::intent_invalid)?;
    let password = password
        .as_deref()
        .map(laravel::crypt::decrypt_string)
        .transpose()
        .map_err(|_| read::intent_invalid())?
        .unwrap_or_default();
    let now = bus::now();
    tx.query(
        "insert into database_connection_targets
            (instance_id,database_connection_id,prefix,network,shared,created_at,updated_at)
         values (?,?,'DB','wireguard',0,?,?)
         on conflict(instance_id,prefix) do update set
            database_connection_id=excluded.database_connection_id,network='wireguard',updated_at=excluded.updated_at",
    )
    .bind(instance)
    .bind(connection)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    let port = port.unwrap_or_default().to_string();
    let values = [
        ("DB_CONNECTION", driver.as_str()),
        ("DB_HOST", host.as_deref().unwrap_or_default()),
        ("DB_PORT", port.as_str()),
        ("DB_DATABASE", database.as_deref().unwrap_or_default()),
        ("DB_USERNAME", username.as_deref().unwrap_or_default()),
        ("DB_PASSWORD", password.as_str()),
    ];
    match crate::families::instance::environment::put_many(tx, instance, &values).await? {
        Ok(_) => Ok(()),
        Err(_) => Err(laravel::abort_with(409, "env.configuration_unreadable")),
    }
}

/// The sealed secret of each order: the server's admin password for the reads and writes, with the owner's credential
/// for the owner create (a SCRAM verifier for PostgreSQL, the password for MySQL), and the owner's password alone for
/// its login. Each comes from the Gateway's encrypted records, never from the Operation input.
pub(in crate::families::database) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if action == Action::DockerContainerRead {
        return Ok(None);
    }
    let recipient = intent["recipient"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let secret = match action {
        Action::DatabaseOwnerRead | Action::DatabaseSchemaCreate => {
            json!({"password":admin(intent).await?})
        }
        Action::DatabaseOwnerCreate => {
            let (password, salt) = owner(intent).await?;
            let credential = match intent["driver"].as_str() {
                Some("pgsql") => user_create::scram(password.as_bytes(), &salt),
                Some("mysql") => password,
                _ => return Err(read::intent_invalid()),
            };
            json!({"password":admin(intent).await?, "credential":credential})
        }
        Action::DatabaseLoginRead => json!({"password":owner(intent).await?.0}),
        _ => return Err(read::intent_invalid()),
    };
    Ok(Some((recipient.to_owned(), secret)))
}

/// The admin password of the admitted server, while the server, its Process and the connection are those admitted.
/// database.destroy's orders use it too.
pub(in crate::families::database) async fn admin(intent: &Value) -> laravel::Result<String> {
    let id = |value: &Value| value.as_i64().ok_or_else(read::intent_invalid);
    let sealed = gateway_db()?
        .query(
            r#"select s.root_password from database_servers s
         join database_connections c on c.database_server_id=s.id
         join processes p on p.id=s.process_id
         where s.id=? and s.node_id=? and s.status='active' and s.driver=? and s.updated_at is ?
         and p.id=? and p.updated_at is ? and p.status='active' and p.desired_state='running'
         and c.id=? and c.username=? and c.driver=s.driver"#,
        )
        .bind(id(&intent["server_id"])?)
        .bind(id(&intent["node_id"])?)
        .bind(intent["driver"].as_str())
        .bind(intent["server_revision"].as_str())
        .bind(id(&intent["process_id"])?)
        .bind(intent["process_revision"].as_str())
        .bind(id(&intent["connection_id"])?)
        .bind(intent["owner"].as_str())
        .scalar::<String>()
        .await?
        .ok_or_else(read::intent_invalid)?;
    laravel::crypt::decrypt_string(&sealed).map_err(|_| read::intent_invalid())
}

/// The owner's password and SCRAM salt from the create's sealed execution intent.
async fn owner(intent: &Value) -> laravel::Result<(String, [u8; 16])> {
    let encrypted = gateway_db()?.query(
        "select payload from database_execution_intents where id=? and target_type='database_server' and target_id=? and node_id=?"
    )
        .bind(intent["intent_id"].as_i64()).bind(intent["server_id"].as_i64()).bind(intent["node_id"].as_i64())
        .scalar::<String>().await?.ok_or_else(read::intent_invalid)?;
    let plain = laravel::crypt::decrypt_string(&encrypted).map_err(|_| read::intent_invalid())?;
    let data: Value = serde_json::from_str(&plain).map_err(|_| read::intent_invalid())?;
    let protected = &data["commands"]["database-apply"]["input"]["payload"];
    let password = protected["password"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let salt = protected["salt"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let salt: [u8; 16] = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, salt)
        .map_err(|_| read::intent_invalid())?
        .try_into()
        .map_err(|_| read::intent_invalid())?;
    Ok((password.to_owned(), salt))
}

pub(in crate::families::database) async fn admit(
    tx: &mut AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<()> {
    engine::record_start(tx, id, &ENGINE).await?;
    crate::firewall_notices::operation(tx, id, true, true).await
}

pub(in crate::families::database) async fn publish(id: i64) {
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

    fn intent(driver: &str) -> Value {
        json!({"driver":driver,"owner":"shop","databases":["shop","shop_test"],"user":"root",
            "host":"10.45.0.2","port":3306,"container_port":3306})
    }

    #[test]
    fn names_accept_only_free_or_own_names_in_the_planned_order() {
        let previous = json!({"id":"a","started_at":"t"});
        let intent = intent("mysql");
        let facts = json!({"server":"mysql:uuid","owner":"absent","databases":[
            {"name":"shop","state":"absent"},{"name":"shop_test","state":"own"}]});
        let proof = names_evidence(&intent, Some(&previous), output(facts.clone())).unwrap();
        assert_eq!(proof["server"], "mysql:uuid");
        assert_eq!(proof["id"], "a");
        for (path, value) in [
            ("/owner", json!("taken")),
            ("/server", json!("other:uuid")),
            ("/databases/0/state", json!("taken")),
            ("/databases/1/name", json!("elsewhere")),
        ] {
            let mut changed = facts.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(
                names_evidence(&intent, Some(&previous), output(changed)).is_none(),
                "{path}"
            );
        }
        let mut short = facts;
        short["databases"].as_array_mut().unwrap().pop();
        assert!(names_evidence(&intent, Some(&previous), output(short)).is_none());
    }

    #[test]
    fn login_must_prove_a_password_login_as_the_owner_on_the_first_database() {
        let previous = json!({});
        for (driver, user) in [("pgsql", "shop"), ("mysql", "shop@%")] {
            let intent = intent(driver);
            let facts = json!({"authenticated":true,"password_required":true,"user":user,"database":"shop"});
            assert!(login_evidence(&intent, Some(&previous), output(facts.clone())).is_some());
            for (field, value) in [
                ("password_required", json!(false)),
                ("authenticated", json!(false)),
                ("user", json!("root")),
                ("database", json!("shop_test")),
            ] {
                let mut changed = facts.clone();
                changed[field] = value;
                assert!(
                    login_evidence(&intent, Some(&previous), output(changed)).is_none(),
                    "{driver} {field}"
                );
            }
        }
    }

    #[test]
    fn orders_carry_the_attested_run_and_the_owner_login_only_for_the_login() {
        let intent = intent("mysql");
        let proof = json!({"id":"abc","started_at":"t"});
        assert_eq!(
            run(&intent, Some(&proof), true).unwrap(),
            json!({"id":"abc","started_at":"t","container_port":3306,"host":"10.45.0.2","port":3306,"user":"root"})
        );
        assert_eq!(run(&intent, Some(&proof), false).unwrap()["user"], "shop");
        assert!(run(&intent, None, true).is_err());
        assert!(!adopt(&intent), "an intent without the flag adopts nothing");
        assert!(
            adopt(&json!({"adopt_owner":true})),
            "a recorded owner is adopted"
        );
        assert!(server(Some(&proof)).is_err());
    }

    #[test]
    fn only_a_reservation_that_changed_nothing_is_released() {
        let reserved = json!({"reserved_connection":true});
        let repair = json!({"reserved_connection":false});
        for (intent, failed, code, released) in [
            (&reserved, "check-names", "database.name_conflict", true),
            (&reserved, "create-owner", "database.name_conflict", true),
            (
                &reserved,
                "resume-create-owner",
                "database.name_conflict",
                true,
            ),
            (
                &reserved,
                "create-database",
                "database.name_conflict",
                false,
            ),
            (
                &reserved,
                "check-names",
                "database.server_admin_failed",
                true,
            ),
            (
                &reserved,
                "attest-login",
                "database.owner_login_failed",
                false,
            ),
            (
                &reserved,
                "inspect-container",
                "database.server_command_failed",
                true,
            ),
            (
                &reserved,
                "create-owner",
                "database.server_admin_failed",
                false,
            ),
            (&repair, "check-names", "database.name_conflict", false),
            (&json!({}), "check-names", "database.name_conflict", false),
        ] {
            assert_eq!(
                releases_reservation(intent, failed, code),
                released,
                "{intent} {failed} {code}"
            );
        }
    }

    #[test]
    fn an_attached_or_missing_connection_is_never_released() {
        assert!(releasable(Some(4), None));
        assert!(
            !releasable(Some(4), Some(1)),
            "an Instance target keeps the connection"
        );
        assert!(
            !releasable(None, None),
            "a connection already gone is left alone"
        );
    }

    #[test]
    fn only_the_create_writes_mutate_and_recover() {
        for spec in ENGINE.steps {
            assert_eq!(
                recovery(spec).is_some(),
                mutates(spec.action),
                "{}",
                spec.name
            );
        }
        assert!(
            REQUIRED
                .iter()
                .all(|action| ENGINE.steps.iter().any(|spec| spec.action == *action))
        );
    }
}
