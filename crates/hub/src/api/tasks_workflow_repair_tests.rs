//! The hand-over of a workflow run's prepared Instance to one repair task: what is admitted, that one owner wins against a
//! publication, a completion and the deadline, and how the task's end ends the run.

use super::*;
use crate::api::tests::task_settled;
use orbit_hub_schedules::scheduler;

fn failure(head: &str) -> Value {
    json!({
        "head_commit": head, "changed_files": ["composer.json", "composer.lock"], "ecosystems": ["composer"],
        "package_summary": "acme/lib 1.0 -> 2.0", "patch_sha256": "a".repeat(64), "patch_bytes": 9000,
        "failed_command": "php artisan test", "exit_code": 1, "sanitized_summary": "Two tests fail.",
        "evidence_excerpt": "FAILED Tests\\CartTest", "evidence_truncated": false,
    })
}

async fn repair(s: &TestState, id: &str, body: Value) -> (StatusCode, Value) {
    post(s, &format!("/api/v1/schedule-runs/{id}/repair"), body).await
}

async fn count(table: &'static str) -> i64 {
    db::sql(table)
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// How many rows of tasks there are, over everything a repair writes.
async fn task_rows() -> i64 {
    count(
        "SELECT (SELECT count(*) FROM tasks) + (SELECT count(*) FROM task_instances)
             + (SELECT count(*) FROM task_workflows) + (SELECT count(*) FROM task_agents)
             + (SELECT count(*) FROM task_provenance) + (SELECT count(*) FROM task_start_queue)",
    )
    .await
}

async fn text(query: &'static str, task: i64) -> Option<String> {
    db::sql(query)
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

fn orders(s: &TestState, kind: &str) -> usize {
    workflow_runs::sent(s, &[kind]).len()
}

/// Hands run `id` over and answers its task.
async fn handed(s: &TestState, id: &str, head: &str) -> i64 {
    let (status, reply) = repair(s, id, failure(head)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["lifecycle_phase"], "handed_off", "{reply}");
    assert_eq!(reply["data"]["status"], "running", "{reply}");
    reply["data"]["task_id"].as_i64().unwrap()
}

#[tokio::test]
async fn a_repair_needs_a_claimed_run_with_a_new_commit() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let base = fixture.repo.head("main").unwrap();
            let id = queued(&s, "upgrade").await;
            let (status, _) = repair(&s, "none", failure(&base)).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let (status, reply) = repair(&s, &id, failure(&base)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(code(&reply), "workflow.run_unclaimed");

            let instance = workflow_runs::claimed(&s, &id).await;
            git(&fixture.repo.guest, &["checkout", "-q", &instance.name]);
            let head = commit(&fixture.repo.guest, "upgrade");
            for (field, value) in [
                ("head_commit", json!(SECRET)),
                ("head_commit", Value::Null),
                ("changed_files", json!(SECRET)),
                ("changed_files", json!([SECRET, 7])),
                ("changed_files", json!([SECRET.repeat(200)])),
                ("changed_files", json!(vec![SECRET; 10_001])),
                ("ecosystems", json!([SECRET.repeat(2)])),
                ("package_summary", json!([SECRET])),
                ("patch_sha256", json!(SECRET)),
                ("patch_bytes", json!(-1)),
                ("failed_command", json!(" ")),
                ("failed_command", json!(SECRET.repeat(300))),
                ("exit_code", json!(SECRET)),
                ("sanitized_summary", json!("")),
                ("sanitized_summary", json!(SECRET.repeat(2000))),
                ("evidence_excerpt", json!(SECRET.repeat(8000))),
                ("evidence_truncated", json!(SECRET)),
                ("instance_id", json!(SECRET)),
            ] {
                let mut body = failure(&head);
                body[field] = value;
                let (status, reply) = repair(&s, &id, body).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {reply}");
                assert!(!reply.to_string().contains(SECRET), "{reply}");
            }

            // A grant to the Instance's node is not enough.
            let peer = std::net::Ipv4Addr::new(10, 44, 0, 78);
            db::access::insert_operator_node("laptop", &peer.to_string(), "ios", Utc::now())
                .await
                .unwrap();
            db::access::add_grant("laptop", NODE, Utc::now())
                .await
                .unwrap();
            let path = format!("/api/v1/schedule-runs/{id}/repair");
            let request = fixture.app.request(Method::POST, &path).with_ip(peer);
            let reply = request.json(failure(&head)).await;
            assert_eq!(reply.status(), StatusCode::FORBIDDEN);
            assert!(reply.text().contains("node_access.required"));

            for (commit, status, refused) in [
                (&base, 422, "workflow.nothing_to_repair"),
                (&"b".repeat(40), 409, HEAD_DRIFT),
            ] {
                let (answered, reply) = repair(&s, &id, failure(commit)).await;
                assert_eq!(answered, status, "{reply}");
                assert_eq!(code(&reply), refused);
            }
            fixture.repo.dirty.store(true, Ordering::SeqCst);
            let (_, reply) = repair(&s, &id, failure(&head)).await;
            assert_eq!(code(&reply), CHECKOUT_DIRTY);
            fixture.repo.dirty.store(false, Ordering::SeqCst);

            const RUNNING: &str =
                "UPDATE project_schedule_runs SET lifecycle_phase = 'running' WHERE id = ?1";
            for (change, undo, refused) in [
                (
                    "UPDATE project_schedule_runs SET task_id = 7 WHERE id = ?1",
                    "UPDATE project_schedule_runs SET task_id = NULL WHERE id = ?1",
                    "workflow.run_owned",
                ),
                (
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'publishing' WHERE id = ?1",
                    RUNNING,
                    "workflow.run_owned",
                ),
                (
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'cleaning_up' WHERE id = ?1",
                    RUNNING,
                    "workflow.run_ended",
                ),
                (
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'terminal' WHERE id = ?1",
                    RUNNING,
                    "workflow.run_ended",
                ),
                (
                    "DELETE FROM instance_restricted_guests
                     WHERE instance_id = (SELECT instance_id FROM project_schedule_runs WHERE id = ?1)",
                    "INSERT INTO instance_restricted_guests (instance_id)
                     SELECT instance_id FROM project_schedule_runs WHERE id = ?1",
                    "workflow.instance_unavailable",
                ),
                // The commit the run names is not the one the Instance started from.
                (
                    "UPDATE project_schedule_runs SET base_commit = '3333333333333333333333333333333333333333'
                     WHERE id = ?1",
                    "UPDATE project_schedule_runs SET base_commit =
                         (SELECT starting_commit FROM instances i WHERE i.id = instance_id) WHERE id = ?1",
                    "tasks.instance_unavailable",
                ),
                // The task would be refused, so there is none.
                (
                    "UPDATE projects SET source_access = 'gh_cli' WHERE slug = 'shop' AND ?1 != ''",
                    "UPDATE projects SET source_access = 'github_app' WHERE slug = 'shop' AND ?1 != ''",
                    "tasks.github_app_required",
                ),
            ] {
                sql(change, &id).await;
                let (status, reply) = repair(&s, &id, failure(&head)).await;
                assert!(status.is_client_error(), "{refused}: {reply}");
                assert_eq!(code(&reply), refused, "{reply}");
                sql(undo, &id).await;
            }

            // None of it took the run from its workflow, or left a part of a task.
            let (_, workflow) = run(&id).await;
            assert_eq!(workflow.lifecycle_phase, Phase::Running);
            assert_eq!(task_rows().await, 0);
            assert!(exists(instance.id).await);
            assert_eq!(orders(&s, action::INSTANCE_DESTROY), 0);
        })
        .await;
}

