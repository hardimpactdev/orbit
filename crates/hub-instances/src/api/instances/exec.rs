//! `instance:exec` (`POST /instances/{instance}/exec`): runs one bounded command as `agent` inside a restricted Linux
//! task Instance, for a caller with Hub authority. It refuses every other Instance, and a call vouched for a guest
//! never reaches it ([`crate::access::instance_caller`]).
//!
//! The command may hold secrets: it goes to the node in the sealed order only. The Operation keeps its digest and length.

use axum::{extract::Path, response::Response};
use laravel::container::Inject;
use orbit_proto::{
    ActionError, ActionResult,
    instance_exec::{DEFAULT_TIMEOUT_SECONDS, Exec, Executed, error_code},
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{find, is_copy};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, decode_unique_json, seed_archives::hex},
    db::{
        self,
        instances::{self as idb, Instance, power, status},
    },
    operations::{self, JobResult, instances as ops, kinds::INSTANCE_EXEC, require_online},
};

/// The request for Instance `instance_id`. No refusal repeats what the body holds.
fn request(instance_id: i64, body: &[u8]) -> ApiResult<Exec> {
    let Some(Value::Object(mut fields)) = decode_unique_json(body) else {
        return Err(ApiError::validation(
            "body",
            "must be one JSON object without repeated keys",
        ));
    };
    let text = |field: &str, value| match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(ApiError::validation(field, "must be a string")),
    };
    let command = text("command", fields.remove("command"))?
        .ok_or_else(|| ApiError::validation("command", "is required"))?;
    let cwd = text("cwd", fields.remove("cwd"))?;
    let timeout_seconds = match fields.remove("timeout_seconds") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_SECONDS,
        Some(value) => value
            .as_u64()
            .and_then(|seconds| u32::try_from(seconds).ok())
            .ok_or_else(|| {
                ApiError::validation("timeout_seconds", "must be an integer from 1 to 3600")
            })?,
    };
    if !fields.is_empty() {
        return Err(ApiError::validation(
            "body",
            "accepts only command, cwd and timeout_seconds",
        ));
    }
    let exec = Exec {
        instance_id,
        command,
        cwd,
        timeout_seconds,
    };
    exec.check()
        .map_err(|invalid| ApiError::validation(invalid.field, invalid.rule))?;
    Ok(exec)
}

/// Refuses an Instance that is no restricted Linux copy, whoever it is for, one that is not active and awake, and one that
/// another Operation holds.
async fn admit(state: &AppState, i: &Instance) -> ApiResult<()> {
    let restricted = is_copy(
        i,
        db::nested_fleets::instance(i.id).await?,
        db::nested_fleets::previous_default(i.project_id).await? == Some(i.id),
    ) && idb::restricted_guest(i.id).await?;
    let linux = idb::vm_template(i.id).await?.is_none()
        && db::get_node(&i.node)
            .await?
            .is_some_and(|node| node.platform == "linux");
    if !restricted || !linux {
        return Err(ApiError::conflict(
            error_code::RESTRICTED_REQUIRED,
            format!("instance {} is not a restricted Linux Instance", i.id),
        ));
    }
    if i.status != status::ACTIVE || i.power != power::AWAKE {
        return Err(ApiError::conflict(
            "instance.exec_unavailable",
            format!(
                "instance {} is {} and {}, not active and awake",
                i.id, i.status, i.power
            ),
        ));
    }
    if ops::busy(i.id, &ops::busy_kinds()).await {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("another Operation holds instance {}", i.id),
        ));
    }
    require_online(state, &i.node)
        .await
        .map_err(|error| ApiError::conflict("node.offline", error.message()))
}

