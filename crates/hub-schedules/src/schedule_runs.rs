//! Records each ended Schedule run a node reports on `<prefix>.agent.<node>.schedule_runs` (Orbit's
//! `CompleteScheduleAction`, which took `POST /schedules/{id}/complete` from the old agent).
//!
//! Orbit's rules: only the Schedule's host node may report its runs, and a Schedule being removed takes none. A run is
//! recorded once: the node keeps its record until the Hub answers `ok`, so a run can arrive again.
//!
//! A run of a Schedule recorded from a Project schedule also joins that Project schedule's history as `scheduled`. A
//! report does not say what started the run, so the end of a command started by hand is recorded the same way, next to
//! the `manual` run that its `schedule.run` Operation ends.

use chrono::Utc;
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};
use orbit_proto::{ScheduleRun, ScheduleRunReply, ScheduleRunStatus, subject};

use crate::{
    AppState,
    db::{instances as idb, schedules as sdb},
};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    serve(subscribe(&state).await?).await
}

/// Answers Schedule run reports on a subscription [`subscribe`] made, until it ends.
pub async fn serve(requests: NodeRequests) -> anyhow::Result<()> {
    receive(requests).await;
    anyhow::bail!("Schedule run subscription ended")
}

/// Subscribes to every node's Schedule run reports and flushes the subscription.
pub async fn subscribe(state: &AppState) -> anyhow::Result<NodeRequests> {
    let sub = NodeRequests::subscribe(
        &state.nats,
        subject::schedule_runs_all(&state.subject_prefix),
    )
    .await?;
    state.nats.flush().await?;
    Ok(sub)
}

async fn receive(
    mut requests: NodeRequests<impl futures::Stream<Item = async_nats::Message> + Unpin>,
) {
    requests.serve(1, handle).await;
}

async fn handle(request: NodeRequest) -> anyhow::Result<()> {
    request
        .reply
        .json(&answer(&request.node, &request.payload).await)
        .await
}

/// The answer to one report: `ok` once the run is recorded, or when it can never be recorded (an unknown Schedule,
/// another node's Schedule). A report that does not parse or a database failure answers `ok: false`, so the node keeps
/// the run and sends it again.
pub async fn answer(node: &str, payload: &[u8]) -> ScheduleRunReply {
    let run: ScheduleRun = match serde_json::from_slice(payload) {
        Ok(run) => run,
        Err(_) => {
            tracing::warn!(%node, "bad Schedule run report");
            return ScheduleRunReply { ok: false };
        }
    };
    match crate::db::transaction(async |_| record(node, &run).await).await {
        Ok(()) => ScheduleRunReply { ok: true },
        Err(err) => {
            tracing::error!(%node, schedule = %run.schedule_id, %err, "record Schedule run");
            ScheduleRunReply { ok: false }
        }
    }
}

async fn record(node: &str, run: &ScheduleRun) -> laravel::Result<()> {
    if uuid::Uuid::try_parse(&run.schedule_id).is_err() {
        return Ok(());
    }
    let Some(s) = sdb::get(&run.schedule_id).await? else {
        tracing::debug!(%node, schedule = %run.schedule_id, "run of an unknown Schedule dropped");
        return Ok(());
    };
    let host = match s.instance_id {
        Some(id) => idb::get(id)
            .await?
            .map(|i| i.effective_worker_node().to_owned()),
        None => s.node.clone(),
    };
    if run.instance_id != s.instance_id.map(i64::unsigned_abs) || host.as_deref() != Some(node) {
        tracing::warn!(%node, schedule = %s.id, "a node that does not host the Schedule reported its run");
        return Ok(());
    }
    let last = sdb::LastRun {
        last_run_at: Some(run.finished_at),
        last_run_status: Some(run.status.as_str().to_owned()),
        last_run_exit_code: run.exit_code.map(i64::from),
        timer_state: run.timer_state.map(|state| state.as_str().to_owned()),
    };
    sdb::record_run(&s.id, &last, Utc::now()).await?;
    if s.status == sdb::status::REMOVING {
        return Ok(());
    }
    // Also a run older than the last one: runs kept while the Hub was away can arrive in any order.
    let succeeded = run.status == ScheduleRunStatus::Success;
    sdb::record_reported_run(&s, run.finished_at, succeeded, &summary(run)).await
}