#[tokio::test]
async fn a_repair_task_goes_on_in_the_prepared_instance_until_it_ends() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let id = queued(&s, "upgrade").await;
            let instance = workflow_runs::claimed(&s, &id).await;
            let guest = &fixture.repo.guest;
            git(guest, &["checkout", "-q", &instance.name]);
            let lines: String = (0..2000).map(|n| format!("package {n}\n")).collect();
            std::fs::write(guest.join("composer.lock"), lines).unwrap();
            git(guest, &["add", "composer.lock"]);
            let head = commit(guest, "upgrade");
            let base = instance.starting_commit.clone().unwrap();
            let range = format!("{base}..{head}");
            let patch = git(guest, &["diff", &range]);
            assert!(patch.len() > 8 * 1024);
            let creates = orders(&s, action::INSTANCE_CREATE);

            let mut body = failure(&head);
            body["changed_files"] = json!((0..100).map(|n| format!("a/{n}")).collect::<Vec<_>>());
            body["evidence_excerpt"] = json!(format!("token={SECRET}\n{}", "x".repeat(70 * 1024)));
            body["sanitized_summary"] = json!(format!("API_SECRET={SECRET}"));
            let (status, reply) = repair(&s, &id, body).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_eq!(reply["data"]["lifecycle_phase"], "handed_off");
            assert_eq!(reply["data"]["status"], "running");
            assert!(!reply.to_string().contains(SECRET), "{reply}");
            let task = reply["data"]["task_id"].as_i64().unwrap();
            // The first turn was tried. Its guard needs NATS, which this Hub has not, so the turn waits for its retry.
            task_settled(&fixture.app, task).await;

            let shown = show(&s, &json!(task)).await;
            assert_eq!(shown["status"], "running", "{shown}");
            assert_eq!(shown["mode"], "automated");
            assert_eq!(shown["attention"]["reason"], "turn_failed", "{shown}");
            let brief = shown["brief"].as_str().unwrap();
            assert!(brief.chars().count() <= 8000 && !brief.contains(SECRET), "{brief}");
            assert!(brief.contains(&base) && brief.contains(&head), "{brief}");
            let one = async |query| text(query, task).await;
            assert_eq!(
                one("SELECT source_link FROM task_provenance WHERE task_id = ?1").await,
                Some(format!("orbit:schedule-run:{id}"))
            );
            assert_eq!(
                one("SELECT name || ' ' || instance_id || ' ' || actual_base_commit FROM task_instances
                     WHERE task_id = ?1")
                .await,
                Some(format!("{} {} {base}", instance.name, instance.id))
            );
            let turn = one("SELECT state FROM task_workflows WHERE task_id = ?1").await;
            assert!(turn.unwrap().contains("Implement the requested work."));
            // No turn goes out before the guard is there: AI Router would refuse the agent every model.
            let guard = "SELECT applied_policy FROM task_instances WHERE task_id = ?1";
            assert_eq!(one(guard).await.as_deref(), Some("unwritten"));

            // Asked again, also with other evidence, it answers the same task.
            assert_eq!(handed(&s, &id, &"c".repeat(40)).await, task);
            assert_eq!(count("SELECT count(*) FROM tasks").await, 1);

            // Nothing else takes the run, and a boot leaves both as they are.
            let before = run(&id).await;
            let (status, reply) = complete(&s, &id, json!({"outcome": "upgrade_failed"})).await;
            assert_eq!((status, code(&reply)), (StatusCode::CONFLICT, "workflow.run_owned"));
            let (status, reply) = publish(&s, &id, wanted(&head)).await;
            assert_eq!((status, code(&reply)), (StatusCode::CONFLICT, "workflow.run_owned"));
            tick(&s, Utc::now() + TimeDelta::days(1)).await;
            scheduler::recover(&s).await.unwrap();
            assert_eq!(run(&id).await, before);
            assert_eq!(orders(&s, action::INSTANCE_DESTROY), 0);
            assert_eq!(orders(&s, action::INSTANCE_CREATE), creates, "nothing is cloned");
            assert_eq!(git(guest, &["rev-parse", &instance.name]), head);
            assert_eq!(git(guest, &["diff", &range]), patch);

            // `forbid` holds while the task is open, and only the run that handed over ends with it.
            let skipped = run_now(&s, "upgrade").await;
            assert_eq!(skipped["status"], "skipped", "{skipped}");
            assert_eq!(skipped["task_id"], task);
            let path = format!("{T}/{task}/cancel");
            let (status, reply) = call(&s, Method::POST, &path, Some(json!({"force": true}))).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let done = lifecycle_done(&fixture.app, &reply["data"], "tasks.cancel").await;
            assert_eq!(done.error, None);
            let ended = ended(&id).await;
            assert_eq!(outcome(&ended), ("failed", Some("tasks.cancelled")));
            assert_eq!(ended.task_id, Some(task));
            assert!(!exists(instance.id).await);
            assert_eq!(orders(&s, action::INSTANCE_DESTROY), 1);
            let (kept, _) = run(skipped["id"].as_str().unwrap()).await;
            assert_eq!(outcome(&kept), ("skipped", Some("schedule.run_active")));
            let (status, reply) = repair(&s, &id, failure(&head)).await;
            assert_eq!((status, code(&reply)), (StatusCode::CONFLICT, "workflow.run_ended"));
            assert_eq!(run_now(&s, "upgrade").await["status"], "queued");
        })
        .await;
}

