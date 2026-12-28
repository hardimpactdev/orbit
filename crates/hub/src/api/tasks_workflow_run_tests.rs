//! The runs of workflow Project schedules from the claim to the end: completion, deadlines, and what a Hub that stopped
//! in between left.

use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use orbit_proto::{
    ActionError, action,
    rpc::{Call as _, CancelOrder, CancelOrderReply},
};
use serde_json::{Value, json};

use super::linux_placement::{add_active_task_copy, add_default, add_linux_node, linux_answer};
use super::{code, ready, todo_task};
use crate::api::instances::schedule_runs::{clean_now, tick};
use crate::api::tests::{HubRequests as _, TestState, call, finished};
use crate::bus::{Bus, fake::Agent};
use crate::db::{
    self,
    instances::{self as idb, Instance},
    schedules::{
        self as sdb, ProjectScheduleRun, WorkflowRun,
        workflow::{self as wdb, Phase},
    },
};

pub(super) const SCHEDULES: &str = "/api/v1/projects/shop/schedules";
pub(super) const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
pub(super) const NODE: &str = "beast";

/// A healthy node. It refuses its first `instance.destroy` when `destroy_fails`, and answers a cancel with the next of
/// `cancels`, then fences the order.
fn agent(destroy_fails: bool, cancels: &[CancelOrderReply]) -> Arc<Agent> {
    let destroy_fails = AtomicBool::new(destroy_fails);
    let cancels = Mutex::new(VecDeque::from_iter(cancels.iter().copied()));
    Agent::new(move |kind, params| match kind {
        CancelOrder::KIND => {
            let next = cancels.lock().unwrap().pop_front();
            Ok(json!(next.unwrap_or(CancelOrderReply::Fenced)))
        }
        action::INSTANCE_DESTROY if destroy_fails.swap(false, Ordering::SeqCst) => Err(
            ActionError::coded("instance.destroy_failed", "simulated destroy failure"),
        ),
        _ => Ok(linux_answer(kind, params)),
    })
}

fn hub() -> Application {
    crate::app::testing_with(|state| {
        let bus = Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = Arc::new(bus.with_agent(agent(false, &[])));
    })
}

fn hub_with_a_stubborn_node() -> Application {
    crate::app::testing_with(|state| {
        let bus = Bus::new(state.nats.clone(), &state.subject_prefix);
        let cancels = [CancelOrderReply::Signaled, CancelOrderReply::Finished];
        state.bus = Arc::new(bus.with_agent(agent(true, &cancels)));
    })
}

/// Project `shop` with its default on the online node [`NODE`]. Answers the ids of both.
pub(super) async fn fleet(app: &Application) -> (TestState, i64, i64) {
    let (s, project) = ready(app).await;
    add_linux_node(&s, NODE, "10.44.0.5", None, true).await;
    let default = add_default(project, NODE).await;
    (s, project, default)
}

pub(super) async fn post(s: &TestState, path: &str, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, path, Some(body)).await
}

