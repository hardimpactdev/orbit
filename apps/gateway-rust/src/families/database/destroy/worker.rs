//! `database.destroy` on the executor: one engine run per managed PostgreSQL or MySQL removal, through the driver-neutral
//! sqlx removal actions of the Node's host family. Valkey has no removal action yet and is refused at admission.
//!
//! The read classifies the connection's owner, recorded users and databases; the drop removes only what the read found
//! Orbit's and what no other connection records, bound to the same identities. A created connection with a foreign name is
//! refused before any drop (`database.ownership_unproven`); a connection whose create never succeeded keeps the foreign
//! names and goes.

use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use crate::engine as bus;

use super::super::{create, engine, read};

pub(in crate::families::database) const KIND: &str = super::KIND;

/// The actions a Node must report, as Node targets, to run a removal.
pub(in crate::families::database) const REQUIRED: &[Action] = &[
    Action::DockerContainerRead,
    Action::DatabaseRemovalRead,
    Action::DatabaseRemovalDrop,
];

/// The capability features those actions need: the exact-run container read.
pub(in crate::families::database) const FEATURES: &[&str] = &[
    "docker.container.read_membership",
    "docker.container.read_replay",
];

/// The table that journals each fenced PostgreSQL database's original `ALLOW_CONNECTIONS`, shared with the Swamp removal
/// that instance.destroy still runs, so either path restores what the other fenced.
fn journal() -> Value {
    json!({"schema":"orbit_admin", "table":"database_removal_fences"})
}

/// The step names the Operation reports, as the Swamp workflow named them.
const CHECK: &str = "Check the names";
const DROP: &str = "Drop databases and users";
const GONE: &str = "Check they are gone";

pub(in crate::families::database) fn mutates(action: Action) -> bool {
    action == Action::DatabaseRemovalDrop
}

/// A drop whose outcome is unknown runs again under its recovery name: it finishes what is still Orbit's, or restores the
/// connection fence of each database that survives.
pub(in crate::families::database) fn recovery(
    spec: &engine::StepDefinition,
) -> Option<engine::StepDefinition> {
    (spec.name == "drop").then_some(engine::StepDefinition {
        name: "resume-drop",
        ..*spec
    })
}

/// The read's refusal of a created connection with a foreign name: the code, and the names for the Operation result.
pub(in crate::families::database) fn refusal(proof: &Value) -> Option<(&'static str, Value)> {
    (proof["refused"] == "database.ownership_unproven").then(|| {
        (
            "database.ownership_unproven",
            json!({"foreign": proof["foreign"]}),
        )
    })
}

fn failure_code(code: Option<&str>) -> &'static str {
    match code {
        Some("database.in_use") => "database.in_use",
        Some("database.destroy_incomplete") => "database.destroy_incomplete",
        Some("database.identity_mismatch") => "database.ownership_unproven",
        _ => "database.server_admin_failed",
    }
}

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
        budget_ms: 90_000,
        resend_ms: 40_000,
        failure_code,
    }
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
            "check-removal",
            Action::DatabaseRemovalRead,
            |intent, previous| {
                Ok(
                    json!({"run":run(intent, previous)?, "driver":intent["driver"], "owner":intent["owner"],
                    "users":intent["users"], "drop":intent["drop"], "databases":intent["databases"],
                    "test_prefix":intent["test_prefix"], "attempts":intent["attempts"],
                    "adopt_owner":intent["adopt_owner"] == true, "strict":intent["strict"] == true,
                    "journal":journal()}),
                )
            },
            check_evidence,
        ),
        step(
            "drop",
            Action::DatabaseRemovalDrop,
            drop_input,
            |intent, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                let plan = drop_input(intent, Some(proof)).ok()?;
                let names = |list: &Value| -> Option<Vec<Value>> {
                    Some(
                        list.as_array()?
                            .iter()
                            .map(|entry| entry["name"].clone())
                            .collect(),
                    )
                };
                (output["server"] == proof["server"]
                    && output["databases"].as_array() == names(&plan["databases"]).as_ref()
                    && output["users"].as_array() == names(&plan["drop"]).as_ref())
                .then(|| proof.clone())
            },
        ),
    ],
    project: |tx, intent, proof| Box::pin(project(tx, intent, proof)),
    project_failure: Some(|_, _, _, failed, code| {
        Box::pin(async move {
            Ok(match (failed, code) {
                (_, "database.destroy_incomplete") => GONE,
                ("drop" | "resume-drop", _) | (_, "database.in_use") => DROP,
                _ => CHECK,
            })
        })
    }),
};

/// The exact run the inspect step attested, at the server's published endpoint, as the admin.
fn run(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    Ok(json!({"id":proof["id"], "started_at":proof["started_at"],
        "container_port":intent["container_port"], "host":intent["host"],
        "port":intent["port"], "user":intent["user"]}))
}