/// How the command ended, in words.
fn summary(run: &ScheduleRun) -> String {
    match run.exit_code {
        Some(code) => format!(
            "The command ended with exit status {code} ({}).",
            run.result
        ),
        None => format!("The command ended without an exit status ({}).", run.result),
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;

    const PREFIX: &str = "alt";

    async fn schedule() -> sdb::Schedule {
        let i = crate::app::shop_instance().await;
        let now = Utc::now();
        let s = sdb::Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            instance_id: Some(i),
            node: None,
            working_directory: None,
            user: None,
            project_schedule_id: None,
            name: "scheduler".into(),
            calendar: "minutely".into(),
            command: "php artisan schedule:run".into(),
            timeout_seconds: 60,
            desired_timer_state: sdb::desired::ENABLED.into(),
            status: sdb::status::ACTIVE.into(),
            failed_step: None,
            error_code: None,
            created_at: now,
            updated_at: now,
            last_run: sdb::LastRun::default(),
        };
        sdb::save(&s).await.unwrap();
        s
    }

    fn report(s: &sdb::Schedule, at: i64, exit: Option<i32>) -> Vec<u8> {
        serde_json::to_vec(&ScheduleRun {
            instance_id: s.instance_id.map(i64::unsigned_abs),
            schedule_id: s.id.clone(),
            finished_at: DateTime::from_timestamp(at, 0).unwrap(),
            status: if exit == Some(0) {
                ScheduleRunStatus::Success
            } else {
                ScheduleRunStatus::Error
            },
            result: if exit == Some(0) {
                "success"
            } else {
                "exit-code"
            }
            .into(),
            exit_code: exit,
            timer_state: Some(orbit_proto::ScheduleTimerState::Enabled),
        })
        .unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_schedule_report_with_a_foreign_inbox_cannot_record_a_run(app: laravel::Application) {
        let state = crate::api::tests::state(&app).await;
        let schedule = schedule().await;
        let message = orbit_hub_core::node_requests::test_message(
            subject::schedule_runs(PREFIX, "n1"),
            Some("_INBOX.other.abc"),
            report(&schedule, 1_765_000_000, Some(0)),
        );
        let requests =
            NodeRequests::fixture(&state.nats, subject::schedule_runs_all(PREFIX), [message]);
        receive(requests).await;
        assert_eq!(
            sdb::get(&schedule.id).await.unwrap().unwrap().last_run,
            schedule.last_run
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn the_host_node_records_a_run_and_others_do_not() {
        let s = schedule().await;
        assert!(answer("n1", &report(&s, 1_765_000_000, Some(2))).await.ok);
        let last = sdb::get(&s.id).await.unwrap().unwrap().last_run;
        assert_eq!(last.last_run_at.unwrap().timestamp(), 1_765_000_000);
        assert_eq!(last.last_run_status.as_deref(), Some("error"));
        assert_eq!(last.last_run_exit_code, Some(2));
        assert_eq!(last.timer_state.as_deref(), Some("enabled"));

        // Another node's report is answered, so it stops, and changes nothing.
        assert!(answer("n2", &report(&s, 1_765_000_100, Some(0))).await.ok);
        assert_eq!(sdb::get(&s.id).await.unwrap().unwrap().last_run, last);

        // A newer run replaces it; an unknown Schedule's run is dropped.
        assert!(answer("n1", &report(&s, 1_765_000_200, Some(0))).await.ok);
        let newer = sdb::get(&s.id).await.unwrap().unwrap().last_run;
        assert_eq!(newer.last_run_status.as_deref(), Some("success"));
        assert_eq!(newer.last_run_exit_code, Some(0));
        let unknown = sdb::Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            ..s.clone()
        };
        assert!(
            answer("n1", &report(&unknown, 1_765_000_300, Some(0)))
                .await
                .ok
        );

        // A report that does not parse stays with the node.
        assert!(!answer("n1", b"{}").await.ok);
    }

    /// A linked Schedule's reports join its Project schedule's history once each, in any order, next to a run by hand that
    /// is still open. A Schedule of the Instance's own adds none.
    #[laravel::test(app = crate::app::testing)]
    async fn reports_of_a_linked_schedule_join_the_project_history_once() {
        let own = schedule().await;
        let i = idb::get(own.instance_id.unwrap()).await.unwrap().unwrap();
        let definition = sdb::ProjectSchedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: i.project_id,
            name: "report".into(),
            environments: vec!["development".into()],
            target_kind: Default::default(),
            enabled: true,
            concurrency: Default::default(),
            spec: sdb::ProjectScheduleSpec {
                command: own.command.clone(),
                calendar: own.calendar.clone(),
                timeout_seconds: 60,
            },
            runs: Default::default(),
        };
        sdb::save_project_schedule(&definition, Utc::now())
            .await
            .unwrap();
        let linked = sdb::Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_schedule_id: Some(definition.id.clone()),
            name: "report".into(),
            ..own.clone()
        };
        sdb::save(&linked).await.unwrap();
        let at = 1_765_000_000;
        let time = |at| DateTime::from_timestamp(at, 0).unwrap();
        let manual = sdb::ProjectScheduleRun {
            id: uuid::Uuid::new_v4().to_string(),
            project_schedule_id: definition.id.clone(),
            trigger: sdb::RunTrigger::Manual,
            scheduled_for: None,
            idempotency_key: None,
            status: "running".into(),
            summary: None,
            error: None,
            error_code: None,
            schedule_id: Some(linked.id.clone()),
            operation_id: Some("op".into()),
            task_id: None,
            workflow_run_id: None,
            created_at: time(at),
            started_at: Some(time(at)),
            finished_at: None,
        };
        assert!(sdb::insert_project_schedule_run(&manual).await.unwrap());

        // The older run arrives last, and every report arrives twice.
        for (end, exit) in [(at, Some(0)), (at + 60, Some(2)), (at - 60, Some(0))] {
            for _ in 0..2 {
                assert!(answer("n1", &report(&linked, end, exit)).await.ok);
            }
        }
        assert!(answer("n1", &report(&own, at + 90, Some(0))).await.ok);
        assert!(answer("n2", &report(&linked, at + 90, Some(0))).await.ok);

        let runs = sdb::list_project_schedule_runs(&definition.id, None, 10)
            .await
            .unwrap();
        assert!(runs.contains(&manual), "the open run by hand is untouched");
        let reported: Vec<_> = runs.iter().filter(|run| **run != manual).collect();
        let seen: Vec<_> = reported
            .iter()
            .map(|run| (run.finished_at.unwrap().timestamp(), run.status.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (at + 60, "failed"),
                (at, "succeeded"),
                (at - 60, "succeeded")
            ]
        );
        for run in &reported {
            assert_eq!(run.trigger, sdb::RunTrigger::Scheduled);
            assert_eq!(run.schedule_id.as_ref(), Some(&linked.id));
            assert_eq!(run.operation_id, None);
        }
        let text = "The command ended with exit status 2 (exit-code).";
        assert_eq!(reported[0].error.as_deref(), Some(text));
        assert_eq!(reported[1].error, None);

        // Both records keep the newest end.
        let last = sdb::get(&linked.id).await.unwrap().unwrap().last_run;
        assert_eq!(last.last_run_at, Some(time(at + 60)));
        let shown = sdb::get_project_schedule(i.project_id, "report")
            .await
            .unwrap()
            .unwrap()
            .runs;
        assert_eq!(shown.last_run_at, Some(time(at + 60)));
        assert_eq!(shown.last_run_status.as_deref(), Some("failed"));
        let own = sdb::get(&own.id).await.unwrap().unwrap().last_run;
        assert_eq!(own.last_run_at, Some(time(at + 90)));

        // A Schedule being removed takes no run here either.
        sdb::set_state(&linked.id, sdb::status::REMOVING, None, Utc::now())
            .await
            .unwrap();
        assert!(answer("n1", &report(&linked, at + 120, Some(0))).await.ok);
        let after = sdb::list_project_schedule_runs(&definition.id, None, 10)
            .await
            .unwrap();
        assert_eq!(after, runs);
    }

    #[laravel::test(app = crate::app::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_schedule_run_reaches_the_database_before_the_ack(app: laravel::Application) {
        use crate::api::tests::state;
        use crate::nats_auth::tests::Live;
        let key = nkeys::KeyPair::new_user();
        let live = Live::start(&[("n1", &key)]).await;
        let node = live.node("n1", &key).await;
        let mut app_state = (*state(&app).await).clone();
        app_state.nats = live.hub.clone();
        app_state.subject_prefix = PREFIX.into();
        let sub = subscribe(&app_state).await.unwrap();
        let listener = laravel::task::spawn(receive(sub));

        let s = schedule().await;
        let msg = node
            .request(
                subject::schedule_runs(PREFIX, "n1"),
                report(&s, 1_765_000_000, Some(2)).into(),
            )
            .await
            .unwrap();
        assert!(
            serde_json::from_slice::<ScheduleRunReply>(&msg.payload)
                .unwrap()
                .ok
        );
        let persisted = sdb::get(&s.id).await.unwrap().unwrap().last_run;
        assert_eq!(persisted.last_run_exit_code, Some(2));
        assert_eq!(persisted.last_run_status.as_deref(), Some("error"));
        listener.abort();
    }
}
