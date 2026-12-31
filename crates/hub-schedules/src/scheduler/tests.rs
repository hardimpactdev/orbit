use chrono::TimeDelta;
use laravel::Application;
use serde_json::{Value, json};

use super::*;
use crate::{
    api::tests::{operation_count, state},
    db::{Operation, Status, schedules::TargetKind},
    operations::{self, kinds},
};

const KIND: &str = kinds::PROVIDER_CHECK;
const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";

/// A Hub whose `provider.check` runs one at a time and ends only when a test ends it.
fn app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.start_scheduled_operation = Some(|_, kind, _, run| {
            Box::pin(transaction(async move || {
                let running: Option<String> =
                    db::sql("SELECT id FROM operations WHERE status = 'running'")?
                        .scalar()
                        .await?;
                if let Some(id) = running {
                    return Err(ApiError::conflict("provider.check_running", "running")
                        .with_details(json!({"operation_id": id})));
                }
                let op = operations::record("*", kind, json!({"schedule_run_id": run.id})).await?;
                assert!(sdb::link_operation_run(&run.id, &op).await?);
                Ok(op)
            }))
        });
    })
}

fn refusing_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.start_scheduled_operation = Some(|_, _, _, _| {
            let refused =
                ApiError::conflict("provider.check_refused", format!("no: token={SECRET}"));
            Box::pin(async { Err(refused) })
        });
    })
}

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// An hourly `provider.check` Project schedule, due at `next`.
async fn schedule(project: i64, name: &str, next: Option<DateTime<Utc>>) -> ProjectSchedule {
    let definition = ProjectSchedule {
        id: name.into(),
        project_id: project,
        name: name.into(),
        environments: Vec::new(),
        target_kind: TargetKind::Operation,
        enabled: true,
        concurrency: Concurrency::Forbid,
        spec: ProjectScheduleSpec::Operation {
            operation: KIND.into(),
            calendar: "hourly".into(),
        },
        runs: sdb::ProjectScheduleRuns {
            next_run_at: next,
            ..Default::default()
        },
    };
    sdb::save_project_schedule(&definition, Utc::now())
        .await
        .unwrap();
    definition
}

async fn project() -> i64 {
    let instance = crate::app::shop_instance().await;
    db::instances::get(instance)
        .await
        .unwrap()
        .unwrap()
        .project_id
}

async fn runs(id: &str) -> Vec<ProjectScheduleRun> {
    sdb::list_project_schedule_runs(id, None, 50).await.unwrap()
}

async fn next(id: &str) -> Option<DateTime<Utc>> {
    let definition = sdb::project_schedule_by_id(id).await.unwrap().unwrap();
    definition.runs.next_run_at
}