/// The read's classification: the server identity, then each planned database and each recorded user with its state, in
/// the order the intent named them.
fn check_evidence(intent: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let mut proof = previous?.clone();
    let output = read::output(outcome)?;
    let server = output["server"].as_str().filter(|server| {
        (server.starts_with("pgsql:") || server.starts_with("mysql:")) && server.len() <= 128
    })?;
    proof["server"] = json!(server);
    if output["refused"] == "database.ownership_unproven" {
        if intent["strict"] != true
            || !output["foreign"]
                .as_array()
                .is_some_and(|names| !names.is_empty())
        {
            return None;
        }
        proof["refused"] = output["refused"].clone();
        proof["foreign"] = output["foreign"].clone();
        return Some(proof);
    }
    let state =
        |entry: &Value| matches!(entry["state"].as_str(), Some("absent" | "own" | "foreign"));
    let databases = output["databases"].as_array()?;
    let planned = intent["databases"].as_array()?;
    if databases.len() != planned.len()
        || !databases
            .iter()
            .zip(planned)
            .all(|(found, name)| found["name"] == *name && state(found))
    {
        return None;
    }
    let users = output["users"].as_array()?;
    let recorded: Vec<&Value> = std::iter::once(&intent["owner"])
        .chain(intent["users"].as_array()?.iter().map(|user| &user["name"]))
        .collect();
    if users.len() != recorded.len()
        || !users
            .iter()
            .zip(&recorded)
            .all(|(found, name)| found["name"] == **name && state(found))
    {
        return None;
    }
    let foreign = databases
        .iter()
        .chain(users)
        .any(|entry| entry["state"] == "foreign");
    if foreign && intent["strict"] == true {
        return None;
    }
    proof["databases"] = json!(databases);
    proof["users"] = json!(users);
    proof["foreign"] = output["foreign"].clone();
    Some(proof)
}

/// The drop plan from the read: the databases and the users to drop that the read found Orbit's, with their OIDs, and the
/// users that stay (a shared owner).
fn drop_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    let own = |entry: &&Value| entry["state"] == "own";
    let bound = |entry: &Value| json!({"name":entry["name"], "oid":entry["oid"]});
    let databases: Vec<Value> = proof["databases"]
        .as_array()
        .ok_or_else(read::intent_invalid)?
        .iter()
        .filter(own)
        .map(bound)
        .collect();
    let users = proof["users"].as_array().ok_or_else(read::intent_invalid)?;
    let drop: Vec<Value> = users
        .iter()
        .filter(own)
        .filter(|user| user["drop"] == true)
        .map(bound)
        .collect();
    let keep: Vec<Value> = users
        .iter()
        .filter(own)
        .filter(|user| user["drop"] != true)
        .map(|user| user["name"].clone())
        .collect();
    let owner = users.first().ok_or_else(read::intent_invalid)?;
    let mut input = json!({"run":run(intent, Some(proof))?, "driver":intent["driver"], "server":proof["server"],
        "owner":intent["owner"], "users":intent["users"], "databases":databases, "drop":drop, "keep":keep,
        "test_prefix":intent["test_prefix"], "attempts":intent["attempts"], "adopt_owner":intent["adopt_owner"] == true,
        "journal":journal()});
    if intent["driver"] == "pgsql" && owner["state"] == "own" {
        input["owner_oid"] = owner["oid"].clone();
    }
    Ok(input)
}

/// What the removal kept: foreign names, and Orbit's users another connection still records.
fn kept(proof: &Value) -> Value {
    let mut names: Vec<Value> = proof["foreign"].as_array().cloned().unwrap_or_default();
    names.extend(
        proof["users"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|user| user["state"] == "own" && user["drop"] != true)
            .map(|user| user["name"].clone()),
    );
    json!(names)
}

