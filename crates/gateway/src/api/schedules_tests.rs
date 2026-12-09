//! Schedule, Project schedule, dev deploy step and teardown step handler tests against an in-memory database. NATS is
//! not running, so each Schedule Operation fails at the node; the local run covers the agent paths.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::instances::tests::{instance_on, settle};
use crate::api::tests::{TestState, assert_operations_hold_none_of, call, state};
use crate::db::{
    self,
    instances::status as instance_status,
    schedules::{self as sdb, status},
};

const S: &str = "/api/v1/schedules";
const SECRET: &str = "s3cret-token";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn instance(slug: &str, status: &str) -> i64 {
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    instance_on("dev", slug, "laravel-app", status).await
}

fn body(instance: i64) -> Value {
    json!({"target_type": "instance", "target_id": instance, "name": "scheduler", "calendar": "minutely",
           "command": format!("php artisan schedule:run --token={SECRET}")})
}

async fn post(s: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    call(s, Method::POST, uri, body).await
}

#[laravel::test(app = crate::app::testing)]
async fn create_checks_orbits_schedule_rules(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let cases = [
        (json!({"target_type": "node"}), "schedule.target_invalid"),
        (json!({"target_id": 0}), "schedule.target_invalid"),
        (json!({"name": "Bad"}), "schedule.name_invalid"),
        (json!({"name": "a--b"}), "schedule.name_invalid"),
        (json!({"name": "a".repeat(64)}), "schedule.name_invalid"),
        (
            json!({"calendar": "*/5 * * * *"}),
            "schedule.calendar_invalid",
        ),
        (
            json!({"calendar": "daily\u{7f}"}),
            "schedule.calendar_invalid",
        ),
        (json!({"command": "a\nb"}), "schedule.command_invalid"),
        (
            json!({"command": "x".repeat(4097)}),
            "schedule.command_invalid",
        ),
        (
            json!({"timeout_seconds": 86_401}),
            "schedule.timeout_invalid",
        ),
        (json!({"surprise": 1}), "validation.failed"),
        (json!({"start": "yes"}), "validation.failed"),
    ];
    for (change, want) in cases {
        let mut b = body(i);
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (status, res) = post(&s, S, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{change} {res}");
        assert_eq!(code(&res), want, "{change}");
    }
    let (status, _) = post(&s, S, Some(body(i + 99))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let failed = instance("other", instance_status::FAILED).await;
    let (status, res) = post(&s, S, Some(body(failed))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "schedule.target_unavailable");
}

#[laravel::test(app = crate::app::testing)]
async fn a_schedule_is_created_controlled_and_destroyed_through_operations(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let (status, op) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    assert_eq!(op["data"]["kind"], "schedule.create");
    settle(&s, &op["data"]).await;

    // No node answers: the Schedule is failed with Orbit's install code.
    let (_, listed) = call(
        &s,
        Method::GET,
        &format!("{S}?target_type=instance&target_id={i}"),
        None,
    )
    .await;
    let item = &listed["data"][0];
    assert_eq!(item["name"], "scheduler");
    assert_eq!(item["status"], "failed");
    assert_eq!(item["error_code"], "schedule.install_failed");
    assert_eq!(item["desired_timer_state"], "enabled");
    assert_eq!(item["target_type"], "instance");
    assert!(
        item.get("command").is_none(),
        "a list leaves the command out"
    );
    let id = item["id"].as_str().unwrap().to_owned();
    let (status, shown) = call(&s, Method::GET, &format!("{S}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(shown["data"]["command"].as_str().unwrap().contains(SECRET));

    // The same Schedule again starts its install again; other values under its name refuse.
    let (status, again) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    settle(&s, &again["data"]).await;
    let mut other = body(i);
    other["calendar"] = json!("hourly");
    let (status, res) = post(&s, S, Some(other)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "schedule.retry_conflict");

    // Only an active Schedule is enabled, disabled, run or read.
    for verb in ["enable", "disable", "run"] {
        let (status, res) = post(&s, &format!("{S}/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{verb}");
        assert_eq!(code(&res), "schedule.state_invalid", "{verb}");
    }
    let (status, res) = call(&s, Method::GET, &format!("{S}/{id}/logs"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "schedule.state_invalid");

    sdb::set_state(&id, status::ACTIVE, None, Utc::now())
        .await
        .unwrap();
    for (verb, kind) in [
        ("enable", "schedule.enable"),
        ("disable", "schedule.disable"),
        ("run", "schedule.run"),
    ] {
        let (status, op) = post(&s, &format!("{S}/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{verb} {op}");
        assert_eq!(op["data"]["kind"], kind);
        settle(&s, &op["data"]).await;
        let shown = sdb::get(&id).await.unwrap().unwrap();
        assert_eq!(
            shown.status,
            status::ACTIVE,
            "{verb} keeps the Schedule active"
        );
        assert!(shown.error_code.is_some(), "{verb} records the failure");
    }
    let (status, res) = call(&s, Method::GET, &format!("{S}/{id}/logs?lines=0"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let (status, res) = call(&s, Method::GET, &format!("{S}/{id}/logs?lines=5"), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code(&res), "schedule.node_unreachable");

    let (status, op) = call(&s, Method::DELETE, &format!("{S}/{id}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    assert_eq!(op["data"]["kind"], "schedule.destroy");
    settle(&s, &op["data"]).await;
    let kept = sdb::get(&id).await.unwrap().unwrap();
    assert_eq!(
        kept.status,
        status::FAILED,
        "a failed destroy keeps the record"
    );
    assert_eq!(kept.error_code.as_deref(), Some("schedule.remove_failed"));

    let (status, _) = call(&s, Method::GET, &format!("{S}/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_operations_hold_none_of(&[SECRET]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn project_schedules_are_named_specs_with_hidden_commands_in_lists(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/schedules";
    let def = json!({"name": "scheduler", "environments": ["development"],
                     "spec": {"command": format!("php artisan schedule:run --token={SECRET}"), "calendar": "minutely", "timeout_seconds": 60}});
    let (status, created) = post(&s, url, Some(def.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["spec"]["calendar"], "minutely");
    let (status, res) = post(&s, url, Some(def.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "project_schedule.name_taken");
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert!(listed["data"][0]["spec"].get("command").is_none());
    let (_, shown) = call(&s, Method::GET, &format!("{url}/scheduler"), None).await;
    assert!(
        shown["data"]["spec"]["command"]
            .as_str()
            .unwrap()
            .contains(SECRET)
    );

    for (change, field) in [
        (json!({"environments": []}), "environments"),
        (json!({"environments": ["staging"]}), "environments"),
        (
            json!({"environments": ["development", "development"]}),
            "environments",
        ),
        (json!({"name": "Bad"}), "name"),
        (
            json!({"spec": {"command": "x", "calendar": "* * * * *", "timeout_seconds": 1}}),
            "spec",
        ),
        (
            json!({"spec": {"command": "x", "calendar": "daily", "timeout_seconds": 0}}),
            "spec",
        ),
    ] {
        let mut b = def.clone();
        b["name"] = json!("other");
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (status, res) = post(&s, url, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{change}");
        assert_eq!(res["error"]["code"], "validation.failed", "{res}");
        assert!(res["error"]["details"][field].is_array(), "{field}: {res}");
    }
    let (status, res) = post(&s, url, Some(json!({"name": "x"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");

    let mut changed = def.clone();
    changed["name"] = json!("runner");
    changed["environments"] = json!(["production", "development"]);
    let (status, updated) = call(&s, Method::PUT, &format!("{url}/scheduler"), Some(changed)).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["name"], "runner");
    assert_eq!(updated["data"]["id"], created["data"]["id"]);
    let (status, _) = call(&s, Method::GET, &format!("{url}/scheduler"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&s, Method::DELETE, &format!("{url}/runner"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(listed["data"], json!([]));
}

#[laravel::test(app = crate::app::testing)]
async fn dev_deploy_steps_follow_orbits_list_rules(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/dev-deploy-steps";
    let (status, created) = post(
        &s,
        url,
        Some(json!({"name": "composer", "command": "composer install",
        "inputs": ["composer.lock", "apps/web/"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["data"],
        json!({"name": "composer", "command": "composer install", "timeout_seconds": 300, "required": true,
               "inputs": ["composer.lock", "apps/web"]})
    );
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "warm", "command": "php artisan optimize",
        "required": false, "timeout_seconds": 900, "before": "composer"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // 300 + 900 + 900 + 900 + 900 > 3600 refuses.
    for name in ["a", "b"] {
        let (status, _) = post(
            &s,
            url,
            Some(json!({"name": name, "command": "x", "timeout_seconds": 900})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "c", "command": "x", "timeout_seconds": 900})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, listed) = call(&s, Method::GET, url, None).await;
    let names: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["warm", "composer", "a", "b"]);
    // `null` clears the inputs; a missing member keeps them.
    let (status, updated) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"required": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["data"]["inputs"],
        json!(["composer.lock", "apps/web"])
    );
    let (status, updated) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"inputs": ["apps/api/"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["inputs"], json!(["apps/api"]));
    let (status, invalid) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"inputs": ["apps/api", "apps/api/"]})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(invalid["error"]["details"]["inputs"].is_array());
    let (_, updated) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"inputs": null})),
    )
    .await;
    assert_eq!(updated["data"]["inputs"], json!([]));
    let (status, _) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{url}/nope"),
        Some(json!({"command": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&res), "development_deploy_step.not_found");
    let (status, removed) = call(&s, Method::DELETE, &format!("{url}/a"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["data"]["name"], "a");
}

#[laravel::test(app = crate::app::testing)]
async fn teardown_steps_follow_the_setup_step_rules(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/teardown-steps";
    let (status, created) = post(
        &s,
        url,
        Some(json!({"name": "drop", "command": "php artisan db:wipe"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["data"],
        json!({"name": "drop", "command": "php artisan db:wipe", "timeout_seconds": 240})
    );
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "x", "command": "x", "inputs": []})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "teardown steps take no inputs"
    );
    // A teardown step runs up to 900 s; past the old 540 s total is fine, and `rebalance` is no field.
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "notify", "command": "x", "timeout_seconds": 901})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = post(
        &s,
        url,
        Some(
            json!({"name": "notify", "command": "x", "timeout_seconds": 400,
        "before": "drop", "rebalance": [{"name": "drop", "timeout_seconds": 100}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = post(
        &s,
        url,
        Some(json!({"name": "notify", "command": "x", "timeout_seconds": 900, "before": "drop"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(listed["data"][0]["name"], "notify");
    assert_eq!(listed["data"][0]["timeout_seconds"], 900);
    assert_eq!(listed["data"][1]["timeout_seconds"], 240);
    let (status, res) = call(&s, Method::PATCH, &format!("{url}/drop"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&res), "validation.failed");
    assert!(res["error"]["details"]["body"].is_array(), "{res}");
    let (status, res) = call(&s, Method::DELETE, &format!("{url}/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&res), "teardown_step.not_found");
    let (status, _) = call(&s, Method::DELETE, &format!("{url}/drop"), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[laravel::test(app = crate::app::testing)]
async fn list_and_show_carry_the_last_run(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let (_, op) = post(&s, S, Some(body(i))).await;
    settle(&s, &op["data"]).await;
    let id = sdb::for_instance(i).await.unwrap()[0].id.clone();
    let (_, shown) = call(&s, Method::GET, &format!("{S}/{id}"), None).await;
    for field in [
        "last_run_at",
        "last_run_status",
        "last_run_exit_code",
        "timer_state",
    ] {
        assert!(shown["data"][field].is_null(), "{field}: {shown}");
    }
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let run = sdb::LastRun {
        last_run_at: Some(at),
        last_run_status: Some("error".into()),
        last_run_exit_code: Some(3),
        timer_state: Some("disabled".into()),
    };
    assert!(sdb::record_run(&id, &run, Utc::now()).await.unwrap());
    let (_, shown) = call(&s, Method::GET, &format!("{S}/{id}"), None).await;
    let (_, listed) = call(&s, Method::GET, S, None).await;
    for v in [&shown["data"], &listed["data"][0]] {
        assert_eq!(v["last_run_at"], json!(at), "{v}");
        assert_eq!(v["last_run_status"], "error");
        assert_eq!(v["last_run_exit_code"], 3);
        assert_eq!(v["timer_state"], "disabled");
    }
}

const ENV_SECRET: &str = "unlabelled-secret-value";

fn schedule_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == orbit_proto::rpc::kind::SCHEDULE_LOGS {
                assert!(
                    params["redact"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v == ENV_SECRET)
                );
                return Ok(json!({
                    "unit": "u",
                    "output": format!("started\nran run --token={SECRET}\nconfig {ENV_SECRET}\nconnecting to postgres://app:dsn-password@db/app\n"),
                    "truncated": true,
                }));
            }
            Ok(json!({"enabled": true, "active": true}))
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = schedule_agent)]
async fn schedule_logs_redact_instance_env_and_use_a_sealed_read(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let env = json!({"SERVICE_KEY": ENV_SECRET});
    db::instances::set_environment(i, env.as_object().unwrap(), Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let (_, op) = post(&s, S, Some(body(i))).await;
    settle(&s, &op["data"]).await;
    let id = sdb::for_instance(i).await.unwrap()[0].id.clone();
    let before = operation_count().await;
    let (status, answer) = call(&s, Method::GET, &format!("{S}/{id}/logs?lines=5"), None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let payload = &answer["data"];
    assert_eq!(payload["id"], id);
    assert_eq!(payload["truncated"], true);
    assert_eq!(payload["lines"], 5);
    let output = payload["output"].as_str().unwrap();
    assert!(output.starts_with("started\n"));
    for secret in [SECRET, ENV_SECRET, "dsn-password"] {
        assert!(!output.contains(secret), "{output}");
    }
    assert_eq!(operation_count().await, before);
    let wire = agent
        .wire_orders()
        .into_iter()
        .find(|w| w.order.kind == orbit_proto::rpc::kind::SCHEDULE_LOGS)
        .unwrap();
    assert!(
        !serde_json::to_string(&wire.order)
            .unwrap()
            .contains(ENV_SECRET)
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn schedule_show_is_a_tool_with_a_safe_response(app: Application) {
    use crate::api::tests::GatewayRequests;
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let (_, op) = post(&s, S, Some(body(i))).await;
    settle(&s, &op["data"]).await;
    let id = sdb::for_instance(i).await.unwrap()[0].id.clone();
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "schedule-show", "arguments": {"schedule": id}},
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["data"]["name"], "scheduler");
    assert!(payload["data"].get("command").is_none());
}

async fn operation_count() -> i64 {
    db::sql("SELECT COUNT(*) FROM operations")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// A sleeping development Instance refuses every Schedule action with `409 schedule.target_inactive` before any
/// Operation or node call. Like Orbit's `forInspection` and `forRemoval`, logs and destroy accept a `failed`
/// Instance; changes need an `active` one.
#[laravel::test(app = crate::app::testing)]
async fn a_sleeping_instance_refuses_schedule_actions_at_admission(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let (_, op) = post(&s, S, Some(body(i))).await;
    settle(&s, &op["data"]).await;
    let id = sdb::by_name(i, "scheduler").await.unwrap().unwrap().id;
    sdb::set_state(&id, status::ACTIVE, None, Utc::now())
        .await
        .unwrap();
    db::instances::set_power(i, db::instances::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let ops_before = operation_count().await;

    let mut other = body(i);
    other["name"] = json!("second");
    let cases = [
        (Method::POST, S.to_owned(), Some(other)),
        (Method::POST, format!("{S}/{id}/enable"), None),
        (Method::POST, format!("{S}/{id}/disable"), None),
        (Method::POST, format!("{S}/{id}/run"), None),
        (Method::DELETE, format!("{S}/{id}"), None),
        (Method::GET, format!("{S}/{id}/logs"), None),
    ];
    for (method, uri, payload) in cases {
        let (code_, res) = call(&s, method.clone(), &uri, payload).await;
        assert_eq!(code_, StatusCode::CONFLICT, "{method} {uri}: {res}");
        assert_eq!(
            code(&res),
            "schedule.target_inactive",
            "{method} {uri}: {res}"
        );
    }
    assert_eq!(
        operation_count().await,
        ops_before,
        "a refused action records no Operation"
    );

    // Awake but failed: changes refuse, destroy is admitted.
    db::instances::set_power(i, db::instances::power::AWAKE, Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE instances SET status = 'failed' WHERE id = ?1")
        .unwrap()
        .bind(i)
        .update()
        .await
        .unwrap();
    let (code_, res) = post(&s, &format!("{S}/{id}/run"), None).await;
    assert_eq!(code_, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "schedule.target_unavailable", "{res}");
    let (code_, res) = call(&s, Method::DELETE, &format!("{S}/{id}"), None).await;
    assert_eq!(code_, StatusCode::ACCEPTED, "{res}");
}

fn short_hold() -> Application {
    crate::app::testing_with(|s| s.process_admission_wait = std::time::Duration::from_millis(300))
}

async fn finish_op(op: &db::Operation) {
    let mut done = op.clone();
    done.status = db::Status::Succeeded;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
}

/// Schedule Operations belong to the Instance holding/busy sets (blocking deploy, rollback, and
/// auto-deploy), and Schedule admission waits for running Instance Operations just as Process
/// admission does.
#[laravel::test(app = short_hold)]
async fn schedule_and_instance_operations_block_and_wait_for_each_other(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;

    // 1. A running schedule.* Operation is in holding_kinds and busy_kinds, blocking instance:deploy.
    let holding = crate::operations::instances::holding_kinds();
    let busy = crate::operations::instances::busy_kinds();
    for kind in [
        "schedule.create",
        "schedule.enable",
        "schedule.disable",
        "schedule.run",
        "schedule.destroy",
    ] {
        assert!(holding.contains(&kind), "{kind} missing from holding_kinds");
        assert!(busy.contains(&kind), "{kind} missing from busy_kinds");
    }

    let sched_op = crate::operations::record(
        "dev",
        "schedule.enable",
        json!({"schedule_id": uuid::Uuid::new_v4().to_string(), "instance_id": i}),
    )
    .await
    .unwrap();
    let t = std::time::Instant::now();
    let (status, res) = post(&s, &format!("/api/v1/instances/{i}/deploy"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(t.elapsed() >= std::time::Duration::from_millis(300));
    finish_op(&sched_op).await;

    // 2. While instance.deploy runs, schedule:create waits for it: refuses on timeout, admits when it ends in time.
    let deploy = crate::operations::record("dev", "instance.deploy", json!({"instance_id": i}))
        .await
        .unwrap();
    let t = std::time::Instant::now();
    let (status, res) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(300),
        "schedule:create did not wait for instance.deploy"
    );

    laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        finish_op(&deploy).await;
    });
    let (status, res) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;

    // 3. Same wait for enable/disable/run/destroy on an active Schedule.
    let id = sdb::by_name(i, "scheduler").await.unwrap().unwrap().id;
    sdb::set_state(&id, status::ACTIVE, None, Utc::now())
        .await
        .unwrap();
    let deploy = crate::operations::record("dev", "instance.deploy", json!({"instance_id": i}))
        .await
        .unwrap();
    let t = std::time::Instant::now();
    let (status, res) = post(&s, &format!("{S}/{id}/enable"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(300),
        "schedule:enable did not wait for instance.deploy"
    );
    laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        finish_op(&deploy).await;
    });
    let (status, res) = post(&s, &format!("{S}/{id}/enable"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
}

fn node_schedule_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            assert!(params["instance_id"].is_null(), "{params}");
            match kind {
                orbit_proto::action::SCHEDULE_CREATE => {
                    assert_eq!(params["working_directory"], "/srv/report");
                    assert_eq!(params["user"], "scheduler");
                    assert_eq!(params["desired"], "disabled");
                    Ok(json!({"enabled": false, "active": false}))
                }
                orbit_proto::rpc::kind::SCHEDULE_LOGS => Ok(
                    json!({"unit": "node-schedule.service", "output": "wrote report", "truncated": false}),
                ),
                orbit_proto::action::SCHEDULE_DESTROY => Ok(json!({"removed": true})),
                _ => Ok(json!({})),
            }
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = node_schedule_agent)]
async fn node_schedules_use_host_placement_and_keep_a_stable_timer_id(app: Application) {
    let s = state(&app).await;
    let node = "services";
    db::insert_node(node, "192.168.6.40", &[], Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(node, &agent.seal_key(node))
        .await
        .unwrap();
    crate::presence::test_seen(node, "0.1.0", Utc::now())
        .await
        .unwrap();
    let body = json!({
        "target_type": "node", "node": node, "name": "daily-report", "calendar": "daily",
        "command": "run-report", "working_directory": "/srv/report", "user": "scheduler", "start": false
    });
    let (status, op) = post(&s, S, Some(body.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    settle(&s, &op["data"]).await;
    let first = sdb::by_node_name(node, "daily-report")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.status, status::ACTIVE);
    assert_eq!(first.instance_id, None);
    assert_eq!(first.node.as_deref(), Some(node));
    assert_eq!(first.desired_timer_state, sdb::desired::DISABLED);

    let (_, retry) = post(&s, S, Some(body)).await;
    settle(&s, &retry["data"]).await;
    let (_, listed) = call(&s, Method::GET, &format!("{S}?node={node}"), None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    assert_eq!(listed["data"][0]["id"], first.id);
    assert!(listed["data"][0].get("command").is_none());
    assert_eq!(listed["data"][0]["user"], "scheduler");

    let report = orbit_proto::ScheduleRun {
        instance_id: None,
        schedule_id: first.id.clone(),
        finished_at: Utc::now(),
        status: orbit_proto::ScheduleRunStatus::Success,
        result: "success".into(),
        exit_code: Some(0),
        timer_state: Some(orbit_proto::ScheduleTimerState::Disabled),
    };
    let payload = serde_json::to_vec(&report).unwrap();
    let subject = orbit_proto::subject::schedule_runs(&s.subject_prefix, node);
    assert!(
        crate::schedule_runs::answer(&s.subject_prefix, &subject, &payload)
            .await
            .ok
    );
    assert_eq!(
        sdb::get(&first.id)
            .await
            .unwrap()
            .unwrap()
            .last_run
            .last_run_exit_code,
        Some(0)
    );

    let schedule_path = format!("{S}/{}", first.id);
    for verb in ["enable", "run", "disable"] {
        let (status, op) = post(&s, &format!("{schedule_path}/{verb}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{verb}: {op}");
        settle(&s, &op["data"]).await;
    }
    let (status, logs) = call(&s, Method::GET, &format!("{schedule_path}/logs"), None).await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    assert_eq!(logs["data"]["output"], "wrote report");
    let (status, op) = call(&s, Method::DELETE, &schedule_path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    settle(&s, &op["data"]).await;
    assert!(sdb::get(&first.id).await.unwrap().is_none());
}
