//! Schedule handler tests.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, assert_operations_hold_none_of, call, state};
use crate::db::{
    self,
    instances::status as instance_status,
    schedules::{self as sdb, status},
};
use orbit_hub_test_support::{instance_on, settle};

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
    let (status, res) = post(&s, S, Some(body(i + 99))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&res), "not_found");
    let failed = instance("other", instance_status::FAILED).await;
    let (status, res) = post(&s, S, Some(body(failed))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "schedule.target_unavailable");
    assert_eq!(crate::api::tests::operation_count().await, 0);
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

#[laravel::test(app = schedule_agent)]
async fn schedule_list_refuses_invalid_target_types_without_changes(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    db::record_seal_key("dev", &s.bus.agent().unwrap().seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let (status, op) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    settle(&s, &op["data"]).await;
    let before = sdb::list(&sdb::Filter::default(), 50).await.unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].status, status::ACTIVE);
    let operations = crate::api::tests::operation_count().await;
    let orders = s.bus.agent().unwrap().runs().len();
    let (status, res) = call(&s, Method::GET, &format!("{S}?target_type=bad"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(code(&res), "schedule.target_invalid");
    assert_eq!(
        sdb::list(&sdb::Filter::default(), 50).await.unwrap(),
        before
    );
    assert_eq!(crate::api::tests::operation_count().await, operations);
    assert_eq!(s.bus.agent().unwrap().runs().len(), orders);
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
        started_at: None,
        trigger: None,
        finished_at: Utc::now(),
        status: orbit_proto::ScheduleRunStatus::Success,
        result: "success".into(),
        exit_code: Some(0),
        timer_state: Some(orbit_proto::ScheduleTimerState::Disabled),
    };
    let payload = serde_json::to_vec(&report).unwrap();
    assert!(crate::schedule_runs::answer(node, &payload).await.ok);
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

fn split_schedule_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, _params| match kind {
            orbit_proto::action::SCHEDULE_CREATE => Ok(json!({"enabled": true, "active": true})),
            orbit_proto::rpc::kind::SCHEDULE_LOGS => Ok(json!({
                "unit": "orbit-schedule.service",
                "output": "ran on worker",
                "truncated": false
            })),
            orbit_proto::action::SCHEDULE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = split_schedule_agent)]