/// The record goes only while it is still the one admitted: the same server, names and pool, and no Instance attached.
async fn project(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
    proof: &Value,
) -> laravel::Result<Value> {
    let connection = intent["connection_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let admitted = &intent["recorded"];
    let unchanged = tx
        .query(
            r#"select c.id from database_connections c where c.id=? and c.database_server_id=?
             and c."database" is ? and c.username is ? and c.test_database is ? and c.test_processes is ?
             and not exists (select 1 from database_connection_targets t where t.database_connection_id=c.id)"#,
        )
        .bind(connection)
        .bind(intent["server_id"].as_i64())
        .bind(admitted["database"].as_str())
        .bind(admitted["username"].as_str())
        .bind(admitted["test_database"].as_str())
        .bind(admitted["test_processes"].as_i64())
        .scalar::<i64>()
        .await?
        .is_some();
    let dropped = json!({
        "databases": proof["databases"].as_array().into_iter().flatten()
            .filter(|entry| entry["state"] == "own").map(|entry| entry["name"].clone()).collect::<Vec<_>>(),
        "users": proof["users"].as_array().into_iter().flatten()
            .filter(|entry| entry["state"] == "own" && entry["drop"] == true).map(|entry| entry["name"].clone())
            .collect::<Vec<_>>(),
    });
    if !unchanged {
        return Ok(
            json!({"backend":"absent","record":"kept","dropped":dropped,"kept":kept(proof)}),
        );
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
    Ok(json!({"backend":"absent","dropped":dropped,"kept":kept(proof)}))
}

/// The sealed secret of each removal order: the server's admin password, from the Gateway's encrypted records.
pub(in crate::families::database) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if action == Action::DockerContainerRead {
        return Ok(None);
    }
    if !matches!(
        action,
        Action::DatabaseRemovalRead | Action::DatabaseRemovalDrop
    ) {
        return Err(read::intent_invalid());
    }
    let recipient = intent["recipient"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let password = create::worker::admin(intent).await?;
    Ok(Some((recipient.to_owned(), json!({"password":password}))))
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
            "Database removal start publish was not confirmed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(strict: bool) -> Value {
        json!({"driver":"pgsql","owner":"shop","users":[{"name":"reader","replication":false}],
            "drop":["shop","reader"],"databases":["shop","shop_test"],"strict":strict,
            "user":"postgres","host":"10.0.0.2","port":5432,"container_port":5432,"attempts":[],"adopt_owner":true})
    }

    fn inspected() -> Value {
        json!({"id":"a".repeat(64),"started_at":"2026-12-05T00:00:00Z"})
    }

    fn output(value: Value) -> Outcome {
        Outcome::Output {
            stdout: value.to_string(),
        }
    }

    fn read_output() -> Value {
        json!({"server":"pgsql:7:23",
            "databases":[{"name":"shop","state":"own","oid":16401},{"name":"shop_test","state":"absent"}],
            "users":[{"name":"shop","state":"own","oid":16400,"drop":false},
                     {"name":"reader","state":"own","oid":16402,"drop":true}],
            "foreign":[]})
    }

    #[test]
    fn the_read_binds_every_name_in_the_intents_order() {
        let proof =
            check_evidence(&intent(true), Some(&inspected()), output(read_output())).unwrap();
        assert_eq!(proof["server"], "pgsql:7:23");
        let mut swapped = read_output();
        swapped["databases"] =
            json!([{"name":"shop_test","state":"absent"},{"name":"shop","state":"own"}]);
        assert!(check_evidence(&intent(true), Some(&inspected()), output(swapped)).is_none());
        let mut odd = read_output();
        odd["users"][1]["state"] = json!("maybe");
        assert!(check_evidence(&intent(true), Some(&inspected()), output(odd)).is_none());
    }

    #[test]
    fn a_created_connection_never_keeps_a_foreign_name() {
        let mut foreign = read_output();
        foreign["databases"][0]["state"] = json!("foreign");
        assert!(
            check_evidence(&intent(true), Some(&inspected()), output(foreign.clone())).is_none()
        );
        let kept = check_evidence(&intent(false), Some(&inspected()), output(foreign)).unwrap();
        assert_eq!(
            drop_input(&intent(false), Some(&kept)).unwrap()["databases"],
            json!([])
        );
        let refused = json!({"server":"pgsql:7:23","refused":"database.ownership_unproven","foreign":["shop"]});
        let proof =
            check_evidence(&intent(true), Some(&inspected()), output(refused.clone())).unwrap();
        assert_eq!(refusal(&proof).unwrap().0, "database.ownership_unproven");
        assert!(check_evidence(&intent(false), Some(&inspected()), output(refused)).is_none());
    }

    #[test]
    fn the_drop_takes_only_own_names_and_keeps_a_shared_owner() {
        let proof =
            check_evidence(&intent(true), Some(&inspected()), output(read_output())).unwrap();
        let input = drop_input(&intent(true), Some(&proof)).unwrap();
        assert_eq!(input["databases"], json!([{"name":"shop","oid":16401}]));
        assert_eq!(input["drop"], json!([{"name":"reader","oid":16402}]));
        assert_eq!(input["keep"], json!(["shop"]));
        assert_eq!(input["owner_oid"], 16400);
        assert_eq!(kept(&proof), json!(["shop"]));
    }

    #[test]
    fn an_unknown_drop_resumes_and_failures_name_their_step() {
        assert_eq!(recovery(&ENGINE.steps[2]).unwrap().name, "resume-drop");
        assert!(recovery(&ENGINE.steps[1]).is_none());
        assert_eq!(failure_code(Some("database.in_use")), "database.in_use");
        assert_eq!(
            failure_code(Some("database.identity_mismatch")),
            "database.ownership_unproven"
        );
        assert_eq!(failure_code(None), "database.server_admin_failed");
    }
}
