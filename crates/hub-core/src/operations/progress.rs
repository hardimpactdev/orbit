//! The phase progress of running Operations. Agents report each phase of a whole action on
//! `<prefix>.agent.<node>.progress`, or over the message bus ([`ask::PROGRESS`]); the Hub keeps the latest state of each phase per Operation, in the order the
//! phases started, and `GET /operations/{id}` shows it. Reports are plain NATS: a lost one changes nothing, as the receipt
//! names every phase again.
//!
//! A report that comes a second time changes nothing and tells no client: one that says what the Hub holds already, and one
//! that came over the other transport before, which may be older than what the Hub holds.

use chrono::Utc;
use futures::StreamExt;
use orbit_hub_shared_operations::ProgressPhase;
use orbit_proto::{Progress, ask, subject};
use uuid::Uuid;

use crate::{
    AppState,
    asks::{self, Failure, Report},
    db::{self, Result, sql, ts},
    presence::Transport,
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
        if let Err(err) = record_once(&state, node, &p, Transport::Nats).await {
            tracing::error!(%err, order = %p.order, "store progress");
        }
    }
    anyhow::bail!("progress subscription ended")
}

/// Takes the nodes' reports over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    let app = state.clone();
    state.asks.on(ask::PROGRESS, move |node: String, payload| {
        let state = app.clone();
        async move {
            let report: Progress = asks::read(&payload)?;
            record_once(&state, &node, &report, Transport::Bus).await?;
            Ok::<_, Failure>(())
        }
    });
}

/// [`record`], unless the report came over the other transport before.
async fn record_once(state: &AppState, node: &str, p: &Progress, via: Transport) -> Result<bool> {
    let report = Report::of(node, p);
    if state.progress_copies.came_over_other(&report, via) {
        return Ok(false);
    }
    let taken = record(node, p).await?;
    state.progress_copies.take(report, via);
    Ok(taken)
}

/// Stores one report of a running Operation on `node`. Answers whether it changed anything: a report for another node's
/// Operation, or one that ended, is ignored, and so is one that says what is stored.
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
         WHERE EXISTS (SELECT 1 FROM operations WHERE id = ?1 AND node = ?6 AND status = 'running')
         ON CONFLICT (operation_id, phase) DO UPDATE SET state = excluded.state, seconds = excluded.seconds,
             updated_at = excluded.updated_at
         WHERE state IS NOT excluded.state OR seconds IS NOT excluded.seconds")?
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

    /// A node on both transports tells each phase twice, in any order between the two. The Hub keeps the newest, and clients
    /// hear of each change once.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_report_that_comes_over_both_transports_counts_once(app: laravel::Application) {
        use crate::asks::{INVALID, UNKNOWN_NODE};
        use Transport::{Bus, Nats};
        let state = (*crate::testing::state(&app).await).clone();
        for node in ["n1", "n2"] {
            db::insert_node(node, node, &[], Utc::now()).await.unwrap();
            db::set_nats_key(node, node).await.unwrap();
        }
        let op = operations::record("n1", "instance.create", json!({}))
            .await
            .unwrap();
        let order = format!("{}.0", op.id);
        answer_nodes(&state);
        let tell = async |node: &str, p: &Progress, via: Transport| match via {
            Nats => drop(record_once(&state, node, p, Nats).await.unwrap()),
            Bus => {
                let payload = serde_json::to_vec(p).unwrap();
                let answer = state.asks.test_ask(ask::PROGRESS, node, payload).await;
                assert_eq!(answer.unwrap(), "null");
            }
        };
        let shown = async || {
            let phases = list(op.id).await.unwrap();
            let phases = phases.into_iter().map(|p| json!(p));
            let phases = phases.map(|p| format!("{} {}", p["phase"], p["state"]).replace('"', ""));
            phases.collect::<Vec<_>>()
        };
        let events = async || crate::realtime::drain(&state, |_, _| std::future::ready(true)).await;
        events().await;
        for (first, second, phase) in [(Nats, Bus, "container"), (Bus, Nats, "database")] {
            let [running, done] = ["running", "done"].map(|state| report(&order, phase, state));
            let finished = format!("{phase} done");
            tell("n1", &running, first).await;
            tell("n1", &done, first).await;
            // The one that is behind says nothing new, and does not start the phase again.
            tell("n1", &running, second).await;
            assert_eq!(shown().await.last(), Some(&finished));
            tell("n1", &done, second).await;
            // Its answer was lost.
            tell("n1", &done, Bus).await;
            assert_eq!(shown().await.last(), Some(&finished));
            assert_eq!(events().await, 2, "one for each change");
        }
        let next = report(&order, "checkout", "running");
        tell("n2", &next, Bus).await;
        assert_eq!(shown().await.len(), 2, "it is another node's");
        tell("n1", &next, Bus).await;
        assert_eq!(shown().await.last().unwrap(), "checkout running");

        for (node, code) in [("n1", INVALID), ("stranger", UNKNOWN_NODE)] {
            let refused = state.asks.test_ask(ask::PROGRESS, node, "synthetic-secret");
            let refused = refused.await.unwrap_err();
            assert_eq!(refused.code, code);
            assert!(!refused.message.contains("synthetic-secret"));
        }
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