/// Whoever takes the run while a repair looks at the checkout keeps it, and the repair leaves nothing.
#[tokio::test]
async fn a_repair_that_comes_second_leaves_no_task_and_no_harm() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            fixture.pulls.down.store(true, Ordering::SeqCst);
            for (name, winner, phase, refused) in [
                (
                    "publication",
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'publishing', publish_state = 'pending'
                     WHERE id = ?1",
                    Phase::Publishing,
                    "workflow.run_owned",
                ),
                (
                    "completion",
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'cleaning_up' WHERE id = ?1",
                    Phase::CleaningUp,
                    "workflow.run_ended",
                ),
                // Only the last update of the transaction, after the whole task is written, sees this one.
                (
                    "deadline",
                    "UPDATE project_schedule_runs SET timeout_at = started_at WHERE id = ?1",
                    Phase::Running,
                    "workflow.run_ended",
                ),
            ] {
                let (id, instance, head) = fixture.worked(&s, name).await;
                let agent = s.bus.agent().unwrap().clone();
                agent.hold_kind(action::INSTANCE_TASK_VERIFY);
                let (answer, ()) = tokio::join!(repair(&s, &id, failure(&head)), async {
                    agent.wait_for_held_receipt().await;
                    sql(winner, &id).await;
                    s.bus.release_held();
                    agent.hold(false);
                });
                assert_eq!(answer.0, StatusCode::CONFLICT, "{name}: {}", answer.1);
                assert_eq!(code(&answer.1), refused, "{name}");
                let (open, workflow) = run(&id).await;
                assert_eq!((workflow.lifecycle_phase, open.task_id), (phase, None), "{name}");
                assert_eq!(task_rows().await, 0, "{name}");
                assert!(exists(instance).await, "{name}");
                assert_eq!(orders(&s, action::INSTANCE_DESTROY), 0, "{name}");
            }
        })
        .await;
}

