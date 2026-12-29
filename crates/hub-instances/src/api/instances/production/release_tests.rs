//! A production Instance's release against a fake agent: what each release carries (Processes and Schedules), the capacity it reserves beside other deploys on its node, and where Process and
//! Schedule changes go before and after its first release.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::instances::tests::instance_on;
use crate::api::tests::{call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{
    self,
    capacity::{self as cdb, Held},
    instances::{self as idb, status},
    processes::{self as pdb, NewProcess},
    schedules::{self as sdb, Schedule},
};

const GIB: u64 = 1 << 30;

#[laravel::test(app = crate::app::testing)]
async fn instance_update_sets_and_clears_the_idle_sleep_override(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "h", &[], Utc::now()).await.unwrap();
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let path = format!("/api/v1/instances/{id}");
    for (value, effective) in [(json!(true), true), (Value::Null, false)] {
        let (status, response) = call(
            &s,
            Method::PATCH,
            &path,
            Some(json!({"never_sleep": value})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["data"]["never_sleep"], effective);
        let (status, response) = call(&s, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["data"]["never_sleep"], effective);
    }
    let (status, _) = call(
        &s,
        Method::PATCH,
        &path,
        Some(json!({"never_sleep": "yes"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::app::testing)]
async fn instance_update_applies_metrics_to_a_sleeping_instance(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("dev", "h", &[], now).await.unwrap();
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_power(id, "asleep", now).await.unwrap();
    idb::set_never_sleep(id, Some(true), now).await.unwrap();
    idb::set_runtime(id, Some("8.5"), None, now).await.unwrap();
    let path = format!("/api/v1/instances/{id}");
    let (_, before) = call(&s, Method::GET, &path, None).await;
    assert_eq!(before["data"]["metrics"], false);

    for (value, effective) in [(json!(true), true), (Value::Null, false)] {
        let (status, response) =
            call(&s, Method::PATCH, &path, Some(json!({"metrics": value}))).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        for key in [
            "power",
            "never_sleep",
            "php_version",
            "bun_version",
            "deployment_branch",
            "shared_paths",
            "auto_deploy",
        ] {
            assert_eq!(response["data"][key], before["data"][key], "{key}");
        }
        assert_eq!(response["data"]["metrics"], effective);
        let (status, response) = call(&s, Method::GET, "/api/v1/instances", None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["data"][0]["metrics"], effective);
    }
    for body in [
        json!({"metrics": 1}),
        json!({"metrics": true, "unknown": true}),
    ] {
        let (status, response) = call(&s, Method::PATCH, &path, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert_eq!(response["error"]["code"], "validation.failed");
    }
    assert!(!idb::get(id).await.unwrap().unwrap().metrics);
}

#[laravel::test(app = crate::app::testing)]
async fn instance_update_opts_production_out_of_metrics_and_resets_to_default(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("prod", "h", &[], now).await.unwrap();
    let id = production(false).await;
    idb::set_deployment(id, Some("stable"), Some(&["storage".into()]), now)
        .await
        .unwrap();
    let path = format!("/api/v1/instances/{id}");
    for (value, effective) in [(json!(false), false), (Value::Null, true)] {
        let (status, response) =
            call(&s, Method::PATCH, &path, Some(json!({"metrics": value}))).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["data"]["metrics"], effective);
        assert_eq!(response["data"]["deployment_branch"], "stable");
        assert_eq!(response["data"]["shared_paths"], json!(["storage"]));
    }
}

/// The agent's answers, as far as the Hub reads them. The node has 15 GiB of its pool free: one release reserves
/// 10 GiB of it (a tenth of the pool beside the release).
fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    Ok(match kind {
        action::INSTANCE_SOURCE_READ => {
            json!({"branch": "main", "commit": "a".repeat(40), "dirty": false})
        }
        action::INSTANCE_CREATE => json!({"volume": "instance-1-shared"}),
        action::INSTANCE_CAPACITY_READ => json!({
            "mem_available": 8 * GIB,
            "pool": {"total": 100 * GIB, "used": 85 * GIB},
            "preparation": null, "live": null, "live_build_bytes": null,
        }),
        action::INSTANCE_DEPLOY | action::INSTANCE_ROLLBACK => json!({
            "action": "deploy", "commit": params["commit"], "phases": {}, "started": [],
        }),
        action::INSTANCE_RELEASE_READ => json!({
            "live": "2".repeat(40), "old": null, "address": "10.253.0.9", "artifact": "sha256:0",
        }),
        orbit_proto::rpc::kind::PROCESS_LOGS => {
            json!({"unit": "u", "output": ""})
        }
        _ => json!({"state": "active"}),
    })
}

fn release_agent() -> Application {
    crate::app::testing_with(|s| {
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(Agent::new(answer)),
        );
    })
}

/// Node `prod` (app-prod) and `dev` (app-dev), online with the fake agent's seal keys.
async fn nodes(agent: &Agent) {
    let now = Utc::now();
    for (node, role) in [("prod", "app-prod"), ("dev", "app-dev")] {
        db::insert_node(node, "h", &[], now).await.unwrap();
        db::set_role(node, role, "active", now).await.unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
}

/// An active production Instance on `prod`, with an active Route and with or without a live release.
async fn production(live: bool) -> i64 {
    production_for("laravel-app", live).await
}

async fn production_for(kind: &str, live: bool) -> i64 {
    let now = Utc::now();
    let id = instance_on("prod", "shop", kind, status::ACTIVE).await;
    idb::set_production(id, id, "main", &"1".repeat(40), now)
        .await
        .unwrap();
    let route = db::routes::insert(
        &db::routes::NewRoute {
            domain: "shop.orbit".into(),
            publication: "private".into(),
            node: "prod".into(),
            instance_id: Some(id),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(route, "active", now).await.unwrap();
    if live {
        let sha = "1".repeat(40);
        idb::set_release(
            id,
            &idb::Release {
                container: Some("instance-1-111111111111"),
                address: Some("10.253.0.9"),
                live: Some(&sha),
                old: None,
                artifact: None,
            },
            now,
        )
        .await
        .unwrap();
    }
    id
}

fn schedule(instance_id: i64, name: &str) -> Schedule {
    let now = Utc::now();
    Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        instance_id: Some(instance_id),
        node: None,
        working_directory: None,
        user: None,
        project_schedule_id: None,
        name: name.into(),
        calendar: "minutely".into(),
        command: "php artisan schedule:run".into(),
        timeout_seconds: 60,
        desired_timer_state: sdb::desired::ENABLED.into(),
        status: sdb::status::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        last_run: sdb::LastRun::default(),
        created_at: now,
        updated_at: now,
    }
}

fn of(runs: &[Run], kind: &str) -> Vec<Value> {
    runs.iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.params.clone())
        .collect()
}

async fn deploy(s: &crate::api::tests::TestState, id: i64, commit: &str) -> Value {
    let (st, res) = call(
        s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": commit})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

#[laravel::test(app = release_agent)]
async fn deploying_a_retained_commit_records_the_selection_error(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    nodes(agent).await;
    let id = production(true).await;

    let done = deploy(&s, id, &"1".repeat(40)).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "deployment.selection_invalid", "{done}");
    assert!(agent.runs().is_empty(), "{:?}", agent.runs());
}

#[laravel::test(app = release_agent)]
async fn non_laravel_production_deploys_also_probe_up(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    nodes(agent).await;
    let id = production_for("symfony-app", true).await;

    let done = deploy(&s, id, &"2".repeat(40)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let plan = of(&agent.runs(), action::INSTANCE_DEPLOY);
    assert_eq!(plan[0]["health_path"], "/up");
}

/// Each release carries the Instance's Processes, Schedules, both phases of its deploy steps and its access, so they
/// follow the live container; the deploy's capacity reservation is gone once its release ended.
#[laravel::test(app = release_agent)]
async fn a_release_carries_processes_schedules_steps_and_access(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;
    let id = production(true).await;
    for (name, phase) in [
        ("warm", "after_activation"),
        ("migrate", "before_activation"),
    ] {
        let (st, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy-steps"),
            Some(json!({"name": name, "command": format!("php artisan {name}"), "phase": phase})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");
    }
    let timer = schedule(id, "scheduler");
    sdb::save(&timer).await.unwrap();
    pdb::insert_process(
        &NewProcess {
            node: "prod".into(),
            instance_id: Some(id),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["php", "artisan", "queue:work"]})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let done = deploy(&s, id, &"2".repeat(40)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let plan = &of(&agent.runs(), action::INSTANCE_DEPLOY)[0];
    let names = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&plan["steps"]), ["migrate"]);
    assert_eq!(names(&plan["after_steps"]), ["warm"]);
    assert_eq!(plan["schedules"][0]["schedule_id"], json!(timer.id));
    assert_eq!(plan["schedules"][0]["desired"], "enabled");
    assert_eq!(plan["processes"][0]["name"], "queue");
    assert_eq!(plan["processes"][0]["start"], true);
    assert_eq!(plan["access"], json!({"endpoints": [], "hosts": []}));
    assert_eq!(cdb::others("prod", "none").await.unwrap(), Held::default());

    // A rollback carries the same Processes and Schedules and runs no deploy steps.
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-1-222222222222"),
            address: Some("10.253.0.9"),
            live: Some(&"2".repeat(40)),
            old: Some(&"1".repeat(40)),
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    let plan = &of(&agent.runs(), action::INSTANCE_ROLLBACK)[0];
    assert_eq!(plan["steps"], json!([]));
    assert_eq!(plan["after_steps"], json!([]));
    assert_eq!(plan["schedules"][0]["schedule_id"], json!(timer.id));
    assert_eq!(plan["processes"][0]["name"], "queue");
}

/// Orbit's capacity reservations: a deploy counts what other running deploys on its node reserved. A reservation of an
/// Operation that no longer runs counts for nothing.
#[laravel::test(app = release_agent)]
async fn parallel_deploys_on_one_node_respect_the_reservations(app: Application) {
    let s = state(&app).await;
    nodes(s.bus.agent().unwrap()).await;
    let id = production(true).await;
    let mut other =
        crate::operations::record("prod", "instance.deploy", json!({"instance_id": 999}))
            .await
            .unwrap();
    let held = Held {
        ram: 0,
        pool: 10 * GIB,
    };
    cdb::reserve(&other.id.to_string(), "prod", 999, held, Utc::now())
        .await
        .unwrap();
    let done = deploy(&s, id, &"2".repeat(40)).await;
    assert_eq!(done["status"], "failed", "{done}");
    let error = done["error"].as_str().unwrap();
    assert!(
        error.starts_with("deployment.node_capacity: pool needs"),
        "{error}"
    );
    assert!(error.contains("unreserved"), "{error}");
    assert!(of(&s.bus.agent().unwrap().runs(), action::INSTANCE_DEPLOY).is_empty());

    other.status = db::Status::Succeeded;
    other.finished_at = Some(Utc::now());
    db::finish_operation(&other).await.unwrap();
    let done = deploy(&s, id, &"3".repeat(40)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// A single split-deploy Operation can hold independent capacity reservations on both its build
/// worker node and its web node, and `cdb::free` clears both rows together.
#[laravel::test(app = release_agent)]
async fn one_operation_can_reserve_capacity_on_multiple_nodes(app: Application) {
    let s = state(&app).await;
    nodes(s.bus.agent().unwrap()).await;
    for name in ["worker-1", "web-1"] {
        db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
    }
    let op = crate::operations::record("prod", "instance.deploy", json!({"instance_id": 77}))
        .await
        .unwrap();
    let op_id = op.id.to_string();
    let worker_held = Held {
        ram: 2 * GIB,
        pool: 3 * GIB,
    };
    let web_held = Held {
        ram: 256 << 20,
        pool: GIB,
    };
    let now = Utc::now();

    cdb::reserve(&op_id, "worker-1", 77, worker_held, now)
        .await
        .unwrap();
    cdb::reserve(&op_id, "web-1", 77, web_held, now)
        .await
        .unwrap();

    assert_eq!(
        cdb::of_node(&op_id, "worker-1").await.unwrap(),
        Some(worker_held)
    );
    assert_eq!(cdb::of_node(&op_id, "web-1").await.unwrap(), Some(web_held));
    assert_eq!(
        cdb::others("worker-1", "other-op").await.unwrap(),
        worker_held
    );
    assert_eq!(cdb::others("web-1", "other-op").await.unwrap(), web_held);
    assert_eq!(
        cdb::others("worker-1", &op_id).await.unwrap(),
        Held::default()
    );

    // Updating one node's reservation preserves the other node's row.
    let updated_web = Held {
        ram: 512 << 20,
        pool: 2 * GIB,
    };
    cdb::reserve(&op_id, "web-1", 77, updated_web, now)
        .await
        .unwrap();
    assert_eq!(
        cdb::of_node(&op_id, "worker-1").await.unwrap(),
        Some(worker_held)
    );
    assert_eq!(
        cdb::of_node(&op_id, "web-1").await.unwrap(),
        Some(updated_web)
    );

    // Freeing the Operation releases all per-node reservations.
    cdb::free(&op_id).await.unwrap();
    assert_eq!(cdb::of_node(&op_id, "worker-1").await.unwrap(), None);
    assert_eq!(cdb::of_node(&op_id, "web-1").await.unwrap(), None);
    assert_eq!(
        cdb::others("worker-1", "other-op").await.unwrap(),
        Held::default()
    );
    assert_eq!(
        cdb::others("web-1", "other-op").await.unwrap(),
        Held::default()
    );
}

/// Before its first release a production Instance has no container: Process and Schedule changes are recorded and the
/// first release installs them. Once a release serves, each change goes to the live release.
#[laravel::test(app = release_agent)]
async fn process_and_schedule_changes_reach_the_live_release(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;
    let id = production(false).await;
    let (st, res) = call(
        &s,
        Method::POST,
        "/api/v1/processes",
        Some(
            json!({"target_type": "instance", "target_id": id, "name": "queue",
            "runtime": "systemd", "command": ["/usr/bin/php", "artisan", "queue:work"]}),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["release"], "pending");
    let pid = res["data"]["input"]["process"].as_i64().unwrap();
    assert_eq!(
        pdb::get_process(pid).await.unwrap().unwrap().status,
        "active"
    );
    // Before the first release, process:update only records the new spec without contacting the node.
    let (st, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/processes/{pid}"),
        Some(json!({"command": ["/usr/bin/php", "artisan", "queue:work", "--tries=3"]})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["release"], "pending");
    assert!(agent.runs().is_empty(), "{:?}", agent.runs());
    assert_eq!(
        pdb::get_process(pid).await.unwrap().unwrap().spec["command"],
        json!(["/usr/bin/php", "artisan", "queue:work", "--tries=3"])
    );
    let (st, res) = call(
        &s,
        Method::GET,
        &format!("/api/v1/processes/{pid}/logs"),
        None,
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("process.target_unavailable"))
    );
    let timer = schedule(id, "scheduler");
    sdb::save(&timer).await.unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/schedules/{}/disable", timer.id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert!(agent.runs().is_empty(), "{:?}", agent.runs());
    assert_eq!(
        sdb::get(&timer.id)
            .await
            .unwrap()
            .unwrap()
            .desired_timer_state,
        sdb::desired::DISABLED
    );

    let sha = "1".repeat(40);
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-1-111111111111"),
            address: Some("10.253.0.9"),
            live: Some(&sha),
            old: None,
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/processes/{pid}"),
        Some(json!({"command": ["/usr/bin/php", "artisan", "queue:work", "--tries=5"]})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        pdb::get_process(pid).await.unwrap().unwrap().spec["command"],
        json!(["/usr/bin/php", "artisan", "queue:work", "--tries=5"])
    );
    let (_, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/processes/{pid}/restart"),
        None,
    )
    .await;
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    let (_, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/schedules/{}/enable", timer.id),
        None,
    )
    .await;
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    let (st, _) = call(
        &s,
        Method::GET,
        &format!("/api/v1/processes/{pid}/logs"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let runs = agent.runs();
    for kind in [
        action::PROCESS_CREATE,
        action::PROCESS_RESTART,
        action::SCHEDULE_ENABLE,
    ] {
        let sent = of(&runs, kind);
        assert_eq!(sent.len(), 1, "{kind}");
        assert_eq!(sent[0]["flavor"], "production", "{kind}");
        assert_eq!(sent[0]["instance_id"], id, "{kind}");
    }
    // The logs call reads the live release.
    let logs = of(&runs, orbit_proto::rpc::kind::PROCESS_LOGS);
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["production"], true);
    assert_eq!(logs[0]["instance_id"], id);
    let updated = &of(&runs, action::PROCESS_CREATE)[0];
    assert_eq!(
        updated["command"],
        json!(["/usr/bin/php", "artisan", "queue:work", "--tries=5"])
    );
}

/// A successful process:start, stop or restart on a failed Process restores status to `active`,
/// matching Orbit's `ProcessOperationCompletion`.
#[laravel::test(app = release_agent)]
async fn successful_process_control_clears_failed_status(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;
    let p = pdb::insert_process(
        &pdb::NewProcess {
            node: "prod".into(),
            instance_id: None,
            project_process_id: None,
            name: "worker".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["/bin/true"]})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for (verb, want_desired) in [
        ("start", "running"),
        ("stop", "stopped"),
        ("restart", "running"),
    ] {
        pdb::set_state(p.id, "failed", None, None, Utc::now())
            .await
            .unwrap();
        let (st, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/processes/{}/{verb}", p.id),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{verb}: {res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{verb}: {done}");
        let fresh = pdb::get_process(p.id).await.unwrap().unwrap();
        assert_eq!(fresh.status, "active", "{verb} left failed status");
        assert_eq!(fresh.desired_state, want_desired, "{verb}");
    }
}

/// A clone records the Project schedules that name `production`, ready for the first release.
#[laravel::test(app = release_agent)]
async fn a_clone_records_the_production_schedules(app: Application) {
    let s = state(&app).await;
    nodes(s.bus.agent().unwrap()).await;
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let project = idb::get(candidate).await.unwrap().unwrap().project_id;
    for (name, environments) in [
        ("report", vec!["production"]),
        ("dev-only", vec!["development"]),
    ] {
        sdb::save_project_schedule(
            &sdb::ProjectSchedule {
                id: uuid::Uuid::new_v4().to_string(),
                project_id: project,
                name: name.into(),
                environments: environments.into_iter().map(str::to_owned).collect(),
                target_kind: Default::default(),
                enabled: true,
                concurrency: Default::default(),
                spec: sdb::ProjectScheduleSpec::Command {
                    command: "php artisan report".into(),
                    calendar: "daily".into(),
                    timeout_seconds: 600,
                },
                runs: Default::default(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    }
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{candidate}/clone"),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = res["data"]["input"]["instance_id"].as_i64().unwrap();
    let recorded = sdb::for_instance(id).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].name, "report");
    assert_eq!(recorded[0].status, sdb::status::ACTIVE);
}

/// A release installs a Schedule only while its Project schedule is enabled and names `production`. One without a
/// Project schedule is always there.
#[laravel::test(app = release_agent)]
async fn a_release_leaves_out_schedules_whose_template_left_production(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;
    let id = production(true).await;
    let url = "/api/v1/projects/shop/schedules";
    let template = |name: &str, environments: &[&str]| {
        json!({"name": name, "environments": environments,
            "spec": {"command": "true", "calendar": "daily", "timeout_seconds": 60}})
    };
    for name in ["moved", "stays"] {
        let (status, created) = call(
            &s,
            Method::POST,
            url,
            Some(template(name, &["production", "development"])),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        sdb::save(&Schedule {
            project_schedule_id: Some(created["data"]["id"].as_str().unwrap().into()),
            desired_timer_state: sdb::desired::ENABLED.into(),
            ..schedule(id, name)
        })
        .await
        .unwrap();
    }
    sdb::save(&schedule(id, "own")).await.unwrap();
    let names = |params: &Value| {
        params["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sent| sent["schedule_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let recorded = sdb::for_instance(id).await.unwrap();
    let ids = |wanted: &[&str]| {
        recorded
            .iter()
            .filter(|s| wanted.contains(&s.name.as_str()))
            .map(|s| s.id.clone())
            .collect::<Vec<_>>()
    };
    for (commit, environments, installed) in [
        ("4", &["development"][..], &["own", "stays"][..]),
        ("5", &["production"][..], &["moved", "own", "stays"][..]),
    ] {
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("{url}/moved"),
            Some(template("moved", environments)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let before = agent.runs().len();
        deploy(&s, id, &commit.repeat(40)).await;
        let sent: Vec<_> = agent.runs()[before..]
            .iter()
            .filter(|run| run.params["schedules"].is_array())
            .map(|run| names(&run.params))
            .collect();
        assert!(!sent.is_empty(), "a deploy sends the Schedules");
        for sent in sent {
            assert_eq!(sent, ids(installed), "{environments:?}");
        }
    }
}

/// [`release_agent`] on a node that keeps its Schedules' timers: a release replaces them, and `logs` answers
/// `timer on` or `timer off` and how often the service was started.
fn release_agent_with_timers() -> Application {
    crate::app::testing_with(|state| {
        let units = std::sync::Mutex::new(std::collections::HashMap::<String, (bool, u32)>::new());
        let agent = Agent::new(move |kind, params| {
            let mut units = units.lock().unwrap();
            let unit = |params: &Value| {
                let id = params["schedule_id"].as_str().unwrap().to_owned();
                (id, (params["desired"] == "enabled", 0))
            };
            if let Some(released) = params["schedules"].as_array() {
                *units = released.iter().map(unit).collect();
            }
            if kind == action::SCHEDULE_CREATE {
                units.extend([unit(params)]);
                return Ok(json!({}));
            }
            let Some(id) = params["schedule_id"].as_str() else {
                return answer(kind, params);
            };
            let Some((on, starts)) = units.get_mut(id) else {
                return Err(orbit_proto::ActionError::coded(
                    "schedule.not_found",
                    "no units",
                ));
            };
            match kind {
                action::SCHEDULE_ENABLE => *on = true,
                action::SCHEDULE_DISABLE => *on = false,
                action::SCHEDULE_RUN => *starts += 1,
                _ => {}
            }
            let timer = if *on { "on" } else { "off" };
            Ok(
                json!({"unit": "u", "output": format!("timer {timer}, {starts} runs"), "truncated": false}),
            )
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A run by hand of a Schedule that a release left out never starts its timer again, also when the timer is recorded as
/// enabled and the Project schedule names `production` again. An enable does.
#[laravel::test(app = release_agent_with_timers)]
async fn a_run_after_a_scope_edit_leaves_the_timer_off(app: Application) {
    let s = state(&app).await;
    nodes(&s.bus.agent().unwrap().clone()).await;
    let id = production(true).await;
    let url = "/api/v1/projects/shop/schedules";
    let template = |environment: &str| {
        Some(json!({"name": "report", "environments": [environment],
            "spec": {"command": "true", "calendar": "daily", "timeout_seconds": 60}}))
    };
    let (status, created) = call(&s, Method::POST, url, template("production")).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let copy = Schedule {
        project_schedule_id: Some(created["data"]["id"].as_str().unwrap().into()),
        ..schedule(id, "report")
    };
    sdb::save(&copy).await.unwrap();
    let path = format!("/api/v1/schedules/{}", copy.id);
    let rescope = async |environment: &str| {
        let uri = format!("{url}/report");
        let (status, res) = call(&s, Method::PUT, &uri, template(environment)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    };
    let act = async |verb: &str| {
        let (status, op) = call(&s, Method::POST, &format!("{path}/{verb}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{verb}: {done}");
    };
    let on_node = async || {
        let (_, body) = call(&s, Method::GET, &format!("{path}/logs"), None).await;
        body["data"]["output"]
            .as_str()
            .or(body["error"]["code"].as_str())
            .unwrap()
            .to_owned()
    };
    let recorded = async || {
        let stored = sdb::get(&copy.id).await.unwrap().unwrap();
        stored.desired_timer_state
    };

    deploy(&s, id, &"4".repeat(40)).await;
    assert_eq!(on_node().await, "timer on, 0 runs");
    rescope("development").await;
    deploy(&s, id, &"5".repeat(40)).await;
    assert_eq!(on_node().await, "schedule.not_found");
    rescope("production").await;

    act("run").await;
    assert_eq!(on_node().await, "timer off, 1 runs");
    assert_eq!(recorded().await, sdb::desired::ENABLED);
    act("enable").await;
    assert_eq!(on_node().await, "timer on, 1 runs");
    assert_eq!(recorded().await, sdb::desired::ENABLED);
}

/// `restart_on_deploy` is accepted on Project processes (including production), kept through
/// planning, accepted on `process:create` and `process:update`, omitted from agent `process.create`
/// params, and honored by production `env:sync` (skipping `restart_on_deploy: false`).
#[laravel::test(app = release_agent)]
async fn restart_on_deploy_opt_out_reaches_production_env_sync(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;
    let id = production(true).await;
    let project_id = idb::get(id).await.unwrap().unwrap().project_id;
    let project = db::projects::list_projects(None, None, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == project_id)
        .unwrap();

    // 1. Project process create & update accept restart_on_deploy for production.
    let (st, created_def) = call(
        &s,
        Method::POST,
        &format!("/api/v1/projects/{}/processes", project.slug),
        Some(json!({
            "name": "worker",
            "environments": ["production"],
            "spec": {
                "runtime": "systemd",
                "command": ["/usr/bin/php", "artisan", "queue:work"],
                "restart_on_deploy": false,
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created_def}");
    assert_eq!(created_def["data"]["spec"]["restart_on_deploy"], false);
    let def_id = created_def["data"]["id"].as_str().unwrap();

    let (st, updated_def) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/projects/{}/processes/{def_id}", project.slug),
        Some(json!({
            "name": "worker",
            "environments": ["production"],
            "spec": { "restart_on_deploy": true }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{updated_def}");
    assert_eq!(updated_def["data"]["spec"]["restart_on_deploy"], true);

    let (st, updated_def) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/projects/{}/processes/{def_id}", project.slug),
        Some(json!({
            "name": "worker",
            "environments": ["production"],
            "spec": { "restart_on_deploy": false }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{updated_def}");

    // Planning preserves restart_on_deploy=false on the planned Process spec.
    let defs = db::projects::list_project_processes(project_id, None, 100)
        .await
        .unwrap();
    let planned = crate::operations::processes::plan(
        &defs,
        crate::operations::processes::InstanceRole::Production,
        "/srv/workspace",
    )
    .unwrap();
    assert_eq!(planned.len(), 1);
    assert_eq!(
        planned[0].spec.get("restart_on_deploy"),
        Some(&json!(false))
    );

    // 2. process:create accepts restart_on_deploy=false, stores it, and omits it from agent params.
    let (st, res) = call(
        &s,
        Method::POST,
        "/api/v1/processes",
        Some(json!({
            "target_type": "instance",
            "target_id": id,
            "name": "sticky",
            "runtime": "systemd",
            "command": ["/bin/sleep", "60"],
            "restart_on_deploy": false,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let sticky_id = res["data"]["input"]["process"].as_i64().unwrap();
    let sticky = pdb::get_process(sticky_id).await.unwrap().unwrap();
    assert_eq!(sticky.spec.get("restart_on_deploy"), Some(&json!(false)));

    let create_run = agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == action::PROCESS_CREATE)
        .unwrap();
    assert!(
        create_run.params.get("restart_on_deploy").is_none(),
        "agent CreateInput rejects unknown fields: {:?}",
        create_run.params
    );

    // Second running process without opt-out (defaults to restarting on deploy/sync).
    let (st, res) = call(
        &s,
        Method::POST,
        "/api/v1/processes",
        Some(json!({
            "target_type": "instance",
            "target_id": id,
            "name": "restarts",
            "runtime": "systemd",
            "command": ["/bin/sleep", "60"],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let restarts_id = res["data"]["input"]["process"].as_i64().unwrap();

    // Non-boolean restart_on_deploy is refused with 422.
    let (st, bad) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/processes/{sticky_id}"),
        Some(json!({"restart_on_deploy": "no"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    // 3. env:sync restarts only the Process without restart_on_deploy=false.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/environment/sync"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let sync_run = agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == action::INSTANCE_RELEASE_ENVIRONMENT)
        .unwrap();
    assert_eq!(
        sync_run.params["restart"],
        json!([{"process_id": restarts_id, "name": "restarts"}]),
        "env:sync must skip restart_on_deploy=false: {:?}",
        sync_run.params
    );

    // 4. process:update can toggle restart_on_deploy back to true, then env:sync includes both.
    let (st, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/processes/{sticky_id}"),
        Some(json!({"restart_on_deploy": true})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let sticky = pdb::get_process(sticky_id).await.unwrap().unwrap();
    assert_eq!(sticky.spec.get("restart_on_deploy"), Some(&json!(true)));

    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/environment/sync"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let sync_run = agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == action::INSTANCE_RELEASE_ENVIRONMENT)
        .unwrap();
    assert_eq!(
        sync_run.params["restart"],
        json!([
            {"process_id": sticky_id, "name": "sticky"},
            {"process_id": restarts_id, "name": "restarts"}
        ]),
        "after toggling restart_on_deploy=true, env:sync restarts both: {:?}",
        sync_run.params
    );
}

/// Orbit's `UpdateInstanceEnvironmentAction` stores the key of a production Instance before its first release: the sync
/// contacts no node, and the first release's `.env` holds the key.
#[laravel::test(app = release_agent)]
async fn env_update_before_the_first_release_reaches_that_release(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;
    let id = production(false).await;
    let (st, res) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/instances/{id}/environment/STRIPE_SECRET"),
        Some(json!({"value": "sk-first-release"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "env.sync");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["release"], "pending");
    assert!(agent.runs().is_empty(), "{:?}", agent.runs());
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().environment["STRIPE_SECRET"],
        "sk-first-release"
    );
    // env:sync still has nothing to sync before the first release.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/environment/sync"),
        None,
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("process.target_inactive"))
    );

    let done = deploy(&s, id, &"2".repeat(40)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let release = &of(&agent.runs(), action::INSTANCE_DEPLOY)[0];
    let env = release["environment"].as_str().unwrap();
    assert!(
        env.lines().any(|l| l == "STRIPE_SECRET=sk-first-release"),
        "the first release's .env lacks the key"
    );
}

#[laravel::test(app = release_agent)]
async fn production_deploy_and_rollback_auto_purge_edge_cached_routes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes(&agent).await;

    let now = Utc::now();
    db::insert_node("edge", "10.0.0.8", &[], now).await.unwrap();
    db::set_role("edge", "ingress", "active", now)
        .await
        .unwrap();
    db::record_seal_key("edge", &agent.seal_key("edge"))
        .await
        .unwrap();
    crate::presence::test_seen("edge", "0.1.0", now)
        .await
        .unwrap();

    let id = production(true).await;
    // Also record retained old commit so rollback can run.
    let old_sha = "0".repeat(40);
    let live_sha = "1".repeat(40);
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-1-111111111111"),
            address: Some("10.253.0.9"),
            live: Some(&live_sha),
            old: Some(&old_sha),
            artifact: None,
        },
        now,
    )
    .await
    .unwrap();

    // Two active edge-cached public routes fronting `https://shop.orbit`: one auto-purges on deploy, one opts out.
    let tok = db::encrypt("0123456789abcdef0123456789abcdef".to_owned())
        .await
        .unwrap();
    for (domain, purge_on_deploy) in [("auto.example", true), ("manual.example", false)] {
        let rid = db::routes::insert(
            &db::routes::NewRoute {
                domain: domain.into(),
                publication: "public".into(),
                node: "edge".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("https://shop.orbit".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_edge_cache(rid, purge_on_deploy, &tok)
            .await
            .unwrap();
        db::routes::set_status(rid, "active", now).await.unwrap();
    }

    // Deploy: only `auto.example` is soft-purged.
    let done = deploy(&s, id, &"2".repeat(40)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let deploy_purges = of(&agent.runs(), action::ROUTE_CACHE_PURGE);
    assert_eq!(
        deploy_purges,
        vec![json!({"domain": "auto.example", "soft": true})]
    );

    // Seed old commit again so rollback runs (release_agent readback set old = null).
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-1-222222222222"),
            address: Some("10.253.0.9"),
            live: Some(&"2".repeat(40)),
            old: Some(&live_sha),
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();

    // Rollback: BOTH `auto.example` and `manual.example` are soft-purged.
    let before_rollback = agent.runs().len();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let rollback_purges = of(&agent.runs()[before_rollback..], action::ROUTE_CACHE_PURGE);
    assert_eq!(
        rollback_purges,
        vec![
            json!({"domain": "auto.example", "soft": true}),
            json!({"domain": "manual.example", "soft": true}),
        ]
    );
}