async fn end(id: Option<&String>, result: Result<Value, &str>) {
    let mut op: Operation = db::get_operation(id.unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    operations::conclude(&mut op, result.map_err(Into::into));
    db::finish_operation(&op).await.unwrap();
}

/// How often the event counters counted a run of Project schedule `id`, by status, and how many had a duration.
async fn counted(id: &str) -> (Vec<(String, u64)>, u64) {
    let all = db::counters::read().await.unwrap();
    let runs = all.schedule_runs.into_iter();
    let runs = runs.filter(|one| one.labels[0] == id && one.value > 0);
    let mut durations = all.schedule_durations.iter();
    let own = durations.find(|one| one.labels[0] == id);
    (
        runs.map(|one| (one.labels[1].clone(), one.value)).collect(),
        own.map_or(0, |one| *one.cumulative.last().unwrap()),
    )
}

fn once(status: &str) -> Vec<(String, u64)> {
    vec![(status.to_owned(), 1)]
}

#[laravel::test(app = app)]
async fn a_due_schedule_starts_once_per_calendar_time(app: Application) {
    let s = state(&app).await;
    let p = project().await;
    let (slot, now) = (at("2026-12-27T03:00:00Z"), at("2026-12-27T05:30:00Z"));
    schedule(p, "due", Some(slot)).await;
    schedule(p, "later", Some(now + TimeDelta::seconds(1))).await;
    schedule(p, "unset", None).await;
    let off = ProjectSchedule {
        enabled: false,
        ..schedule(p, "off", Some(slot)).await
    };
    sdb::save_project_schedule(&off, now).await.unwrap();
    // A systemd timer runs a command, whatever its row says.
    let command = ProjectSchedule {
        target_kind: TargetKind::Command,
        spec: ProjectScheduleSpec::Command {
            command: "true".into(),
            calendar: "hourly".into(),
            timeout_seconds: 60,
        },
        ..schedule(p, "command", Some(slot)).await
    };
    sdb::delete_project_schedule("command").await.unwrap();
    sdb::save_project_schedule(&command, now).await.unwrap();

    tokio::join!(tick(&s, now), tick(&s, now), tick(&s, now));
    let started = runs("due").await;
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0].trigger, RunTrigger::Scheduled);
    assert_eq!(started[0].scheduled_for, Some(slot));
    assert_eq!(started[0].status, "running");
    let op = db::get_operation(started[0].operation_id.as_ref().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.input["schedule_run_id"], started[0].id.as_str());
    // The times missed since are one run.
    assert_eq!(next("due").await, Some(at("2026-12-27T06:00:00Z")));

    // A calendar time that has its run starts nothing again.
    assert_eq!(counted("due").await, (vec![], 0), "it has not ended");
    end(started[0].operation_id.as_ref(), Ok(json!({}))).await;
    end(started[0].operation_id.as_ref(), Ok(json!({}))).await;
    assert_eq!(counted("due").await, (once("succeeded"), 1));
    let ended = runs("due").await;
    schedule(p, "due", Some(slot)).await;
    tick(&s, now).await;
    assert_eq!(runs("due").await, ended);
    assert_eq!(next("due").await, Some(at("2026-12-27T06:00:00Z")));

    for id in ["later", "unset", "off", "command"] {
        assert_eq!(runs(id).await, [], "{id}");
    }
    assert_eq!(operation_count().await, 1);
}

#[laravel::test(app = app)]
async fn an_overlapping_run_is_skipped_and_stays_skipped(app: Application) {
    let s = state(&app).await;
    let p = project().await;
    let first = at("2026-12-27T03:00:00Z");
    schedule(p, "forbid", Some(first)).await;
    let allow = ProjectSchedule {
        concurrency: Concurrency::Allow,
        ..schedule(p, "allow", Some(first + TimeDelta::hours(1))).await
    };
    sdb::save_project_schedule(&allow, first).await.unwrap();
    tick(&s, first).await;
    tick(&s, first + TimeDelta::hours(1)).await;

    let forbid = runs("forbid").await;
    let operation = forbid[1].operation_id.clone();
    assert!(operation.is_some());
    let allowed = runs("allow").await;
    for (run, code) in [
        (&forbid[0], "schedule.run_active"),
        // `allow` starts it, but the check itself runs one at a time.
        (&allowed[0], "provider.check_running"),
    ] {
        assert_eq!(run.status, "skipped", "{run:?}");
        assert_eq!(run.error_code.as_deref(), Some(code));
        assert_eq!(run.operation_id, operation);
        assert!(run.finished_at.is_some());
    }

    let id = operation.as_ref().unwrap().parse().unwrap();
    sdb::link_run_task(id, 7).await.unwrap();
    end(operation.as_ref(), Ok(json!({}))).await;
    let after = runs("forbid").await;
    assert_eq!(after[0], forbid[0]);
    assert_eq!(runs("allow").await, allowed);
    assert_eq!(after[1].status, "succeeded");
    assert_eq!(after[1].task_id, Some(7));
    let shown = sdb::project_schedule_by_id("forbid")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown.runs.last_run_status.as_deref(), Some("succeeded"));
    // A skipped run is none.
    assert_eq!(counted("forbid").await, (once("succeeded"), 1));
    assert_eq!(counted("allow").await, (vec![], 0));
}

