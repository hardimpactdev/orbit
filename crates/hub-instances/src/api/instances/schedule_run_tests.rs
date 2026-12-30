//! `instance:create` with `restricted: true`, alone and for the queued run of a workflow.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use orbit_hub_core::testing::HubRequests as _;
use orbit_proto::action;
use serde_json::{Value, json};

use super::tests::instance_on;
use crate::{
    api::tests::{TestState, call, finished, online_node, operation_count, state},
    bus::{Bus, fake::Agent},
    db::{
        self,
        instances::{self as idb, status},
        schedules::{
            self as sdb, ProjectSchedule, ProjectScheduleRun, ProjectScheduleSpec, RunTrigger,
            TargetKind, WorkflowRun, workflow::Phase,
        },
    },
};

const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
const INSTANCES: &str = "/api/v1/instances";

fn hub() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| {
            Ok(match kind {
                action::INSTANCE_CREATE => {
                    let id = params["instance_id"].as_i64().unwrap();
                    json!({
                        "container": format!("instance-{id}"), "address": "10.253.0.41",
                        "branch": params["branch"], "commit": COMMIT,
                        "conn": {"environment_id": format!("env-{id}")}, "started": [], "phases": {},
                    })
                }
                _ => json!({}),
            })
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// The Linux node `dev`, online, with the seeded default of Project `shop`. Answers the Project's id.
async fn shop(s: &TestState) -> i64 {
    online_node(s.bus.agent().unwrap(), "dev", &["app-dev"]).await;
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    let default = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(default, "seed-a", COMMIT, Utc::now())
        .await
        .unwrap();
    idb::get(default).await.unwrap().unwrap().project_id
}

/// A run of a new workflow Project schedule of `project`, queued since `age` ago with 1800 seconds to wait.
async fn queued(project: i64, name: &str, age: TimeDelta) -> String {
    let now = Utc::now() - age;
    sdb::save_project_schedule(
        &ProjectSchedule {
            id: name.into(),
            project_id: project,
            name: name.into(),
            environments: Vec::new(),
            target_kind: TargetKind::Workflow,
            enabled: true,
            concurrency: Default::default(),
            spec: ProjectScheduleSpec::Workflow {
                workflow: "upgrade".into(),
                calendar: "daily".into(),
                timeout_seconds: 1800,
                inputs: None,
                publish_branch: None,
            },
            runs: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let run = ProjectScheduleRun {
        id: id.clone(),
        project_schedule_id: name.into(),
        trigger: RunTrigger::Manual,
        scheduled_for: None,
        idempotency_key: None,
        status: "queued".into(),
        summary: None,
        error: None,
        error_code: None,
        schedule_id: None,
        operation_id: None,
        task_id: None,
        workflow_run_id: None,
        created_at: now,
        started_at: None,
        finished_at: None,
        workflow: Some(WorkflowRun::queued(now + TimeDelta::seconds(1800), None)),
    };
    assert!(sdb::insert_project_schedule_run(&run).await.unwrap());
    id
}

async fn run(id: &str) -> (ProjectScheduleRun, WorkflowRun) {
    let run = sdb::get_project_schedule_run(id).await.unwrap().unwrap();
    let workflow = run.workflow.clone().unwrap();
    (run, workflow)
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, INSTANCES, Some(body)).await
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

#[laravel::test(app = hub)]
async fn a_restricted_create_is_a_disposable_copy_the_hub_places(app: Application) {
    let s = state(&app).await;
    shop(&s).await;
    let (status, op) = create(
        &s,
        json!({"project": "shop", "name": "probe", "restricted": true}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["input"]["instance_id"].as_i64().unwrap();
    let i = idb::get(id).await.unwrap().unwrap();
    assert_eq!((i.name.as_str(), i.node.as_str()), ("probe", "dev"));
    assert_eq!(i.branch.as_deref(), Some("probe"));
    assert!(idb::restricted_guest(id).await.unwrap());
    let restricted = id;

    // `restricted: false` is an ordinary create.
    let (status, op) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature", "restricted": false}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    let id = op["data"]["input"]["instance_id"].as_i64().unwrap();
    assert!(!idb::restricted_guest(id).await.unwrap());
    finished(&s, op["data"]["id"].as_str().unwrap()).await;

    // Both are feature Instances that sleep when idle. Only the unrestricted one gets a GitHub App token.
    for (id, repository) in [(id, Some("github.com/a/shop")), (restricted, None)] {
        let (_, shown) = call(&s, Method::GET, &format!("{INSTANCES}/{id}"), None).await;
        assert_eq!(shown["data"]["is_task"], false, "{shown}");
        assert_eq!(shown["data"]["purpose"], "feature", "{shown}");
        assert!(idb::allows_idle_sleep(id, "dev").await.unwrap());
        let found = db::github::instance_repository("dev", id).await.unwrap();
        assert_eq!(found.as_deref(), repository);
    }
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 0);
    let before = operation_count().await;

    let run = uuid::Uuid::new_v4().to_string();
    for (body, field) in [
        (json!({"name": "default"}), "name"),
        // The Project's default branch names its default.
        (json!({"name": "main"}), "name"),
        (json!({"name": "production"}), "name"),
        (json!({"name": "sched-mine"}), "name"),
        (json!({"name": "Bad"}), "name"),
        (json!({}), "name"),
        (json!({"name": "x", "node": "dev"}), "node"),
        (json!({"name": "x", "branch": "other"}), "branch"),
        (json!({"name": "x", "stage": "default"}), "stage"),
        (json!({"name": "x", "domain": "x.example.com"}), "domain"),
        (json!({"name": "x", "databases": ["main"]}), "databases"),
        (json!({"name": "x", "restricted": "yes"}), "restricted"),
        (json!({"name": "x", "schedule_run_id": run}), "name"),
        (json!({"schedule_run_id": SECRET}), "schedule_run_id"),
        (json!({"schedule_run_id": 7}), "schedule_run_id"),
        (
            json!({"schedule_run_id": run, "restricted": false}),
            "schedule_run_id",
        ),
        (json!({"schedule_run_id": run}), "schedule_run_id"),
    ] {
        let mut sent = json!({"project": "shop", "restricted": true});
        for (key, value) in body.as_object().unwrap() {
            sent[key] = value.clone();
        }
        let (status, answer) = create(&s, sent).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
        assert!(
            answer["error"]["details"][field].is_array(),
            "{body}: {answer}"
        );
        assert!(!answer.to_string().contains(SECRET), "{answer}");
    }
    assert_eq!(operation_count().await, before);
}

/// An unrestricted or a production Instance under the name stays what it is.
#[laravel::test(app = hub)]
async fn a_restricted_create_never_takes_over_another_instance(app: Application) {
    let s = state(&app).await;
    let project = shop(&s).await;
    let (status, op) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "taken"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    finished(&s, op["data"]["id"].as_str().unwrap()).await;
    let taken = idb::by_name(project, "taken").await.unwrap().unwrap();
    // The run resolves no task here, so only the refusal of the clone itself can answer.
    let clone = orbit_extension::RestrictedClone {
        project,
        name: "taken".into(),
        files: Vec::new(),
        runner: None,
        preview: false,
        elsewhere: None,
    };
    let refused = super::clone_restricted(&s, idb::RestrictedGuestOwner::Caller, clone)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "instance.placement_conflict");
    assert_eq!(idb::get(taken.id).await.unwrap().unwrap(), taken);
}

#[laravel::test(app = hub)]
async fn a_restricted_create_needs_access_to_the_hub(app: Application) {
    let s = state(&app).await;
    let project = shop(&s).await;
    let id = queued(project, "nightly", TimeDelta::zero()).await;
    let peer = std::net::Ipv4Addr::new(10, 44, 0, 78);
    db::access::insert_operator_node("laptop", &peer.to_string(), "ios", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", "dev", Utc::now())
        .await
        .unwrap();
    // This app has no admission of its own, so the create itself refuses.
    for body in [
        json!({"project": "shop", "name": "probe", "restricted": true}),
        json!({"project": "shop", "restricted": true, "schedule_run_id": id}),
    ] {
        let reply = app
            .request(Method::POST, INSTANCES)
            .with_ip(peer)
            .json(body)
            .await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
        assert!(reply.text().contains("node_access.required"));
    }
    assert_eq!(run(&id).await.1.lifecycle_phase, Phase::Queued);
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = hub)]
async fn a_queued_run_is_claimed_once_with_an_instance_of_its_own(app: Application) {
    let s = state(&app).await;
    let project = shop(&s).await;
    let id = queued(project, "nightly", TimeDelta::zero()).await;
    let body = json!({"project": "shop", "restricted": true, "schedule_run_id": id});

    // The Instance's create has not ended, and the run names it already.
    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::INSTANCE_CREATE);
    let before = Utc::now();
    let (one, two) = tokio::join!(create(&s, body.clone()), create(&s, body.clone()));
    let (won, lost) = if one.0 == StatusCode::ACCEPTED {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(won.0, StatusCode::ACCEPTED, "{}", won.1);
    assert_eq!(lost.0, StatusCode::CONFLICT, "{}", lost.1);
    assert_eq!(code(&lost.1), "workflow.run_claimed");
    let (claimed, workflow) = run(&id).await;
    assert_eq!(claimed.status, "running");
    assert_eq!(workflow.lifecycle_phase, Phase::Running);
    let limit = workflow.timeout_at.unwrap() - claimed.started_at.unwrap();
    assert_eq!(limit, TimeDelta::seconds(1800));
    assert!(claimed.started_at.unwrap() >= before);
    let instance = workflow.instance_id.unwrap();
    assert_eq!(won.1["data"]["input"]["instance_id"], instance);
    let i = idb::get(instance).await.unwrap().unwrap();
    assert!(i.name.starts_with(&format!("sched-{id}-")), "{}", i.name);
    assert!(i.name.len() <= 63);
    assert_eq!(Some(&i.name), workflow.instance_name.as_ref());
    assert_eq!(i.branch.as_ref(), Some(&i.name));
    assert!(idb::restricted_guest(instance).await.unwrap());
    // It is a task Instance, and takes a slot.
    let (_, shown) = call(&s, Method::GET, &format!("{INSTANCES}/{instance}"), None).await;
    assert_eq!(shown["data"]["is_task"], true, "{shown}");
    assert_eq!(shown["data"]["purpose"], "task", "{shown}");
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 1);
    // Nothing of a workflow goes into it.
    assert_eq!(won.1["data"]["input"]["agent_home_files"], json!([]));

    agent.wait_for_held_receipt().await;
    s.bus.release_held();
    finished(&s, won.1["data"]["id"].as_str().unwrap()).await;
    let (_, workflow) = run(&id).await;
    assert_eq!(workflow.base_commit.as_deref(), Some(COMMIT));
    let (status, again) = create(&s, body).await;
    assert_eq!(
        (status, code(&again)),
        (StatusCode::CONFLICT, "workflow.run_claimed")
    );
    let kinds: Vec<String> = db::sql("SELECT kind FROM operations ORDER BY rowid")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect();
    // The create installs the copy's Schedules itself.
    assert_eq!(
        kinds,
        ["instance.create", "schedule.install_instance_definitions"]
    );
}

#[laravel::test(app = hub)]
async fn a_run_that_is_not_the_projects_or_no_longer_waits_is_not_claimed(app: Application) {
    let s = state(&app).await;
    let project = shop(&s).await;
    let other = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
    let other = idb::get(other).await.unwrap().unwrap().project_id;
    let foreign = queued(other, "foreign", TimeDelta::zero()).await;
    let expired = queued(project, "expired", TimeDelta::seconds(1801)).await;
    let own = queued(project, "own", TimeDelta::zero()).await;
    let ask = |id: &str| json!({"project": "shop", "restricted": true, "schedule_run_id": id});

    let (status, answer) = create(&s, ask(&foreign)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert!(answer["error"]["details"]["schedule_run_id"].is_array());
    let (status, answer) = create(&s, ask(&expired)).await;
    assert_eq!(
        (status, code(&answer)),
        (StatusCode::CONFLICT, "workflow.queue_timeout")
    );

    db::sql("UPDATE projects SET source_access = 'gh_cli' WHERE id = ?1")
        .unwrap()
        .bind(project)
        .update()
        .await
        .unwrap();
    let (status, answer) = create(&s, ask(&own)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(code(&answer), "tasks.github_app_required");
    db::sql("UPDATE projects SET source_access = 'github_app'")
        .unwrap()
        .update()
        .await
        .unwrap();

    // Its branch has become the default, which the Project names or its default Instance follows.
    for (named, branch) in [(Some("release"), "release"), (None, "main")] {
        db::sql("UPDATE projects SET default_branch = ?2 WHERE id = ?1")
            .unwrap()
            .bind(project)
            .bind(named)
            .update()
            .await
            .unwrap();
        db::sql("UPDATE project_schedule_runs SET publish_branch = ?2 WHERE id = ?1")
            .unwrap()
            .bind(&own)
            .bind(branch)
            .update()
            .await
            .unwrap();
        let (status, answer) = create(&s, ask(&own)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(code(&answer), "workflow.publish_branch_default");
    }
    db::sql("UPDATE project_schedule_runs SET publish_branch = 'orbit/upgrade' WHERE id = ?1")
        .unwrap()
        .bind(&own)
        .update()
        .await
        .unwrap();

    // The fleet cannot place it now: the run waits on, and a later request gets it.
    db::set_role("dev", "app-dev", "failed", Utc::now())
        .await
        .unwrap();
    let (status, answer) = create(&s, ask(&own)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(code(&answer), "instance.no_eligible_task_node");
    for id in [&foreign, &expired, &own] {
        assert_eq!(run(id).await.1.lifecycle_phase, Phase::Queued);
    }
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    // Its node is full: the run waits for a slot. A caller's restricted Instance starts there and takes none.
    let mut settings = db::get_node("dev").await.unwrap().unwrap().settings;
    settings.task_instances = Some(true);
    settings.task_slots = Some(1);
    db::node_settings::set_settings("dev", &settings)
        .await
        .unwrap();
    let holder = instance_on("dev", "news", "laravel-app", status::ACTIVE).await;
    db::sql("UPDATE instances SET name = 'task-holder' WHERE id = ?1")
        .unwrap()
        .bind(holder)
        .statement()
        .await
        .unwrap();
    idb::restrict_guest(holder, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    let probe = json!({"project": "shop", "name": "probe", "restricted": true});
    let (status, answer) = create(&s, probe).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&s, answer["data"]["id"].as_str().unwrap()).await;
    let (status, answer) = create(&s, ask(&own)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(code(&answer), "instance.task_capacity_reached");
    assert_eq!(run(&own).await.1.lifecycle_phase, Phase::Queued);
    idb::set_power(holder, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, answer) = create(&s, ask(&own)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&s, answer["data"]["id"].as_str().unwrap()).await;
}
