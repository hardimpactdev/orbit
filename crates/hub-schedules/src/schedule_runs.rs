//! Records each ended Schedule run a node reports ([`ask::SCHEDULE_RUN`]; Orbit's
//! `CompleteScheduleAction`, which took `POST /schedules/{id}/complete` from the old agent).
//!
//! Orbit's rules: only the Schedule's host node may report its runs, and a Schedule being removed takes none. A run is
//! recorded once: the node keeps its record until the Hub answers `ok`, so a run can arrive again.

use chrono::Utc;
use orbit_hub_core::asks::Failure;
use orbit_proto::{ScheduleRun, ScheduleRunReply, ask};

use crate::{
    AppState,
    db::{instances as idb, schedules as sdb},
};

/// Records the nodes' runs from now on.
pub fn answer_nodes(state: &AppState) {
    state.asks.on(
        ask::SCHEDULE_RUN,
        async |node: String, payload: bytes::Bytes| Ok::<_, Failure>(answer(&node, &payload).await),
    );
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use orbit_proto::ScheduleRunStatus;

    use super::*;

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
}