/// One run of workflow Project schedule `name` by hand.
pub(super) async fn run_now(s: &TestState, name: &str) -> Value {
    let (status, reply) = post(s, &format!("{SCHEDULES}/{name}/run"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply["data"]["runs"][0].clone()
}

/// A new workflow Project schedule `name` with one queued run. Answers the run's id.
async fn queued(s: &TestState, name: &str) -> String {
    let body = json!({"name": name, "target_kind": "workflow", "spec": {
        "calendar": "daily", "workflow": "upgrade", "timeout_seconds": 1800,
    }});
    let (status, reply) = post(s, SCHEDULES, body).await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let run = run_now(s, name).await;
    assert_eq!(run["status"], "queued", "{run}");
    run["id"].as_str().unwrap().to_owned()
}

/// Claims run `id` and waits for its Instance.
pub(super) async fn claimed(s: &TestState, id: &str) -> Instance {
    let body = json!({"project": "shop", "restricted": true, "schedule_run_id": id});
    let (status, reply) = post(s, "/api/v1/instances", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let instance = run(id).await.1.instance_id.unwrap();
    idb::get(instance).await.unwrap().unwrap()
}

pub(super) async fn complete(s: &TestState, id: &str, body: Value) -> (StatusCode, Value) {
    post(s, &format!("/api/v1/schedule-runs/{id}/complete"), body).await
}

pub(super) async fn run(id: &str) -> (ProjectScheduleRun, WorkflowRun) {
    let run = sdb::get_project_schedule_run(id).await.unwrap().unwrap();
    let workflow = run.workflow.clone().unwrap();
    (run, workflow)
}

/// Run `id` once its cleanup has ended it.
pub(super) async fn ended(id: &str) -> ProjectScheduleRun {
    for _ in 0..1000 {
        let (run, workflow) = run(id).await;
        if workflow.lifecycle_phase == Phase::Terminal {
            assert!(run.finished_at.is_some());
            return run;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("run {id} did not end: {:?}", run(id).await);
}

pub(super) fn outcome(run: &ProjectScheduleRun) -> (&str, Option<&str>) {
    (run.status.as_str(), run.error_code.as_deref())
}

pub(super) async fn exists(instance: i64) -> bool {
    idb::get(instance).await.unwrap().is_some()
}

pub(super) async fn sql(statement: &'static str, id: &str) {
    db::sql(statement)
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
}

/// The kinds of the orders and calls about Instance work that reached the node.
pub(super) fn sent(s: &TestState, kinds: &[&str]) -> Vec<String> {
    let runs = s.bus.agent().unwrap().runs().into_iter();
    runs.map(|run| run.kind)
        .filter(|kind| kinds.contains(&kind.as_str()))
        .collect()
}

#[laravel::test(app = hub)]
async fn a_completed_run_ends_once_its_instance_is_gone(app: Application) {
    let (s, ..) = fleet(&app).await;
    for (word, end) in [
        ("noop", ("succeeded", None)),
        ("ineligible", ("succeeded", None)),
        (
            "upgrade_failed",
            ("failed", Some("workflow.upgrade_failed")),
        ),
        ("cancelled", ("failed", Some("workflow.cancelled"))),
    ] {
        let name = word.replace('_', "-");
        let id = queued(&s, &name).await;
        let instance = claimed(&s, &id).await;
        let agent = s.bus.agent().unwrap().clone();
        agent.hold_kind(action::INSTANCE_DESTROY);
        let text = format!("token={SECRET} {}", "word ".repeat(200));
        let body = json!({"outcome": word, "summary": text});
        let (status, reply) = complete(&s, &id, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["lifecycle_phase"], "cleaning_up");
        assert_eq!(reply["data"]["outcome"], word);

        // The node has not confirmed the destroy, so the run is open and holds up the next one.
        agent.wait_for_held_receipt().await;
        assert_eq!(run(&id).await.0.status, "running");
        assert!(exists(instance.id).await);
        let next = run_now(&s, &name).await;
        assert_eq!(next["error_code"], "schedule.run_active", "{next}");
        let path = format!("{SCHEDULES}/{name}");
        let (status, refused) = call(&s, Method::DELETE, &path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(code(&refused), "schedule.run_active");

        s.bus.release_held();
        agent.hold(false);
        let done = ended(&id).await;
        assert_eq!(outcome(&done), end, "{word}");
        assert!(!exists(instance.id).await);
        let summary = done.summary.clone().unwrap();
        assert!(!summary.contains(SECRET), "{summary}");
        assert!(summary.contains("word") && summary.chars().count() <= 500);

        // The same word answers the run as it is; another cannot change it.
        let (status, again) = complete(&s, &id, body).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["data"]["lifecycle_phase"], "terminal");
        let other = if word == "noop" { "cancelled" } else { "noop" };
        let (status, refused) = complete(&s, &id, json!({"outcome": other})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(code(&refused), "workflow.run_ended");
        assert_eq!(run(&id).await.0, done);
        assert_eq!(run_now(&s, &name).await["status"], "queued");
    }
}

#[laravel::test(app = hub)]
async fn a_run_nobody_claimed_ends_at_once(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    for body in [
        json!({}),
        json!({"outcome": SECRET}),
        json!({"outcome": "noop", "error": SECRET}),
        json!({"outcome": "cancelled", "summary": SECRET.repeat(200)}),
        json!({"outcome": "cancelled", "error": [SECRET]}),
    ] {
        let (status, reply) = complete(&s, &id, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(code(&reply), "validation.failed");
        assert!(!reply.to_string().contains(SECRET), "{reply}");
    }
    let (status, _) = complete(&s, "none", json!({"outcome": "noop"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Of two requests at once one decides.
    let (one, two) = tokio::join!(
        complete(&s, &id, json!({"outcome": "noop"})),
        complete(&s, &id, json!({"outcome": "cancelled"}))
    );
    let mut answers = [one.0, two.0];
    answers.sort_unstable();
    assert_eq!(answers, [StatusCode::OK, StatusCode::CONFLICT]);
    let (_, workflow) = run(&id).await;
    assert_eq!(workflow.lifecycle_phase, Phase::Terminal);
    assert_eq!(crate::api::tests::operation_count().await, 0);

    // Only the run of a workflow is completed.
    sql(
        "UPDATE project_schedule_runs SET lifecycle_phase = NULL WHERE id = ?1",
        &id,
    )
    .await;
    let (status, reply) = complete(&s, &id, json!({"outcome": "noop"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(code(&reply), "workflow.run_required");
}

/// A grant to a node is not enough to claim a run or to end one.
#[laravel::test(app = hub)]
async fn a_run_needs_access_to_the_hub(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let peer = std::net::Ipv4Addr::new(10, 44, 0, 78);
    db::access::insert_operator_node("laptop", &peer.to_string(), "ios", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", NODE, Utc::now())
        .await
        .unwrap();
    let claim = json!({"project": "shop", "restricted": true, "schedule_run_id": id});
    for (path, body) in [
        ("/api/v1/instances".to_owned(), claim),
        (
            format!("/api/v1/schedule-runs/{id}/complete"),
            json!({"outcome": "noop"}),
        ),
    ] {
        let reply = app
            .request(Method::POST, &path)
            .with_ip(peer)
            .json(body)
            .await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(reply.text().contains("node_access.required"), "{path}");
    }
    assert_eq!(run(&id).await.0.status, "queued");
}

/// A publication or a repair owns the Instance: no request and no deadline takes it away.
#[laravel::test(app = hub)]
async fn a_run_that_something_else_owns_keeps_its_instance(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let instance = claimed(&s, &id).await;
    let late = Utc::now() + TimeDelta::hours(1);
    for owner in [
        "UPDATE project_schedule_runs SET lifecycle_phase = 'publishing' WHERE id = ?1",
        "UPDATE project_schedule_runs SET lifecycle_phase = 'handed_off' WHERE id = ?1",
        "UPDATE project_schedule_runs SET lifecycle_phase = 'running', task_id = 7 WHERE id = ?1",
    ] {
        sql(owner, &id).await;
        let before = run(&id).await;
        let (status, reply) = complete(&s, &id, json!({"outcome": "cancelled"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{owner}: {reply}");
        assert_eq!(code(&reply), "workflow.run_owned");
        tick(&s, late).await;
        assert_eq!(run(&id).await, before, "{owner}");
    }
    assert!(exists(instance.id).await);
    assert_eq!(sent(&s, &[action::INSTANCE_DESTROY]), [""; 0]);
}

#[laravel::test(app = hub)]
async fn an_unclaimed_run_expires_and_holds_nothing_up(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let expires = run(&id).await.1.queue_expires_at.unwrap();
    tick(&s, expires - TimeDelta::seconds(1)).await;
    assert_eq!(run(&id).await.0.status, "queued");
    assert_eq!(run_now(&s, "nightly").await["status"], "skipped");

    tick(&s, expires).await;
    let expired = ended(&id).await;
    assert_eq!(
        outcome(&expired),
        ("failed", Some("workflow.queue_timeout"))
    );
    let (_, shown) = call(&s, Method::GET, &format!("{SCHEDULES}/nightly"), None).await;
    assert_eq!(shown["data"]["last_run_status"], "failed");
    assert_eq!(run_now(&s, "nightly").await["status"], "queued");
    let body = json!({"project": "shop", "restricted": true, "schedule_run_id": id});
    let (status, reply) = post(&s, "/api/v1/instances", body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(code(&reply), "workflow.queue_timeout");
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

/// A completion that comes after the deadline and before the next look at the runs is too late, whatever it says.
#[laravel::test(app = hub)]
async fn a_late_completion_never_replaces_the_timeout(app: Application) {
    let (s, ..) = fleet(&app).await;
    let past = db::ts(Utc::now() - TimeDelta::seconds(5));
    let pass = async |statement: &'static str, id: &str| {
        let query = db::sql(statement).unwrap().bind(id).bind(&past);
        assert_eq!(query.update().await.unwrap(), 1);
    };
    const QUEUE: &str = "UPDATE project_schedule_runs SET queue_expires_at = ?2 WHERE id = ?1";
    const TIMEOUT: &str = "UPDATE project_schedule_runs SET timeout_at = ?2 WHERE id = ?1";
    let late = async |id: &str| {
        for word in ["noop", "ineligible", "cancelled"] {
            let (status, reply) = complete(&s, id, json!({"outcome": word})).await;
            assert_eq!(status, StatusCode::CONFLICT, "{word}: {reply}");
            assert_eq!(code(&reply), "workflow.run_ended", "{word}");
        }
        assert_eq!(run(id).await.1.outcome, None);
    };

    let id = queued(&s, "unclaimed").await;
    pass(QUEUE, &id).await;
    // The update itself holds the deadline too.
    let why = wdb::Cleanup::Completed {
        outcome: wdb::Outcome::Noop,
        summary: None,
        error: None,
    };
    assert!(!wdb::begin_cleanup(&id, why, Utc::now()).await.unwrap());
    late(&id).await;
    assert_eq!(
        outcome(&run(&id).await.0),
        ("failed", Some("workflow.queue_timeout"))
    );
    assert_eq!(run_now(&s, "unclaimed").await["status"], "queued");

    let id = queued(&s, "claimed").await;
    let instance = claimed(&s, &id).await;
    pass(TIMEOUT, &id).await;
    assert!(!wdb::begin_cleanup(&id, why, Utc::now()).await.unwrap());
    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::INSTANCE_DESTROY);
    late(&id).await;
    agent.wait_for_held_receipt().await;
    let (open, workflow) = run(&id).await;
    assert_eq!(open.status, "running");
    assert_eq!(workflow.lifecycle_phase, Phase::CleaningUp);
    assert_eq!(run_now(&s, "claimed").await["status"], "skipped");
    s.bus.release_held();
    agent.hold(false);
    assert_eq!(
        outcome(&ended(&id).await),
        ("failed", Some("workflow.timeout"))
    );
    assert!(!exists(instance.id).await);

    // What was accepted in time stays, and is answered again after the deadline.
    let id = queued(&s, "in-time").await;
    claimed(&s, &id).await;
    let body = json!({"outcome": "noop"});
    let (status, reply) = complete(&s, &id, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pass(TIMEOUT, &id).await;
    let (status, reply) = complete(&s, &id, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(outcome(&ended(&id).await), ("succeeded", None));
    let (status, reply) = complete(&s, &id, body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

/// Claims run `id` as a Hub that stopped right after the claim leaves it.
async fn interrupted(id: &str, name: &str, at: DateTime<Utc>) {
    let timeout = at + TimeDelta::hours(1);
    assert!(wdb::claim(id, name, at, timeout).await.unwrap());
}

#[laravel::test(app = hub)]
async fn a_half_made_instance_is_found_by_its_reserved_name(app: Application) {
    let (s, project, default) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    interrupted(&id, "sched-half", Utc::now()).await;
    let half = add_active_task_copy(project, default, NODE, "sched-half").await;

    // While the create goes on it holds the run, and nothing judges that the Instance is missing.
    let key = crate::locks::Key::new(crate::locks::ResourceKind::ScheduleRun, id.as_str());
    let lock = s.locks.try_claim([key]).unwrap();
    tick(&s, Utc::now()).await;
    assert_eq!(run(&id).await.1.lifecycle_phase, Phase::Running);
    drop(lock);

    tick(&s, Utc::now()).await;
    let done = ended(&id).await;
    assert_eq!(outcome(&done), ("failed", Some("workflow.interrupted")));
    assert!(!exists(half).await);
    assert!(exists(default).await);

    // Nothing was made: the run just ends.
    let id = queued(&s, "early").await;
    interrupted(&id, "sched-none", Utc::now()).await;
    tick(&s, Utc::now()).await;
    let done = ended(&id).await;
    assert_eq!(outcome(&done), ("failed", Some("workflow.interrupted")));
}

/// An Instance that only has the name of a run's Instance is never destroyed.
#[laravel::test(app = hub)]
async fn an_instance_that_is_not_certainly_the_runs_stays(app: Application) {
    let (s, project, default) = fleet(&app).await;
    let mut kept = Vec::new();
    for case in ["older", "unrestricted", "task", "reserved", "other-run"] {
        let id = queued(&s, case).await;
        let name = format!("sched-{case}");
        let now = Utc::now();
        let instance = if case == "older" {
            let instance = add_active_task_copy(project, default, NODE, &name).await;
            interrupted(&id, &name, Utc::now()).await;
            instance
        } else {
            interrupted(&id, &name, now).await;
            add_active_task_copy(project, default, NODE, &name).await
        };
        let bind = |statement: &'static str| db::sql(statement).unwrap().bind(instance);
        match case {
            "unrestricted" => {
                bind("DELETE FROM instance_restricted_guests WHERE instance_id = ?1")
                    .statement()
                    .await
                    .unwrap();
            }
            "task" | "reserved" => {
                let task = todo_task(&s, project).await;
                // A task names it by its id, or by the name alone while its start goes on.
                let (bound, name) = match case {
                    "task" => (Some(instance), "task-1"),
                    _ => (None, name.as_str()),
                };
                db::sql(
                    "INSERT INTO task_instances (instance_id, task_id, name) VALUES (?1, ?2, ?3)",
                )
                .unwrap()
                .bind(bound)
                .bind(task.as_i64().unwrap())
                .bind(name)
                .statement()
                .await
                .unwrap();
            }
            "other-run" => {
                let other = queued(&s, "names-it").await;
                bind("UPDATE project_schedule_runs SET instance_id = ?1, lifecycle_phase = 'handed_off' WHERE id = ?2")
                    .bind(&other)
                    .statement()
                    .await
                    .unwrap();
            }
            _ => {}
        }
        kept.push((case, id, instance));
    }
    tick(&s, Utc::now()).await;
    for (case, id, instance) in kept {
        let done = ended(&id).await;
        assert_eq!(
            outcome(&done),
            ("failed", Some("workflow.interrupted")),
            "{case}"
        );
        assert_eq!(done.workflow.unwrap().instance_id, None, "{case}");
        assert!(exists(instance).await, "{case}");
    }
    assert_eq!(sent(&s, &[action::INSTANCE_DESTROY]), [""; 0]);
}

/// A clone refused after the claim ends the run, and leaves alone what is in its way.
#[laravel::test(app = hub)]
async fn a_refused_clone_ends_its_run(app: Application) {
    let (s, project, default) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let foreign = add_active_task_copy(project, default, NODE, "sched-collision").await;
    interrupted(&id, "sched-collision", Utc::now()).await;
    let why = wdb::Cleanup::Refused {
        code: "instance.placement_conflict",
        error: &format!("no: token={SECRET}"),
    };
    assert!(wdb::begin_cleanup(&id, why, Utc::now()).await.unwrap());
    clean_now(&s, &id).await.unwrap();
    let done = ended(&id).await;
    assert_eq!(
        outcome(&done),
        ("failed", Some("instance.placement_conflict"))
    );
    assert!(!done.error.unwrap().contains(SECRET));
    assert!(exists(foreign).await);
    assert_eq!(run_now(&s, "nightly").await["status"], "queued");
}

#[laravel::test(app = hub)]
async fn a_run_past_its_deadline_loses_its_command_and_its_instance(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let instance = claimed(&s, &id).await;
    let deadline = run(&id).await.1.timeout_at.unwrap();
    s.bus.agent().unwrap().hold_kind(action::INSTANCE_EXEC);
    let path = format!("/api/v1/instances/{}/exec", instance.id);
    let (status, exec) = post(&s, &path, json!({"command": "sleep 3000"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{exec}");
    s.bus.agent().unwrap().wait_for_held_receipt().await;

    tick(&s, deadline - TimeDelta::seconds(1)).await;
    assert_eq!(run(&id).await.1.lifecycle_phase, Phase::Running);
    tick(&s, deadline).await;
    let done = ended(&id).await;
    assert_eq!(outcome(&done), ("failed", Some("workflow.timeout")));
    assert!(!exists(instance.id).await);
    let exec = exec["data"]["id"].as_str().unwrap();
    assert_eq!(finished(&s, exec).await["status"], "cancelled");
    let kinds = [
        action::INSTANCE_EXEC,
        CancelOrder::KIND,
        action::INSTANCE_DESTROY,
    ];
    assert_eq!(sent(&s, &kinds), kinds);
    let runs = s.bus.agent().unwrap().runs();
    let cancel = runs.iter().find(|run| run.kind == CancelOrder::KIND);
    assert_eq!(
        cancel.unwrap().params,
        json!({"id": format!("{exec}.instance.exec.0"), "kind": "instance.exec"})
    );
}

/// The Hub restarted while a command ran, so nothing here follows it: the node is asked until it says the command is over.
/// A destroy that fails keeps the run open and is tried again.
#[laravel::test(app = hub_with_a_stubborn_node)]
async fn a_cleanup_goes_on_until_the_node_confirms_it(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let instance = claimed(&s, &id).await;
    let input = json!({"instance_id": instance.id});
    let mut exec = crate::operations::record(NODE, action::INSTANCE_EXEC, input)
        .await
        .unwrap();
    exec.status = db::Status::Failed;
    exec.error_code = Some("operation.interrupted".into());
    exec.finished_at = Some(Utc::now());
    db::finish_operation(&exec).await.unwrap();
    let why = wdb::Cleanup::Completed {
        outcome: wdb::Outcome::Noop,
        summary: None,
        error: None,
    };
    assert!(wdb::begin_cleanup(&id, why, Utc::now()).await.unwrap());

    let failed = clean_now(&s, &id).await.unwrap_err();
    assert_eq!(failed.code, "workflow.cleanup_failed");
    let kinds = [CancelOrder::KIND, action::INSTANCE_DESTROY];
    assert_eq!(sent(&s, &kinds), [kinds[0], kinds[0], kinds[1]]);
    let (open, workflow) = run(&id).await;
    assert_eq!(open.status, "running");
    assert_eq!(workflow.lifecycle_phase, Phase::CleaningUp);
    assert_eq!(run_now(&s, "nightly").await["status"], "skipped");

    // As at the next boot.
    tick(&s, Utc::now()).await;
    assert_eq!(outcome(&ended(&id).await), ("succeeded", None));
    assert!(!exists(instance.id).await);
}

#[laravel::test(app = hub)]
async fn an_unreachable_node_keeps_the_run_open(app: Application) {
    let (s, ..) = fleet(&app).await;
    let id = queued(&s, "nightly").await;
    let instance = claimed(&s, &id).await;
    let deadline = run(&id).await.1.timeout_at.unwrap();
    crate::presence::test_go_offline(&s, NODE, Utc::now()).await;
    let before = crate::api::tests::operation_count().await;
    tick(&s, deadline).await;
    for _ in 0..2 {
        assert_eq!(clean_now(&s, &id).await.unwrap_err().code, "node.offline");
    }
    let (open, workflow) = run(&id).await;
    assert_eq!(open.status, "running");
    assert_eq!(workflow.lifecycle_phase, Phase::CleaningUp);
    assert_eq!(run_now(&s, "nightly").await["status"], "skipped");
    assert!(exists(instance.id).await);
    // No failed Operation for each try.
    assert_eq!(crate::api::tests::operation_count().await, before);

    crate::presence::test_seen(NODE, "0.1.0", Utc::now())
        .await
        .unwrap();
    clean_now(&s, &id).await.unwrap();
    assert_eq!(
        outcome(&ended(&id).await),
        ("failed", Some("workflow.timeout"))
    );
    assert!(!exists(instance.id).await);
    assert_eq!(run_now(&s, "nightly").await["status"], "queued");
}