async fn split_production_instance_schedules_route_to_worker_node(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("web", "10.0.0.21", &["app-prod".into()], now)
        .await
        .unwrap();
    db::insert_node("worker", "10.0.0.22", &["app-prod".into()], now)
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap().clone();
    for node in ["web", "worker"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
    let pid = db::instances::tests::project("split-shop").await;
    let inst = db::instances::insert(
        &db::instances::NewInstance {
            project_id: pid,
            node: "web".into(),
            worker_node: Some("worker".into()),
            name: "production".into(),
            branch: Some("main".into()),
            root: None,
            domain: Some("split-shop.orbit".into()),
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_production(inst.id, inst.id, "main", &"a".repeat(40), now)
        .await
        .unwrap();
    db::instances::set_status(inst.id, instance_status::ACTIVE, now)
        .await
        .unwrap();
    let commit = "b".repeat(40);
    db::instances::set_release(
        inst.id,
        &db::instances::Release {
            container: Some("instance-split-bbbbbbbbbbbb"),
            address: Some("10.253.0.40"),
            live: Some(&commit),
            old: None,
            artifact: None,
        },
        now,
    )
    .await
    .unwrap();

    // Schedule create Operation is recorded on and dispatched to worker_node (`worker`), not `web`.
    let (status, op) = post(
        &s,
        S,
        Some(json!({
            "target_type": "instance",
            "target_id": inst.id,
            "name": "laravel-scheduler",
            "calendar": "minutely",
            "command": "php artisan schedule:run",
            "start": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    assert_eq!(op["data"]["node"], "worker");
    settle(&s, &op["data"]).await;

    let sched = sdb::by_name(inst.id, "laravel-scheduler")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sched.status, status::ACTIVE);

    // Run report from web node is ignored; run report from worker node is recorded.
    let report = |exit| {
        serde_json::to_vec(&orbit_proto::ScheduleRun {
            instance_id: Some(inst.id.unsigned_abs()),
            schedule_id: sched.id.clone(),
            started_at: None,
            trigger: None,
            finished_at: Utc::now(),
            status: orbit_proto::ScheduleRunStatus::Success,
            result: "success".into(),
            exit_code: Some(exit),
            timer_state: Some(orbit_proto::ScheduleTimerState::Enabled),
        })
        .unwrap()
    };
    assert!(crate::schedule_runs::answer("web", &report(7)).await.ok);
    assert_eq!(
        sdb::get(&sched.id)
            .await
            .unwrap()
            .unwrap()
            .last_run
            .last_run_exit_code,
        None
    );

    assert!(crate::schedule_runs::answer("worker", &report(0)).await.ok);
    assert_eq!(
        sdb::get(&sched.id)
            .await
            .unwrap()
            .unwrap()
            .last_run
            .last_run_exit_code,
        Some(0)
    );

    // Enable/run/disable/logs/destroy all target worker_node (`worker`).
    let schedule_path = format!("{S}/{}", sched.id);
    for verb in ["enable", "run", "disable"] {
        let (st, op) = post(&s, &format!("{schedule_path}/{verb}"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{verb}: {op}");
        assert_eq!(op["data"]["node"], "worker", "{verb}");
        settle(&s, &op["data"]).await;
    }
    let (st, logs) = call(&s, Method::GET, &format!("{schedule_path}/logs"), None).await;
    assert_eq!(st, StatusCode::OK, "{logs}");
    assert_eq!(logs["data"]["output"], "ran on worker");
    let (st, op) = call(&s, Method::DELETE, &schedule_path, None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{op}");
    assert_eq!(op["data"]["node"], "worker");
    settle(&s, &op["data"]).await;
    assert!(sdb::get(&sched.id).await.unwrap().is_none());
    let runs = agent.runs();
    assert!(!runs.is_empty());
    assert!(
        runs.iter().all(|r| r.node == "worker"),
        "expected every schedule order on worker, got {runs:?}"
    );
}

/// A node that keeps which Schedules have units and whether each timer is on. Its `logs` answer `timer on` or
/// `timer off`. With `lose_first_enable` the first enable takes effect and its receipt is lost.
fn node_with_units(state: &mut crate::AppState, lose_first_enable: bool) {
    use orbit_proto::{ActionError, action};
    let units = std::sync::Mutex::new(std::collections::HashMap::<String, bool>::new());
    let lose = std::sync::atomic::AtomicBool::new(lose_first_enable);
    let agent = crate::bus::fake::Agent::new(move |kind, params| {
        let mut units = units.lock().unwrap();
        let id = params["schedule_id"].as_str().unwrap().to_owned();
        if kind == action::SCHEDULE_CREATE {
            let on = params["desired"] == "enabled";
            units.insert(id, on);
            return Ok(json!({"enabled": on, "active": on}));
        }
        if kind == action::SCHEDULE_DESTROY {
            return Ok(json!({"removed": units.remove(&id).is_some()}));
        }
        let Some(on) = units.get_mut(&id) else {
            return Err(ActionError::coded("schedule.not_found", "no units"));
        };
        match kind {
            action::SCHEDULE_ENABLE => {
                *on = true;
                if lose.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(ActionError::coded("operation.timed_out", "no answer"));
                }
            }
            action::SCHEDULE_DISABLE => *on = false,
            orbit_proto::rpc::kind::SCHEDULE_LOGS => {
                let output = if *on { "timer on" } else { "timer off" };
                return Ok(json!({"unit": "u", "output": output, "truncated": false}));
            }
            _ => {}
        }
        Ok(json!({"enabled": *on, "active": *on}))
    });
    state.bus = std::sync::Arc::new(
        crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
    );
    state.process_admission_wait = std::time::Duration::from_millis(20);
}

fn unit_node() -> Application {
    crate::app::testing_with(|state| node_with_units(state, false))
}

fn lossy_unit_node() -> Application {
    crate::app::testing_with(|state| node_with_units(state, true))
}

/// A production Instance without a release on the online node `dev`.
async fn production_instance(s: &TestState) -> i64 {
    let now = Utc::now();
    db::insert_node("dev", "h", &["app-prod".into()], now)
        .await
        .unwrap();
    db::record_seal_key("dev", &s.bus.agent().unwrap().seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", now)
        .await
        .unwrap();
    let i = instance_on("dev", "shop", "laravel-app", instance_status::ACTIVE).await;
    db::instances::set_production(i, i, "main", &"a".repeat(40), now)
        .await
        .unwrap();
    i
}

/// Makes a release live. The node holds no units, as when the release left every Schedule out.
async fn release(i: i64) {
    db::instances::set_release(
        i,
        &db::instances::Release {
            container: Some("instance-shop-bbbbbbbbbbbb"),
            address: Some("10.253.0.40"),
            live: Some(&"b".repeat(40)),
            old: None,
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
}

/// The disabled Project schedule `name` for `production`, and the Schedule recorded from it on Instance `i`.
async fn linked_schedule(i: i64, name: &str, desired: &str) -> (sdb::ProjectSchedule, String) {
    let now = Utc::now();
    let definition = sdb::ProjectSchedule {
        id: uuid::Uuid::new_v4().to_string(),
        project_id: db::instances::get(i).await.unwrap().unwrap().project_id,
        name: name.into(),
        environments: vec!["production".into()],
        target_kind: sdb::TargetKind::Command,
        enabled: false,
        concurrency: Default::default(),
        spec: sdb::ProjectScheduleSpec::Command {
            command: format!("php artisan schedule:run --no-interaction --token={SECRET}"),
            calendar: "minutely".into(),
            timeout_seconds: 60,
        },
        runs: Default::default(),
    };
    sdb::save_project_schedule(&definition, now).await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    sdb::save(&sdb::Schedule {
        id: id.clone(),
        instance_id: Some(i),
        node: None,
        working_directory: None,
        user: None,
        project_schedule_id: Some(definition.id.clone()),
        name: name.into(),
        calendar: "minutely".into(),
        command: format!("php artisan schedule:run --no-interaction --token={SECRET}"),
        timeout_seconds: 60,
        desired_timer_state: desired.into(),
        status: status::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        created_at: now,
        updated_at: now,
        last_run: Default::default(),
    })
    .await
    .unwrap();
    (definition, id)
}

/// Enables or disables the Project schedule and its timers, and waits for them. Answers why each was skipped.
async fn change(s: &TestState, id: &str, enable: bool) -> Vec<Option<&'static str>> {
    sdb::set_project_schedule_enabled(id, enable, None, Utc::now())
        .await
        .unwrap();
    let timers = super::set_project_timers(s, id, enable).await.unwrap();
    for op in timers.iter().filter_map(|t| t.operation_id) {
        settle(s, &json!({"id": op})).await;
    }
    timers.iter().map(|t| t.skipped).collect()
}

/// The recorded timer state and failure of a Schedule.
async fn recorded(id: &str) -> (String, Option<String>) {
    let s = sdb::get(id).await.unwrap().unwrap();
    (s.desired_timer_state, s.error_code)
}

fn on() -> (String, Option<String>) {
    (sdb::desired::ENABLED.into(), None)
}

fn off() -> (String, Option<String>) {
    (sdb::desired::DISABLED.into(), None)
}

/// What the node says about the Schedule's timer, or the refusal of its logs.
async fn on_node(s: &TestState, id: &str) -> (StatusCode, String) {
    let (status, body) = call(s, Method::GET, &format!("{S}/{id}/logs"), None).await;
    let text = body["data"]["output"].as_str().unwrap_or(code(&body));
    (status, text.to_owned())
}

fn timer_is(state: &str) -> (StatusCode, String) {
    (StatusCode::OK, format!("timer {state}"))
}

fn not_installed() -> (StatusCode, String) {
    (StatusCode::CONFLICT, "schedule.not_found".into())
}

async fn leave_out_units(s: &TestState, i: i64, id: &str) {
    crate::operations::send_action(
        s,
        "dev",
        orbit_proto::action::SCHEDULE_DESTROY,
        json!({"instance_id": i, "schedule_id": id}),
    )
    .await
    .unwrap();
}

/// A Project schedule's change reaches a live release, which may lack the units, and only records a `disable` where
/// no release is live yet. A busy Instance is skipped.
#[laravel::test(app = unit_node)]
async fn project_schedule_timers_follow_a_production_release(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let i = production_instance(&s).await;
    let (definition, id) = linked_schedule(i, "laravel-scheduler", sdb::desired::ENABLED).await;

    // No release yet: a disable is only recorded, an enable is skipped.
    assert_eq!(change(&s, &definition.id, false).await, [None]);
    assert_eq!(recorded(&id).await, off());
    assert_eq!(
        change(&s, &definition.id, true).await,
        [Some("schedule.target_unavailable")]
    );
    assert_eq!(recorded(&id).await, off());
    assert!(agent.runs().is_empty());

    // A release that left it out: a disable finds the timer off, an enable installs it.
    release(i).await;
    assert_eq!(change(&s, &definition.id, false).await, [None]);
    assert_eq!(recorded(&id).await, off());
    assert_eq!(on_node(&s, &id).await, not_installed());
    assert_eq!(change(&s, &definition.id, true).await, [None]);
    assert_eq!(recorded(&id).await, on());
    assert_eq!(on_node(&s, &id).await, timer_is("on"));
    // A repeated disable stays safe.
    for _ in 0..2 {
        assert_eq!(change(&s, &definition.id, false).await, [None]);
        assert_eq!(recorded(&id).await, off());
        assert_eq!(on_node(&s, &id).await, timer_is("off"));
    }

    // A change overtaken by a later one leaves the timer to it.
    assert!(
        super::set_project_timers(&s, &definition.id, true)
            .await
            .unwrap()
            .is_empty()
    );
    // It never turns on a timer in an environment the Project schedule no longer names.
    sdb::save_project_schedule(
        &sdb::ProjectSchedule {
            environments: vec!["development".into()],
            ..definition.clone()
        },
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        change(&s, &definition.id, true).await,
        [Some("schedule.project_schedule_inactive")]
    );
    let mut deploy = crate::operations::record("dev", "instance.deploy", json!({"instance_id": i}))
        .await
        .unwrap();
    assert_eq!(
        change(&s, &definition.id, true).await,
        [Some("operation.target_busy")]
    );
    crate::operations::conclude(&mut deploy, Ok(json!({})));
    db::finish_operation(&deploy).await.unwrap();
    assert_eq!(on_node(&s, &id).await, timer_is("off"));
    assert_operations_hold_none_of(&[SECRET]).await;
}

/// An enable that took effect but whose receipt was lost leaves the timer recorded as off. A disable still stops it.
#[laravel::test(app = lossy_unit_node)]
async fn a_project_disable_stops_a_timer_whose_enable_receipt_was_lost(app: Application) {
    let s = state(&app).await;
    let i = production_instance(&s).await;
    release(i).await;
    let (definition, id) = linked_schedule(i, "laravel-scheduler", sdb::desired::DISABLED).await;
    // Its units are in the release, with the timer off.
    crate::operations::send_action(
        &s,
        "dev",
        orbit_proto::action::SCHEDULE_CREATE,
        json!({"instance_id": i, "schedule_id": id, "desired": "disabled"}),
    )
    .await
    .unwrap();

    assert_eq!(change(&s, &definition.id, true).await, [None]);
    let (desired, error) = recorded(&id).await;
    assert_eq!(desired, sdb::desired::DISABLED);
    assert_eq!(error.as_deref(), Some("schedule.activation_failed"));
    assert_eq!(on_node(&s, &id).await, timer_is("on"));

    for _ in 0..2 {
        assert_eq!(change(&s, &definition.id, false).await, [None]);
        assert_eq!(recorded(&id).await, off());
        assert_eq!(on_node(&s, &id).await, timer_is("off"));
    }
}

/// One Schedule that a release left out comes back by `schedule:enable` once its Project schedule reaches the Instance
/// again. Its sibling stays out, and no action fails only because the units are missing.
#[laravel::test(app = unit_node)]
async fn a_schedule_left_out_of_a_release_is_enabled_by_itself(app: Application) {
    let s = state(&app).await;
    let i = production_instance(&s).await;
    release(i).await;
    let (definition, id) = linked_schedule(i, "laravel-scheduler", sdb::desired::DISABLED).await;
    let (sibling_definition, sibling) = linked_schedule(i, "report", sdb::desired::DISABLED).await;
    let act = async |verb: &str| {
        let (status, op) = post(&s, &format!("{S}/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{verb}: {op}");
        let done = crate::api::tests::finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{verb}: {done}");
        done["result"].clone()
    };
    let agent = s.bus.agent().unwrap();

    // While the Project schedule is disabled, a run by hand works and leaves the timer off.
    // A disable answers as the node does where the units are, and installs nothing.
    for _ in 0..2 {
        assert_eq!(
            act("disable").await,
            json!({"schedule_id": id, "timer": {
                "service": format!("orbit-schedule-{id}.service"),
                "timer": format!("orbit-schedule-{id}.timer"),
                "enabled": false,
                "active": false,
            }})
        );
        assert_eq!(on_node(&s, &id).await, not_installed());
    }
    let sent: Vec<_> = agent.runs().into_iter().map(|run| run.kind).collect();
    for kind in ["schedule.create", "schedule.enable", "schedule.run"] {
        assert!(!sent.iter().any(|sent| sent == kind), "{sent:?}");
    }
    let (status, refused) = post(&s, &format!("{S}/{id}/enable"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(code(&refused), "schedule.project_schedule_inactive");
    act("run").await;
    assert_eq!(on_node(&s, &id).await, timer_is("off"));
    leave_out_units(&s, i, &id).await;

    for restored in [&definition, &sibling_definition] {
        sdb::set_project_schedule_enabled(&restored.id, true, None, Utc::now())
            .await
            .unwrap();
    }
    act("enable").await;
    assert_eq!(recorded(&id).await, on());
    assert_eq!(on_node(&s, &id).await, timer_is("on"));
    assert_eq!(on_node(&s, &sibling).await, not_installed());
    assert_eq!(recorded(&sibling).await, off());
    // Where the units are, a disable passes on the node's own answer.
    assert_eq!(
        act("disable").await["timer"],
        json!({"enabled": false, "active": false})
    );
    assert_operations_hold_none_of(&[SECRET]).await;
}

/// A run by hand of a Project schedule needs a live release, also installs units the release left out, and works while the
/// Project schedule is disabled. An environment it no longer names is refused.
#[laravel::test(app = unit_node)]
async fn a_project_schedule_runs_by_hand_in_a_live_release_only(app: Application) {
    let s = state(&app).await;
    let i = production_instance(&s).await;
    let (definition, id) = linked_schedule(i, "laravel-scheduler", sdb::desired::ENABLED).await;
    let refused = async |definition: &sdb::ProjectSchedule| {
        let done = super::run_project_schedule(&s, definition, Some("k"))
            .await
            .unwrap();
        assert!(done.runs.is_empty());
        done.unavailable[0].error_code
    };
    assert_eq!(refused(&definition).await, "schedule.target_unavailable");
    release(i).await;
    let elsewhere = sdb::ProjectSchedule {
        environments: vec!["development".into()],
        ..definition.clone()
    };
    assert_eq!(
        refused(&elsewhere).await,
        "schedule.project_schedule_inactive"
    );
    sdb::set_state(&id, status::FAILED, None, Utc::now())
        .await
        .unwrap();
    assert_eq!(refused(&definition).await, "schedule.state_invalid");
    sdb::set_state(&id, status::ACTIVE, None, Utc::now())
        .await
        .unwrap();

    let started = super::run_project_schedule(&s, &definition, Some("k"))
        .await
        .unwrap();
    assert!(started.unavailable.is_empty());
    let op = started.runs[0].operation_id.clone().unwrap();
    settle(&s, &json!({"id": op})).await;
    let runs = sdb::list_project_schedule_runs(&definition.id, None, 10)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "succeeded");
    assert_eq!(on_node(&s, &id).await, timer_is("off"));
    assert_operations_hold_none_of(&[SECRET]).await;
}

fn leaking_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| {
            Err(orbit_proto::ActionError::coded(
                "schedule.failed",
                format!(
                    "php artisan schedule:run --no-interaction --token={SECRET} | {ENV_SECRET} | API_TOKEN=abcd1234efgh {}",
                    "x".repeat(2 * sdb::RUN_TEXT_MAX)
                ),
            ))
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A failed run keeps a bounded reason without the command, the Instance's environment or a credential.
#[laravel::test(app = leaking_agent)]
async fn a_failed_project_run_keeps_a_redacted_reason(app: Application) {
    let s = state(&app).await;
    let i = production_instance(&s).await;
    release(i).await;
    let environment = json!({"SERVICE_VALUE": ENV_SECRET});
    db::instances::set_environment(i, environment.as_object().unwrap(), Utc::now())
        .await
        .unwrap();
    let (definition, _) = linked_schedule(i, "laravel-scheduler", sdb::desired::DISABLED).await;
    let started = super::run_project_schedule(&s, &definition, None)
        .await
        .unwrap();
    settle(&s, &json!({"id": started.runs[0].operation_id})).await;
    let run = sdb::list_project_schedule_runs(&definition.id, None, 1)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_code.as_deref(), Some("schedule.failed"));
    assert!(run.finished_at.is_some());
    let error = run.error.unwrap();
    assert!(error.contains("[REDACTED]"), "{error}");
    assert_eq!(error.chars().count(), sdb::RUN_TEXT_MAX);
    for secret in [SECRET, ENV_SECRET, "abcd1234efgh"] {
        assert!(!error.contains(secret), "{error}");
    }
    let shown = sdb::get_project_schedule(definition.project_id, &definition.name)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown.runs.last_run_status.as_deref(), Some("failed"));
    assert_eq!(shown.runs.last_run_at, run.finished_at);
}