/// Every state a Hub can stop in between the claim of a run and the end of its Operation.
#[laravel::test(app = app)]
async fn a_restart_loses_no_run_and_leaves_none_open(app: Application) {
    let s = state(&app).await;
    let p = project().await;
    let (slot, now) = (at("2026-12-27T03:00:00Z"), at("2026-12-27T03:00:05Z"));
    let mut claimed = std::collections::BTreeMap::new();
    for id in ["claimed", "disabled", "recorded", "ended", "gone"] {
        schedule(p, id, Some(slot)).await;
        let (_, run) = claim(id, now).await.unwrap().unwrap();
        assert_eq!(run.status, "queued");
        claimed.insert(id, run);
    }
    sdb::set_project_schedule_enabled("disabled", false, None, now)
        .await
        .unwrap();
    // Its Operation is recorded, but the run does not name it.
    let input = json!({"schedule_run_id": claimed["recorded"].id});
    let recorded = operations::record("*", KIND, input).await.unwrap();
    end(Some(&recorded.id.to_string()), Err("boom")).await;
    // Its Operation ended without the run.
    let ended = operations::record("*", KIND, json!({"schedule_run_id": "none"}))
        .await
        .unwrap();
    end(
        Some(&ended.id.to_string()),
        Ok(json!({"outcome": "nothing_new", "task_id": null})),
    )
    .await;
    let gone = uuid::Uuid::new_v4();
    for (id, operation) in [("ended", ended.id), ("gone", gone)] {
        db::sql(
            "UPDATE project_schedule_runs SET status = 'running', operation_id = ?2 WHERE id = ?1",
        )
        .unwrap()
        .bind(&claimed[id].id)
        .bind(operation.to_string())
        .update()
        .await
        .unwrap();
    }

    recover(&s).await.unwrap();
    // A second restart changes nothing.
    recover(&s).await.unwrap();

    for (id, status, code) in [
        ("claimed", "running", None),
        ("disabled", "failed", Some("schedule.interrupted")),
        ("recorded", "failed", Some(orbit_proto::ACTION_FAILED)),
        ("ended", "succeeded", None),
        ("gone", "failed", Some("schedule.interrupted")),
    ] {
        let found = runs(id).await;
        assert_eq!(found.len(), 1, "{id}");
        assert_eq!(found[0].id, claimed[id].id);
        assert_eq!(found[0].status, status, "{id}: {found:?}");
        assert_eq!(found[0].error_code.as_deref(), code, "{id}");
    }
    // Each end counts once over both restarts. A run that never started has no duration.
    for (id, status) in [
        ("disabled", "failed"),
        ("recorded", "failed"),
        ("ended", "succeeded"),
        ("gone", "failed"),
    ] {
        let (ended, durations) = counted(id).await;
        assert_eq!(ended, once(status), "{id}");
        let started = runs(id).await[0].started_at.is_some();
        assert_eq!(durations, u64::from(started), "{id}");
    }
    assert_eq!(counted("claimed").await, (vec![], 0));
    let linked = runs("recorded").await[0].operation_id.clone();
    assert_eq!(linked, Some(recorded.id.to_string()));
    assert_eq!(operation_count().await, 3, "only the claimed run started");

    // Nothing stays blocked.
    end(
        runs("claimed").await[0].operation_id.as_ref(),
        Ok(json!({})),
    )
    .await;
    for id in ["claimed", "recorded", "ended", "gone"] {
        assert_eq!(sdb::open_hub_run(id).await.unwrap(), None, "{id}");
    }
    tick(&s, at("2026-12-27T04:00:00Z")).await;
    let again = runs("claimed").await;
    assert_eq!(again[0].status, "running");
    let status = db::get_operation(again[0].operation_id.as_ref().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap()
        .status;
    assert_eq!(status, Status::Running);
}

#[laravel::test(app = refusing_app)]
async fn a_refused_start_fails_the_scheduled_run_and_records_no_manual_one(app: Application) {
    let s = state(&app).await;
    let slot = at("2026-12-27T03:00:00Z");
    let definition = schedule(project().await, "refused", Some(slot)).await;
    let refused = run_now(&s, &definition, Some("key")).await.unwrap_err();
    assert_eq!(refused.code, "provider.check_refused");
    assert_eq!(runs("refused").await, []);

    tick(&s, slot).await;
    let run = runs("refused").await.remove(0);
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_code.as_deref(), Some("provider.check_refused"));
    let error = run.error.unwrap();
    assert!(error.starts_with("no: "), "{error}");
    assert!(!error.contains(SECRET), "{error}");
    assert_eq!(sdb::open_hub_run("refused").await.unwrap(), None);
    // The one by hand left no run, so only the other counts.
    assert_eq!(counted("refused").await, (once("failed"), 0));
}