/// The real requests at once, more than once each: every run has one owner, and only its own way ends the Instance.
#[tokio::test]
async fn one_of_a_repair_a_publication_a_completion_and_the_deadline_wins() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            fixture.pulls.down.store(true, Ordering::SeqCst);
            let mut tasks = 0;
            for (round, rival) in ["publish", "complete", "timeout", "repair"]
                .into_iter()
                .cycle()
                .take(8)
                .enumerate()
            {
                let (id, instance, head) = fixture.worked(&s, &format!("run-{round}")).await;
                let ask = async || repair(&s, &id, failure(&head)).await;
                let contend = async || match rival {
                    "publish" => publish(&s, &id, wanted(&head)).await.0,
                    "complete" => complete(&s, &id, json!({"outcome": "cancelled"})).await.0,
                    "timeout" => {
                        tick(&s, Utc::now() + TimeDelta::days(1)).await;
                        StatusCode::OK
                    }
                    _ => ask().await.0,
                };
                // Each goes first in turn.
                let (reply, _) = if round < 4 {
                    tokio::join!(ask(), contend())
                } else {
                    let (rival, reply) = tokio::join!(contend(), ask());
                    (reply, rival)
                };
                let (open, workflow) = run(&id).await;
                if reply.0 == StatusCode::OK {
                    tasks += 1;
                    assert_eq!(workflow.lifecycle_phase, Phase::HandedOff, "{rival}");
                    assert_eq!(reply.1["data"]["task_id"].as_i64(), open.task_id);
                    task_settled(&fixture.app, open.task_id.unwrap()).await;
                    assert!(exists(instance).await, "{rival}");
                } else {
                    assert_ne!(rival, "repair", "{}", reply.1);
                    assert_eq!(reply.0, StatusCode::CONFLICT, "{rival}: {}", reply.1);
                    assert_ne!(workflow.lifecycle_phase, Phase::HandedOff, "{rival}");
                    assert_eq!(open.task_id, None, "{rival}");
                    if rival == "publish" {
                        assert_eq!(workflow.lifecycle_phase, Phase::Publishing);
                        assert!(exists(instance).await);
                    } else {
                        ended(&id).await;
                        assert!(!exists(instance).await);
                    }
                }
                assert_eq!(count("SELECT count(*) FROM tasks").await, tasks, "{rival}");
                assert_eq!(count("SELECT count(*) FROM task_instances").await, tasks);
            }
        })
        .await;
}