pub(super) async fn start(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let instance_id = id
        .parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?;
    let exec = request(instance_id, &body)?;
    let op = crate::api::transaction(async || {
        let i = find(&id).await?;
        admit(&state, &i).await?;
        let input = json!({
            "instance_id": i.id,
            "cwd": exec.cwd.as_deref().unwrap_or("."),
            "timeout_seconds": exec.timeout_seconds,
            "command_sha256": hex(&Sha256::digest(&exec.command)),
            "command_bytes": exec.command.len(),
        });
        Ok(operations::record(&i.node, INSTANCE_EXEC, input).await?)
    })
    .await?;
    let order = operations::first_order_id(op.id, INSTANCE_EXEC);
    let node = op.node.clone();
    operations::run(&state, op.clone(), move |s| job(s, node, order, exec));
    Ok(accepted(op))
}

async fn job(state: AppState, node: String, order: String, exec: Exec) -> JobResult {
    require_online(&state, &node).await?;
    let receipt =
        operations::send_order_receipt(&state, &node, INSTANCE_EXEC, json!(exec), order).await?;
    outcome(receipt)
}

/// The Operation's outcome: how the command ended, also for one that ran out of time.
fn outcome(receipt: ActionResult) -> JobResult {
    let executed = serde_json::from_value::<Executed>(receipt.output.clone()).ok();
    match (receipt.into_result(), executed) {
        (Ok(_), Some(executed)) => Ok(json!(executed)),
        (Ok(_), None) => Err(ActionError::coded(
            error_code::FAILED,
            "The node answered no command result; the command may have run.",
        )),
        (Err(error), Some(executed)) => Err(error.with_details(json!(executed))),
        (Err(error), None) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;

    use super::*;
    use crate::{
        api::tests::{TestState, call, finished, state},
        bus::fake,
    };

    /// What the caller's command holds and no record, log or answer may.
    const SECRET: &str = "synthetic-command-secret";

    fn executed(exit_code: Option<i32>, timed_out: bool) -> Value {
        json!({
            "exit_code": exit_code, "timed_out": timed_out, "truncated": false, "duration_ms": 12,
            "stdout": "API_SECRET=synthetic\n[KEY] => synthetic", "stderr": "Basic YTpi",
        })
    }

    fn hub() -> Application {
        crate::app::testing_with(|state| {
            let agent = fake::Agent::new_with_receipt(|_, kind, params| {
                assert_eq!(kind, INSTANCE_EXEC);
                let id = uuid::Uuid::nil();
                match params["timeout_seconds"].as_u64() {
                    // As the node sends it: the output so far beside the error.
                    Some(1) => ActionResult::failure_with_output(
                        id,
                        ActionError::coded(error_code::TIMEOUT, "ran too long"),
                        executed(None, true),
                    ),
                    // It ended, and the node cannot confirm that nothing of it is left.
                    Some(2) => ActionResult::failure_with_output(
                        id,
                        ActionError::coded(error_code::FAILED, "may still run"),
                        executed(Some(0), false),
                    ),
                    _ => ActionResult::success(id, executed(Some(7), false)),
                }
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    async fn insert(project_id: i64, name: &str, source: Option<i64>) -> i64 {
        let now = Utc::now();
        let i = idb::insert(
            &idb::NewInstance {
                project_id,
                node: "dev".into(),
                worker_node: None,
                name: name.into(),
                branch: Some(name.into()),
                root: None,
                domain: None,
                source_instance_id: source,
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        idb::set_status(i.id, status::ACTIVE, now).await.unwrap();
        i.id
    }

    /// The Linux node `dev`, online, with a Project's default and a restricted task copy. Answers their ids.
    async fn task(s: &TestState) -> (i64, i64) {
        let now = Utc::now();
        db::insert_node("dev", "10.44.0.5", &["app-dev".into()], now)
            .await
            .unwrap();
        let key = s.bus.agent().unwrap().seal_key("dev");
        db::record_seal_key("dev", &key).await.unwrap();
        crate::presence::test_seen("dev", "0.1.0", now)
            .await
            .unwrap();
        let default =
            super::super::tests::instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
        let project = idb::get(default).await.unwrap().unwrap().project_id;
        let task = insert(project, "task-1-fix", Some(default)).await;
        idb::restrict_guest(task, idb::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        (default, task)
    }

    async fn exec(s: &TestState, id: i64, body: Value) -> (StatusCode, Value) {
        call(
            s,
            Method::POST,
            &format!("/api/v1/instances/{id}/exec"),
            Some(body),
        )
        .await
    }

    async fn refused(s: &TestState, id: i64, code: &str) {
        let (status, body) = exec(s, id, json!({"command": SECRET})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{code}: {body}");
        assert_eq!(body["error"]["code"], code, "{body}");
        assert!(!body.to_string().contains(SECRET), "{body}");
    }

    #[laravel::test(app = hub)]
    async fn instance_exec_answers_a_nonzero_status_and_records_no_command(app: Application) {
        let s = state(&app).await;
        let (_, task) = task(&s).await;
        let command = format!("deploy --token {SECRET}");
        let (status, accepted) = exec(
            &s,
            task,
            json!({"command": command, "cwd": "apps/web", "timeout_seconds": 5}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["data"]["id"].as_str().unwrap();
        let op = finished(&s, id).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        let mut result = executed(Some(7), false);
        result["stdout"] = json!("API_SECRET=[REDACTED]\n[KEY] => [REDACTED]");
        result["stderr"] = json!("Basic [REDACTED]");
        assert_eq!(op["result"], result);

        let runs = s.bus.agent().unwrap().runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].order, format!("{id}.instance.exec.0"));
        assert_eq!(
            runs[0].params,
            json!({"instance_id": task, "command": command, "cwd": "apps/web", "timeout_seconds": 5})
        );
        let params: String = db::sql("SELECT params FROM operations WHERE id = ?1")
            .unwrap()
            .bind(id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        let params: Value = serde_json::from_str(&params).unwrap();
        assert_eq!(
            params,
            json!({
                "instance_id": task, "cwd": "apps/web", "timeout_seconds": 5,
                "command_sha256": hex(&Sha256::digest(&command)),
                "command_bytes": command.len(),
            })
        );
        for text in [&accepted, &op] {
            assert!(!text.to_string().contains(SECRET), "{text}");
        }
        crate::api::tests::assert_operations_hold_none_of(&[SECRET]).await;
    }

    #[laravel::test(app = hub)]
    async fn instance_exec_timeout_fails_with_its_redacted_result(app: Application) {
        let s = state(&app).await;
        let (_, task) = task(&s).await;
        let (_, accepted) = exec(&s, task, json!({"command": "true", "timeout_seconds": 1})).await;
        let op = finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
        assert_eq!(op["status"], "failed", "{op}");
        assert_eq!(op["error_code"], error_code::TIMEOUT);
        assert_eq!(op["result"]["timed_out"], true, "{op}");
        assert_eq!(
            op["result"]["stdout"],
            "API_SECRET=[REDACTED]\n[KEY] => [REDACTED]"
        );
        assert_eq!(op["result"]["stderr"], "Basic [REDACTED]");
    }

    #[laravel::test(app = hub)]
    async fn instance_exec_that_may_still_run_fails_and_keeps_its_result(app: Application) {
        let s = state(&app).await;
        let (_, task) = task(&s).await;
        let (_, accepted) = exec(&s, task, json!({"command": "true", "timeout_seconds": 2})).await;
        let op = finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
        assert_eq!(op["status"], "failed", "{op}");
        assert_eq!(op["error_code"], error_code::FAILED);
        assert!(op["error"].as_str().unwrap().contains("may still run"));
        assert_eq!(op["result"]["exit_code"], 0, "{op}");
    }

    #[laravel::test(app = hub)]
    async fn instance_exec_refuses_every_instance_but_a_restricted_linux_task(app: Application) {
        let s = state(&app).await;
        let (default, task) = task(&s).await;
        let project = idb::get(default).await.unwrap().unwrap().project_id;
        let feature = insert(project, "feature", Some(default)).await;
        let mac = insert(project, "task-2-mac", Some(default)).await;
        idb::set_vm_template(mac, "xcode").await.unwrap();
        let production = insert(project, "production", None).await;
        idb::set_production(production, default, "main", &"a".repeat(40), Utc::now())
            .await
            .unwrap();
        let staged = insert(project, "staged", None).await;
        db::nested_fleets::mark(staged, true).await.unwrap();
        // Even marked restricted, none of these is a task's own copy.
        for id in [default, mac, production, staged] {
            idb::restrict_guest(id, idb::RestrictedGuestOwner::Task)
                .await
                .unwrap();
        }
        for id in [default, feature, mac, production, staged] {
            refused(&s, id, error_code::RESTRICTED_REQUIRED).await;
        }
        db::nested_fleets::promote(project, staged, Some(default), Utc::now())
            .await
            .unwrap();
        for id in [default, staged] {
            refused(&s, id, error_code::RESTRICTED_REQUIRED).await;
        }
        let (status, _) = exec(&s, 999, json!({"command": "true"})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(s.bus.agent().unwrap().runs().is_empty());

        db::sql("UPDATE nodes SET platform = 'macos' WHERE name = 'dev'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        refused(&s, task, error_code::RESTRICTED_REQUIRED).await;
    }

    #[laravel::test(app = hub)]
    async fn instance_exec_needs_an_active_awake_free_instance_on_an_online_node(app: Application) {
        let s = state(&app).await;
        let (_, task) = task(&s).await;
        let now = Utc::now();
        idb::set_power(task, power::ASLEEP, now).await.unwrap();
        refused(&s, task, "instance.exec_unavailable").await;
        idb::set_power(task, power::AWAKE, now).await.unwrap();
        idb::set_status(task, status::FAILED, now).await.unwrap();
        refused(&s, task, "instance.exec_unavailable").await;
        idb::set_status(task, status::ACTIVE, now).await.unwrap();

        let agent = s.bus.agent().unwrap();
        agent.hold_kind(INSTANCE_EXEC);
        let (status, first) = exec(&s, task, json!({"command": "true"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        refused(&s, task, "operation.target_busy").await;
        s.bus.release_held();
        finished(&s, first["data"]["id"].as_str().unwrap()).await;

        crate::presence::test_go_offline(&s, "dev", Utc::now()).await;
        refused(&s, task, "node.offline").await;
        assert_eq!(agent.runs().len(), 1);
    }

    #[laravel::test(app = hub)]
    async fn instance_exec_validation_names_the_field_and_never_its_value(app: Application) {
        let s = state(&app).await;
        let (_, task) = task(&s).await;
        for (body, field) in [
            (json!({}), "command"),
            (json!({"command": " "}), "command"),
            (json!({"command": [SECRET]}), "command"),
            (json!({"command": SECRET.repeat(1000)}), "command"),
            (json!({"command": SECRET, "cwd": "../etc"}), "cwd"),
            (json!({"command": SECRET, "cwd": "/etc"}), "cwd"),
            (
                json!({"command": SECRET, "timeout_seconds": 0}),
                "timeout_seconds",
            ),
            (
                json!({"command": SECRET, "timeout_seconds": 3601}),
                "timeout_seconds",
            ),
            (
                json!({"command": SECRET, "timeout_seconds": SECRET}),
                "timeout_seconds",
            ),
            (json!({"command": SECRET, SECRET: 1}), "body"),
            (json!(SECRET), "body"),
        ] {
            let (status, answer) = exec(&s, task, body).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{field}: {answer}"
            );
            assert!(
                answer["error"]["details"][field].is_array(),
                "{field}: {answer}"
            );
            assert!(!answer.to_string().contains(SECRET), "{answer}");
        }
        assert!(s.bus.agent().unwrap().runs().is_empty());
    }
}
