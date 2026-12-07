//! Records each ended Schedule run a node reports on `<prefix>.agent.<node>.schedule_runs` (Orbit's
//! `CompleteScheduleAction`, which took `POST /schedules/{id}/complete` from the old agent).
//!
//! Orbit's rules: only the Schedule's host node may report its runs, and a Schedule being removed takes none. A run is
//! recorded once: the node keeps its record until the Gateway answers `ok`, so a run can arrive again.

use chrono::Utc;
use futures::StreamExt;
use orbit_proto::{ScheduleRun, ScheduleRunReply, subject};

use crate::{
    AppState,
    db::{instances as idb, schedules as sdb},
};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let prefix = state.subject_prefix.clone();
    let mut sub = state
        .nats
        .subscribe(subject::schedule_runs_all(&prefix))
        .await?;
    while let Some(msg) = sub.next().await {
        let Some(reply) = msg.reply.clone() else {
            continue;
        };
        let answer = answer(&prefix, &msg.subject, &msg.payload).await;
        let payload = serde_json::to_vec(&answer)?;
        if let Err(err) = state.nats.publish(reply, payload.into()).await {
            tracing::warn!(%err, "answer a Schedule run report");
        }
    }
    anyhow::bail!("Schedule run subscription ended")
}

/// The answer to one report: `ok` once the run is recorded, or when it can never be recorded (an unknown Schedule,
/// another node's Schedule). A report that does not parse or a database failure answers `ok: false`, so the node keeps
/// the run and sends it again.
pub async fn answer(prefix: &str, subject: &str, payload: &[u8]) -> ScheduleRunReply {
    let Some(node) = subject::schedule_runs_node(prefix, subject) else {
        return ScheduleRunReply { ok: false };
    };
    let run: ScheduleRun = match serde_json::from_slice(payload) {
        Ok(run) => run,
        Err(err) => {
            tracing::warn!(%node, %err, "bad Schedule run report");
            return ScheduleRunReply { ok: false };
        }
    };
    match record(node, &run).await {
        Ok(()) => ScheduleRunReply { ok: true },
        Err(err) => {
            tracing::error!(%node, schedule = %run.schedule_id, %err, "record Schedule run");
            ScheduleRunReply { ok: false }
        }
    }
}

async fn record(node: &str, run: &ScheduleRun) -> laravel::Result<()> {
    let Some(s) = sdb::get(&run.schedule_id).await? else {
        tracing::debug!(%node, schedule = %run.schedule_id, "run of an unknown Schedule dropped");
        return Ok(());
    };
    let authorized = match (s.instance_id, &s.node) {
        (Some(iid), _) => {
            let host = idb::get(iid).await?.map(|i| i.node);
            i64::try_from(run.instance_id).ok() == Some(iid) && host.as_deref() == Some(node)
        }
        (None, Some(owner)) => run.instance_id == 0 && owner == node,
        (None, None) => false,
    };
    if !authorized {
        tracing::warn!(%node, schedule = %s.id, "a node that does not host the Schedule reported its run");
        return Ok(());
    }
    if !matches!(
        run.timer_state.as_str(),
        sdb::desired::ENABLED | sdb::desired::DISABLED
    ) {
        return Err(laravel::Error::msg(
            "the timer state is enabled or disabled",
        ));
    }
    let last = sdb::LastRun {
        last_run_at: Some(run.finished_at),
        last_run_status: Some(run.status.as_str().to_owned()),
        last_run_exit_code: run.exit_code.map(i64::from),
        timer_state: Some(run.timer_state.clone()),
    };
    sdb::record_run(&s.id, &last, Utc::now()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use orbit_proto::ScheduleRunStatus;

    use super::*;
    use crate::db::schedules::tests::instance;

    const PREFIX: &str = "omega";

    async fn schedule() -> sdb::Schedule {
        let i = instance(crate::db::instances::tests::project("shop").await).await;
        let now = Utc::now();
        let s = sdb::Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            instance_id: Some(i),
            node: None,
            project_schedule_id: None,
            name: "scheduler".into(),
            calendar: "minutely".into(),
            command: "php artisan schedule:run".into(),
            timeout_seconds: 60,
            desired_timer_state: sdb::desired::ENABLED.into(),
            status: sdb::status::ACTIVE.into(),
            failed_step: None,
            error_code: None,
            working_directory: None,
            user: None,
            replaced_timer: None,
            created_at: now,
            updated_at: now,
            last_run: sdb::LastRun::default(),
        };
        sdb::save(&s).await.unwrap();
        s
    }

    fn report(s: &sdb::Schedule, at: i64, exit: Option<i32>) -> Vec<u8> {
        serde_json::to_vec(&ScheduleRun {
            instance_id: s.instance_id.unwrap_or(0) as u64,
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
            timer_state: "enabled".into(),
        })
        .unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn the_host_node_records_a_run_and_others_do_not() {
        let s = schedule().await;
        let own = subject::schedule_runs(PREFIX, "n1");
        assert!(
            answer(PREFIX, &own, &report(&s, 1_765_000_000, Some(2)))
                .await
                .ok
        );
        let last = sdb::get(&s.id).await.unwrap().unwrap().last_run;
        assert_eq!(last.last_run_at.unwrap().timestamp(), 1_765_000_000);
        assert_eq!(last.last_run_status.as_deref(), Some("error"));
        assert_eq!(last.last_run_exit_code, Some(2));
        assert_eq!(last.timer_state.as_deref(), Some("enabled"));

        // Another node's report is answered, so it stops, and changes nothing.
        let other = subject::schedule_runs(PREFIX, "n2");
        assert!(
            answer(PREFIX, &other, &report(&s, 1_765_000_100, Some(0)))
                .await
                .ok
        );
        assert_eq!(sdb::get(&s.id).await.unwrap().unwrap().last_run, last);

        // A newer run replaces it; an unknown Schedule's run is dropped.
        assert!(
            answer(PREFIX, &own, &report(&s, 1_765_000_200, Some(0)))
                .await
                .ok
        );
        let newer = sdb::get(&s.id).await.unwrap().unwrap().last_run;
        assert_eq!(newer.last_run_status.as_deref(), Some("success"));
        assert_eq!(newer.last_run_exit_code, Some(0));
        let unknown = sdb::Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            ..s.clone()
        };
        assert!(
            answer(PREFIX, &own, &report(&unknown, 1_765_000_300, Some(0)))
                .await
                .ok
        );

        // A report that does not parse stays with the node.
        assert!(!answer(PREFIX, &own, b"{}").await.ok);
        assert!(
            !answer(PREFIX, "omega.agent.n1.state", &report(&s, 1, Some(0)))
                .await
                .ok
        );
    }
}