/// A due workflow is queued for whoever runs it. The Hub starts no Operation, and a restart leaves the run alone.
#[laravel::test(app = app)]
async fn a_due_workflow_waits_in_the_queue(app: Application) {
    let s = state(&app).await;
    let p = project().await;
    let slot = at("2026-12-27T03:00:00Z");
    for id in ["nightly", "gh"] {
        let workflow = ProjectSchedule {
            target_kind: TargetKind::Workflow,
            spec: ProjectScheduleSpec::Workflow {
                workflow: "upgrade".into(),
                calendar: "hourly".into(),
                timeout_seconds: 7200,
                inputs: None,
                publish_branch: Some("orbit/upgrade".into()),
            },
            ..schedule(p, id, None).await
        };
        sdb::delete_project_schedule(id).await.unwrap();
        sdb::save_project_schedule(&workflow, slot).await.unwrap();
    }
    let due = async |id: &'static str| {
        db::sql("UPDATE project_schedules SET next_run_at = ?2 WHERE id = ?1")
            .unwrap()
            .bind(id)
            .bind(db::ts(slot))
            .update()
            .await
            .unwrap();
    };
    due("nightly").await;
    tokio::join!(tick(&s, slot), tick(&s, slot));
    let run = runs("nightly").await.remove(0);
    let waits = run.workflow.clone().unwrap();
    assert_eq!(
        (run.status.as_str(), run.scheduled_for),
        ("queued", Some(slot))
    );
    assert_eq!(waits.lifecycle_phase, Phase::Queued);
    assert_eq!(waits.queue_expires_at, Some(slot + TimeDelta::hours(2)));
    assert_eq!(waits.publish_branch.as_deref(), Some("orbit/upgrade"));

    recover(&s).await.unwrap();
    assert_eq!(runs("nightly").await, std::slice::from_ref(&run));
    tick(&s, slot + TimeDelta::hours(1)).await;
    let later = runs("nightly").await;
    assert_eq!(later.len(), 2);
    assert_eq!(later[0].status, "skipped");
    assert_eq!(later[0].error_code.as_deref(), Some("schedule.run_active"));
    assert_eq!(later[1], run);

    // The Project stopped using the GitHub App: the run ends and holds nothing up.
    db::sql("UPDATE projects SET source_access = 'gh_cli'")
        .unwrap()
        .update()
        .await
        .unwrap();
    due("gh").await;
    tick(&s, slot).await;
    let refused = runs("gh").await.remove(0);
    assert_eq!(refused.status, "failed");
    let code = refused.error_code.as_deref();
    assert_eq!(code, Some("tasks.github_app_required"));
    assert_eq!(refused.workflow.unwrap().lifecycle_phase, Phase::Terminal);
    assert_eq!(sdb::open_hub_run("gh").await.unwrap(), None);
    assert_eq!(operation_count().await, 0);
}

/// The end of a task and of a workflow ends their run, once, with the time since it started.
#[laravel::test(app = app)]
async fn runs_of_tasks_and_workflows_count_when_they_end(app: Application) {
    let _state = state(&app).await;
    let p = project().await;
    let slot = at("2026-12-27T03:00:00Z");
    for id in ["task", "unclaimed"] {
        schedule(p, id, Some(slot)).await;
    }
    let (_, run) = claim("task", slot).await.unwrap().unwrap();
    assert!(sdb::link_task_run(&run.id, 7, slot).await.unwrap());
    for minutes in [30, 40] {
        let now = slot + TimeDelta::minutes(minutes);
        let ended =
            db::transaction(async |_| sdb::finish_task_run(7, TaskEnd::Cancelled, now).await);
        ended.await.unwrap();
    }
    assert_eq!(counted("task").await, (once("failed"), 1));
    let all = db::counters::read().await.unwrap();
    assert_eq!(all.schedule_durations[0].sum_ms, 30 * 60 * 1000);

    let queued = ProjectScheduleRun {
        workflow: Some(WorkflowRun::queued(slot, None)),
        ..claim("unclaimed", slot).await.unwrap().unwrap().1
    };
    db::sql("DELETE FROM project_schedule_runs WHERE id = ?1")
        .unwrap()
        .bind(&queued.id)
        .delete()
        .await
        .unwrap();
    assert!(sdb::insert_project_schedule_run(&queued).await.unwrap());
    for _ in 0..2 {
        let expired = db::transaction(async |_| sdb::workflow::expire_queued(slot).await);
        expired.await.unwrap();
    }
    assert_eq!(counted("unclaimed").await, (once("failed"), 0));
}
