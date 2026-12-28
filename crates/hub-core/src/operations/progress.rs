//! The phase progress of running Operations. Agents report each phase of a whole action on
//! `<prefix>.agent.<node>.progress`; the Hub keeps the latest state of each phase per Operation, in the order the
//! phases started, and `GET /operations/{id}` shows it. Reports are plain NATS: a lost one changes nothing, as the receipt
//! names every phase again.

use chrono::Utc;
use futures::StreamExt;
use orbit_hub_shared_operations::ProgressPhase;
use orbit_proto::{Progress, subject};
use uuid::Uuid;

use crate::{
    AppState,
    db::{self, Result, sql, ts},
};

/// Records reports until the subscription ends.
pub async fn run(state: AppState) -> anyhow::Result<()> {
    let mut sub = state
        .nats
        .subscribe(subject::progress_all(&state.subject_prefix))
        .await?;
    state.nats.flush().await?;
    while let Some(msg) = sub.next().await {
        let Some(node) = subject::progress_node(&state.subject_prefix, &msg.subject) else {
            continue;
        };
        let Ok(p) = serde_json::from_slice::<Progress>(&msg.payload) else {
            tracing::warn!(subject = %msg.subject, "bad progress report");
            continue;
        };
        if let Err(err) = record(node, &p).await {
            tracing::error!(%err, order = %p.order, "store progress");
        }
    }
    anyhow::bail!("progress subscription ended")
}

/// Stores one report of a running Operation on `node`. Answers whether it was taken: a report for another node's
/// Operation, or one that ended, is ignored.
pub async fn record(node: &str, p: &Progress) -> Result<bool> {
    let Some(id) = p
        .order
        .split('.')
        .next()
        .and_then(|id| id.parse::<Uuid>().ok())
    else {
        return Ok(false);
    };
    let fits = |s: &str| (1..=96).contains(&s.len()) && !s.bytes().any(|b| b.is_ascii_control());
    // A state the shared contract does not name yet is kept too: `operation:show` answers it as reported.
    if !fits(&p.phase) || !fits(&p.state) {
        return Ok(false);
    }
    db::transaction(async |_| {
        let changed = sql("INSERT INTO operation_progress (operation_id, position, phase, state, seconds, updated_at)
         SELECT ?1, (SELECT COUNT(*) FROM operation_progress WHERE operation_id = ?1), ?2, ?3, ?4, ?5
         WHERE EXISTS (SELECT 1 FROM operations WHERE id = ?1 AND node IN ((SELECT id FROM nodes WHERE name = ?6), ?6) AND status = 'running')
         ON CONFLICT (operation_id, phase) DO UPDATE SET state = excluded.state, seconds = excluded.seconds,
             updated_at = excluded.updated_at")?
        .bind(id.to_string())
        .bind(&p.phase)
        .bind(&p.state)
        .bind(p.seconds)
        .bind(ts(Utc::now()))
        .bind(node)
        .update()
        .await?;
        if changed != 0 {
            crate::realtime::updated(crate::realtime::Record::Operation(id)).await?;
        }
        Ok(changed != 0)
    })
    .await
}

/// The Operation's phases in the order they started, with the state each last reported.
pub async fn list(id: Uuid) -> Result<Vec<ProgressPhase>> {
    sql("SELECT phase, state, seconds FROM operation_progress WHERE operation_id = ?1 ORDER BY position")?
        .bind(id.to_string())
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(ProgressPhase {
                phase: r.try_get(0)?,
                state: r.try_get(1)?,
                seconds: r.try_get(2)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::db::Status;
    use crate::operations;

    fn report(order: &str, phase: &str, state: &str) -> Progress {
        Progress {
            order: order.into(),
            phase: phase.into(),
            state: state.into(),
            seconds: Some(1.5),
            detail: None,
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn reports_of_a_running_operation_on_its_node_are_kept_in_order() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let op = operations::record("n1", "instance.create", json!({}))
            .await
            .unwrap();
        let order = format!("{}.0", op.id);
        assert!(
            record("n1", &report(&order, "container", "running"))
                .await
                .unwrap()
        );
        assert!(
            record("n1", &report(&order, "checkout", "running"))
                .await
                .unwrap()
        );
        assert!(
            record("n1", &report(&order, "container", "done"))
                .await
                .unwrap()
        );
        // Another node's report, or a bad order id, is ignored.
        assert!(
            !record("n2", &report(&order, "steps", "running"))
                .await
                .unwrap()
        );
        assert!(
            !record("n1", &report("nope.0", "steps", "running"))
                .await
                .unwrap()
        );
        let phases = list(op.id).await.unwrap();
        assert_eq!(
            json!(phases),
            json!([
                {"phase": "container", "state": "done", "seconds": 1.5},
                {"phase": "checkout", "state": "running", "seconds": 1.5},
            ])
        );
    }

    /// A finished Operation keeps no `running` phase, even one whose end the agent never reported: it takes `done` when
    /// the Operation succeeded and `interrupted` when it failed. A phase that reported its end keeps it, and reports
    /// after the end are ignored.
    #[laravel::test(app = crate::testing::testing)]
    async fn finishing_an_operation_settles_its_running_phases() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        for (status, settled) in [(Status::Failed, "interrupted"), (Status::Succeeded, "done")] {
            let mut op = operations::record("n1", "instance.deploy", json!({}))
                .await
                .unwrap();
            let order = format!("{}.0", op.id);
            for (phase, state) in [
                ("checkout", "done"),
                ("step:composer", "failed"),
                ("steps", "running"),
                ("step:migrate", "running"),
            ] {
                assert!(record("n1", &report(&order, phase, state)).await.unwrap());
            }
            op.status = status;
            op.finished_at = Some(Utc::now());
            db::finish_operation(&op).await.unwrap();
            assert!(
                !record("n1", &report(&order, "step:migrate", "running"))
                    .await
                    .unwrap()
            );
            let states: Vec<_> = list(op.id)
                .await
                .unwrap()
                .into_iter()
                .map(|p| (json!(p.phase), json!(p.state)))
                .collect();
            assert_eq!(
                states,
                [
                    (json!("checkout"), json!("done")),
                    (json!("step:composer"), json!("failed")),
                    (json!("steps"), json!(settled)),
                    (json!("step:migrate"), json!(settled)),
                ]
            );
        }
    }
}