/// A task whose end the run missed, as after a restored database, ends it at the next boot. An open one does not.
#[tokio::test]
async fn a_boot_ends_the_runs_whose_repair_task_ended() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            for (name, change, expected) in [
                ("open", None, ("running", None)),
                (
                    "completed",
                    Some("UPDATE tasks SET status = 'completed' WHERE id = ?1"),
                    ("succeeded", None),
                ),
                (
                    "failed",
                    Some("UPDATE tasks SET status = 'failed' WHERE id = ?1"),
                    ("failed", Some("tasks.failed")),
                ),
                (
                    "cancelled",
                    Some("UPDATE tasks SET status = 'cancelled' WHERE id = ?1"),
                    ("failed", Some("tasks.cancelled")),
                ),
                (
                    "gone",
                    Some("DELETE FROM tasks WHERE id = ?1"),
                    ("failed", Some("tasks.deleted")),
                ),
            ] {
                let (id, instance, head) = fixture.worked(&s, name).await;
                let task = handed(&s, &id, &head).await;
                task_settled(&fixture.app, task).await;
                let skipped = run_now(&s, name).await;
                assert_eq!(skipped["status"], "skipped");
                if let Some(change) = change {
                    let change = db::sql(change).unwrap().bind(task);
                    change.statement().await.unwrap();
                }
                scheduler::recover(&s).await.unwrap();
                scheduler::recover(&s).await.unwrap();
                let (after, workflow) = run(&id).await;
                assert_eq!(outcome(&after), expected, "{name}");
                let phase = if change.is_some() {
                    Phase::Terminal
                } else {
                    Phase::HandedOff
                };
                assert_eq!(workflow.lifecycle_phase, phase, "{name}");
                assert_eq!(after.finished_at.is_some(), change.is_some(), "{name}");
                let (kept, _) = run(skipped["id"].as_str().unwrap()).await;
                assert_eq!(kept.status, "skipped", "{name}");
                assert!(
                    exists(instance).await,
                    "{name}: the scheduler destroys nothing"
                );
            }
        })
        .await;
}

/// The guard that a normal start writes before it binds its copy is there before the first turn of a prepared one.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_repair_turn_goes_out_behind_its_model_guard() {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let fixture = hub(Some(live.hub.clone())).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            s.bus.setup().await.unwrap();
            let (id, instance, head) = fixture.worked(&s, "upgrade").await;
            orbit_ai_forwarder::GuardStore::open(s.nats.clone(), &s.subject_prefix)
                .await
                .unwrap();
            let task = handed(&s, &id, &head).await;
            task_settled(&fixture.app, task).await;
            let guard = "SELECT applied_policy FROM task_instances WHERE task_id = ?1";
            assert_eq!(text(guard, task).await.as_deref(), Some("default"));
            let store = async_nats::jetstream::new(s.nats.clone())
                .get_key_value(orbit_ai_forwarder::bucket(&s.subject_prefix))
                .await
                .unwrap();
            let key = format!("task.instance-{instance}");
            let entry: Value =
                serde_json::from_slice(&store.get(key).await.unwrap().unwrap()).unwrap();
            let models = entry["guard"]["allowed_models"].as_array().unwrap();
            assert!(!models.is_empty(), "{entry}");
        })
        .await;
}
