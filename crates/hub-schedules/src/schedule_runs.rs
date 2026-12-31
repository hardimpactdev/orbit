//! Records each ended Schedule run a node reports on `<prefix>.agent.<node>.schedule_runs`, or over the message bus (Orbit's
//! `CompleteScheduleAction`, which took `POST /schedules/{id}/complete` from the old agent).
//!
//! Orbit's rules: only the Schedule's host node may report its runs, and a Schedule being removed takes none. A run is
//! recorded once: the node keeps its record until the Hub answers `ok`, so a run can arrive again.
//!
//! A run that the timer of a Schedule recorded from a Project schedule started also joins that Project schedule's history,
//! as `scheduled`. The end of a run started by hand adds none: `project:schedule:run` recorded it, and its `schedule.run`
//! Operation ends it. Nor does a report without a start and what started it, from an agent or a service that does not
//! record them yet.
//!
//! Every run counts once in the event counters ([`orbit_hub_core::db::counters`]), whatever started it.

use axum::body::Bytes;
use chrono::Utc;
use orbit_hub_core::asks::Failure;
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};
use orbit_proto::{
    ScheduleRun, ScheduleRunReply, ScheduleRunStatus, ScheduleRunTrigger, ask, subject,
};

use crate::{
    AppState,
    db::{counters, instances as idb, schedules as sdb},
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

/// Records the runs that come over the message bus from now on. As over NATS, only after Operation recovery.
pub fn answer_nodes(state: &AppState) {
    state
        .asks
        .on(ask::SCHEDULE_RUN, async |node: String, payload: Bytes| {
            Ok::<_, Failure>(answer(&node, &payload).await)
        });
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
    // Also a run older than the last one: runs kept while the Hub was away can arrive in any order.
    if s.status != sdb::status::REMOVING {
        counters::count_reported_run(&s.id, run).await?;
    }
    let (Some(started_at), Some(ScheduleRunTrigger::Timer)) = (run.started_at, run.trigger) else {
        return Ok(());
    };
    if s.status == sdb::status::REMOVING {
        return Ok(());
    }
    let succeeded = run.status == ScheduleRunStatus::Success;
    sdb::record_timer_run(&s, started_at, run.finished_at, succeeded, &summary(run)).await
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
        serde_json::to_vec(&run(s, None, at, exit)).unwrap()
    }

    /// A run that ended at `at`, with what started it and when, if the node says.
    fn run(
        s: &sdb::Schedule,
        started: Option<(ScheduleRunTrigger, i64)>,
        at: i64,
        exit: Option<i32>,
    ) -> ScheduleRun {
        ScheduleRun {
            instance_id: s.instance_id.map(i64::unsigned_abs),
            schedule_id: s.id.clone(),
            started_at: started.map(|(_, at)| DateTime::from_timestamp(at, 0).unwrap()),
            trigger: started.map(|(trigger, _)| trigger),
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
        }
    }

    /// The node tells a run until it has an answer, over whichever transport it is on by then.
    #[laravel::test(app = crate::app::testing)]
    async fn a_run_over_both_transports_is_recorded_once(app: laravel::Application) {
        let state = crate::api::tests::state(&app).await;
        answer_nodes(&state);
        let schedule = schedule().await;
        let host = idb::get(schedule.instance_id.unwrap()).await.unwrap();
        let host = host.unwrap().effective_worker_node().to_owned();
        crate::db::insert_node("other", "h2", &[], Utc::now())
            .await
            .unwrap();
        for node in [host.as_str(), "other"] {
            crate::db::set_nats_key(node, node).await.unwrap();
        }
        let ask = async |node: &str, payload: Vec<u8>| {
            let answer = state.asks.test_ask(ask::SCHEDULE_RUN, node, payload);
            let answer = answer.await.map_err(|refusal| refusal.code)?;
            Ok::<_, String>(String::from_utf8(answer.to_vec()).unwrap())
        };
        let taken = Ok(r#"{"ok":true}"#.to_owned());
        let last_run = async || {
            let schedule = sdb::get(&schedule.id).await.unwrap().unwrap();
            schedule.last_run.last_run_at.map(|at| at.timestamp())
        };
        let run = report(&schedule, 1_765_000_000, Some(0));
        assert_eq!(ask("other", run.clone()).await, taken);
        assert_eq!(last_run().await, None, "another node's Schedule");
        assert_eq!(ask(&host, run.clone()).await, taken);
        assert!(answer(&host, &run).await.ok);
        assert_eq!(last_run().await, Some(1_765_000_000));
        let malformed = ask(&host, b"synthetic-secret".to_vec()).await;
        assert_eq!(malformed.unwrap(), r#"{"ok":false}"#);
        let stranger = ask("stranger", run).await;
        assert_eq!(stranger.unwrap_err(), orbit_hub_core::asks::UNKNOWN_NODE);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_schedule_report_with_a_foreign_inbox_cannot_record_a_run(app: laravel::Application) {
        let state = crate::api::tests::state(&app).await;
        let schedule = schedule().await;
        let node = orbit_hub_core::testing::wire("n1").await;
        let message = orbit_hub_core::node_requests::test_message(
            subject::schedule_runs(PREFIX, &node),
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

    /// A `command` Project schedule, and the Schedule recorded from it on the Instance of `own`.
    async fn linked_to(own: &sdb::Schedule) -> (sdb::ProjectSchedule, sdb::Schedule) {
        let i = idb::get(own.instance_id.unwrap()).await.unwrap().unwrap();
        let definition = sdb::ProjectSchedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: i.project_id,
            name: "report".into(),
            environments: vec!["development".into()],
            target_kind: Default::default(),
            enabled: true,
            concurrency: Default::default(),
            spec: sdb::ProjectScheduleSpec::Command {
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
        (definition, linked)
    }

    /// The timer runs of a linked Schedule join its Project schedule's history once each, in any order, with their start and
    /// end. A run by hand keeps the one row its request made, however its report arrives, and a Schedule of the Instance's
    /// own adds none. Every report moves the Schedule's last run.
    #[laravel::test(app = crate::app::testing)]
    async fn timer_runs_of_a_linked_schedule_join_the_project_history_once() {
        use ScheduleRunTrigger::{Manual, Timer};
        let own = schedule().await;
        let (definition, linked) = linked_to(&own).await;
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
            workflow: None,
        };
        assert!(sdb::insert_project_schedule_run(&manual).await.unwrap());

        // Every report arrives twice and the oldest last. The timer fired again as the first run by hand ended.
        let send = async |s: &sdb::Schedule, started, end, exit| {
            let payload = serde_json::to_vec(&run(s, started, end, exit)).unwrap();
            for _ in 0..2 {
                assert!(answer("n1", &payload).await.ok);
            }
        };
        for (started, end, exit) in [
            (Some((Manual, at)), at + 60, Some(0)),
            (Some((Timer, at + 60)), at + 360, Some(2)),
            (Some((Timer, at - 600)), at - 300, Some(0)),
            (Some((Manual, at + 400)), at + 420, Some(1)),
            (None, at + 430, Some(0)),
        ] {
            send(&linked, started, end, exit).await;
        }
        send(&own, Some((Timer, at)), at + 90, Some(0)).await;
        let foreign = run(&linked, Some((Timer, at + 80)), at + 90, Some(0));
        let foreign = serde_json::to_vec(&foreign).unwrap();
        assert!(answer("n2", &foreign).await.ok);

        let runs = sdb::list_project_schedule_runs(&definition.id, None, 10)
            .await
            .unwrap();
        assert_eq!(runs.len(), 3, "{runs:?}");
        assert_eq!(runs[1], manual, "the run by hand is its Operation's to end");
        for (run, started, ended, status) in [
            (&runs[0], at + 60, at + 360, "failed"),
            (&runs[2], at - 600, at - 300, "succeeded"),
        ] {
            assert_eq!(run.trigger, sdb::RunTrigger::Scheduled);
            assert_eq!(run.schedule_id.as_ref(), Some(&linked.id));
            assert_eq!(run.operation_id, None);
            assert_eq!(run.started_at, Some(time(started)));
            assert_eq!(run.finished_at, Some(time(ended)));
            assert_eq!(run.status, status);
        }
        let text = "The command ended with exit status 2 (exit-code).";
        assert_eq!(runs[0].error.as_deref(), Some(text));
        assert_eq!(runs[2].error, None);

        // The Schedule keeps the newest end of any run, the Project schedule that of its own history.
        let last = sdb::get(&linked.id).await.unwrap().unwrap().last_run;
        assert_eq!(last.last_run_at, Some(time(at + 430)));
        let shown = sdb::get_project_schedule(definition.project_id, "report")
            .await
            .unwrap()
            .unwrap()
            .runs;
        assert_eq!(shown.last_run_at, Some(time(at + 360)));
        assert_eq!(shown.last_run_status.as_deref(), Some("failed"));
        let own = sdb::get(&own.id).await.unwrap().unwrap().last_run;
        assert_eq!(own.last_run_at, Some(time(at + 90)));

        // All of them count for the Schedule the node named, and none for the Project schedule.
        assert_eq!(counted(&linked.id).await, (results(3, 2), 4, 680_000));
        assert_eq!(counted(&definition.id).await.0, results(0, 0));

        // A Schedule being removed takes no run here either.
        sdb::set_state(&linked.id, sdb::status::REMOVING, None, Utc::now())
            .await
            .unwrap();
        send(&linked, Some((Timer, at + 500)), at + 520, Some(0)).await;
        let after = sdb::list_project_schedule_runs(&definition.id, None, 10)
            .await
            .unwrap();
        assert_eq!(after, runs);
    }

    /// What the event counters hold of `schedule`: its runs by status, and how many had a duration with their sum.
    async fn counted(schedule: &str) -> (Vec<(String, u64)>, u64, u64) {
        let all = counters::read().await.unwrap();
        let runs = all.schedule_runs.into_iter();
        let runs = runs.filter(|one| one.labels[0] == schedule && one.value > 0);
        let runs = runs.map(|one| (one.labels[1].clone(), one.value)).collect();
        let mut durations = all.schedule_durations.iter();
        let own = durations.find(|one| one.labels[0] == schedule);
        let (observed, sum) =
            own.map_or((0, 0), |one| (*one.cumulative.last().unwrap(), one.sum_ms));
        (runs, observed, sum)
    }

    fn results(succeeded: u64, failed: u64) -> Vec<(String, u64)> {
        let all = [("failed", failed), ("succeeded", succeeded)];
        let all = all.into_iter().filter(|(_, count)| *count > 0);
        all.map(|(status, count)| (status.to_owned(), count))
            .collect()
    }

    /// Runs by the timer and by hand count once each with their result and time, in whatever order and however often the
    /// node reports them. One without a known start has no time.
    #[laravel::test(app = crate::app::testing)]
    async fn every_reported_run_counts_once_in_any_order() {
        use ScheduleRunTrigger::{Manual, Timer};
        let s = schedule().await;
        let at = 1_765_000_000;
        let reports = [
            run(&s, Some((Timer, at)), at + 60, Some(0)),
            // Older than the last run, which alone the Schedule keeps.
            run(&s, Some((Timer, at - 100)), at - 90, Some(2)),
            // By hand, and it ended in the same second as the first.
            run(&s, Some((Manual, at + 30)), at + 60, Some(0)),
            run(&s, None, at - 600, Some(0)),
        ];
        for _ in 0..2 {
            for report in &reports {
                let report = serde_json::to_vec(report).unwrap();
                assert!(answer("n1", &report).await.ok);
                // A node that does not host it counts nothing.
                assert!(answer("n2", &report).await.ok);
            }
        }
        assert_eq!(counted(&s.id).await, (results(3, 1), 3, 100_000));

        // What the Hub remembers is a week. An end from before that is in doubt, so it does not count.
        let week = counters::REPORTS_KEPT.num_seconds();
        let newest = run(&s, Some((Timer, at + week)), at + week, Some(0));
        for (report, counts) in [
            (&newest, 4),
            (&reports[1], 4),
            (&reports[0], 4),
            (&run(&s, None, at + 1, Some(0)), 5),
        ] {
            let report = serde_json::to_vec(report).unwrap();
            assert!(answer("n1", &report).await.ok);
            assert_eq!(counted(&s.id).await.0, results(counts, 1));
        }
        let kept =
            crate::db::sql("SELECT count(*) FROM counted_schedule_runs WHERE finished_at < ?1");
        let kept = kept.unwrap().bind(at * 1000).scalar::<i64>();
        assert_eq!(kept.await.unwrap(), Some(0));

        // A Schedule being removed takes no run, and its series stay.
        sdb::set_state(&s.id, sdb::status::REMOVING, None, Utc::now())
            .await
            .unwrap();
        let late = run(&s, None, at + week + 60, Some(0));
        let late = serde_json::to_vec(&late).unwrap();
        assert!(answer("n1", &late).await.ok);
        sdb::delete(&s.id).await.unwrap();
        assert_eq!(counted(&s.id).await.0, results(5, 1));
        let kept = crate::db::sql("SELECT count(*) FROM counted_schedule_runs");
        let kept = kept.unwrap().scalar::<i64>();
        assert_eq!(kept.await.unwrap(), Some(0));
    }

    /// The limit of what the Hub remembers: of a node that was away for more than a week and reports a newer run first, the
    /// older one is recorded in the Project schedule's history, and is not counted.
    #[laravel::test(app = crate::app::testing)]
    async fn a_run_reported_a_week_after_a_newer_one_is_in_the_history_and_not_counted() {
        use ScheduleRunTrigger::Timer;
        let (definition, s) = linked_to(&schedule().await).await;
        let at = 1_765_000_000;
        let week = counters::REPORTS_KEPT.num_seconds();
        let newer = run(&s, Some((Timer, at)), at + 60, Some(0));
        let oldest_counted = run(&s, Some((Timer, at - week)), at + 60 - week, Some(0));
        let too_old = run(&s, Some((Timer, at - week - 60)), at + 59 - week, Some(2));
        for _ in 0..2 {
            for report in [&newer, &oldest_counted, &too_old] {
                let report = serde_json::to_vec(report).unwrap();
                assert!(answer("n1", &report).await.ok);
            }
        }
        assert_eq!(counted(&s.id).await, (results(2, 0), 2, 120_000));
        let runs = sdb::list_project_schedule_runs(&definition.id, None, 10)
            .await
            .unwrap();
        let ended: Vec<_> = runs
            .iter()
            .map(|run| (run.finished_at, run.status.as_str()))
            .collect();
        let expected = [
            (Some(newer.finished_at), "succeeded"),
            (Some(oldest_counted.finished_at), "succeeded"),
            (Some(too_old.finished_at), "failed"),
        ];
        assert_eq!(ended, expected);
    }

    /// The Hub answers `ok: false` when it cannot count a run, records nothing, and counts it when it comes again.
    #[laravel::test(app = crate::app::testing)]
    async fn a_report_that_cannot_be_counted_is_not_recorded_and_counts_later() {
        let s = schedule().await;
        let report = report(&s, 1_765_000_000, Some(0));
        let refuse =
            "CREATE TRIGGER refused BEFORE INSERT ON counters WHEN NEW.series = 'schedule_runs'
             BEGIN SELECT RAISE(ABORT, 'full'); END";
        let statement = async |sql| crate::db::sql(sql).unwrap().statement().await.unwrap();
        statement(refuse).await;
        assert!(!answer("n1", &report).await.ok);
        let last = sdb::get(&s.id).await.unwrap().unwrap().last_run;
        assert_eq!(last, sdb::LastRun::default());
        statement("DROP TRIGGER refused").await;
        assert!(answer("n1", &report).await.ok);
        assert_eq!(counted(&s.id).await, (results(1, 0), 0, 0));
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
        // An agent from before the identities, which reports under its node's name.
        crate::db::node_wire::test_legacy("n1", None).await;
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
