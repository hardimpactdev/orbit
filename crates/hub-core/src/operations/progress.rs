//! The phase progress of running Operations. Agents report each phase of a whole action on
//! `<prefix>.agent.<node>.progress`, or over the message bus ([`ask::PROGRESS`]); the Hub keeps the latest state of each phase per Operation, in the order the
//! phases started, and `GET /operations/{id}` shows it. Reports are plain NATS: a lost one changes nothing, as the receipt
//! names every phase again.
//!
//! A report can come again: over the other transport, or because its answer was lost. It then changes nothing and tells no
//! client, however late it is. Within one order a phase that ended does not run again, and an order whose phase another order
//! reported since says nothing more about it. The records hold what that takes, so a restart of the Hub forgets none of it.

use chrono::Utc;
use futures::StreamExt;
use orbit_hub_shared_operations::ProgressPhase;
use orbit_proto::{Progress, ask, subject};
use uuid::Uuid;

use crate::{
    AppState,
    asks::{self, Failure},
    db::{self, Result, sql, ts},
};

/// The state of a phase that has not ended.
const RUNNING: &str = "running";
/// How many orders the Hub remembers for one phase.
const ORDERS: usize = 64;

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
        let recorded = async {
            match db::node_wire::named(node).await? {
                Some(node) => record(&node.name, &p).await.map(drop),
                None => Ok(()),
            }
        };
        if let Err(err) = recorded.await {
            tracing::error!(%err, order = %p.order, "store progress");
        }
    }
    anyhow::bail!("progress subscription ended")
}

/// Takes the nodes' reports over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    let answer = async |node: String, payload: axum::body::Bytes| {
        let report: Progress = asks::read(&payload)?;
        record(&node, &report).await?;
        Ok::<_, Failure>(())
    };
    state.asks.on(ask::PROGRESS, answer);
}

/// What the Hub holds of one phase.
struct Phase {
    state: String,
    seconds: Option<f64>,
    /// Which orders reported it, the newest last.
    orders: Vec<String>,
}

impl Phase {
    /// The orders of the phase once it is as `p` says; none when `p` changes nothing.
    fn after(mut self, p: &Progress) -> Option<Vec<String>> {
        if self.orders.last() == Some(&p.order) {
            let runs_again = p.state == RUNNING && self.state != RUNNING;
            let same = p.state == self.state && p.seconds == self.seconds;
            return (!runs_again && !same).then_some(self.orders);
        }
        // Another order goes on with the phase since.
        if self.orders.contains(&p.order) {
            return None;
        }
        self.orders.push(p.order.clone());
        let excess = self.orders.len().saturating_sub(ORDERS);
        self.orders.drain(..excess);
        Some(self.orders)
    }
}

/// Stores one report of a running Operation on `node`. Answers whether it changed anything: a report for another node's
/// Operation, or one that ended, is ignored, and so is one that comes again.
pub async fn record(node: &str, p: &Progress) -> Result<bool> {
    let Some(id) = p
        .order
        .split('.')
        .next()
        .and_then(|id| id.parse::<Uuid>().ok())
    else {
        return Ok(false);
    };
    let fits = |s: &str, longest: usize| {
        (1..=longest).contains(&s.len()) && !s.bytes().any(|b| b.is_ascii_control())
    };
    // A state the shared contract does not name yet is kept too: `operation:show` answers it as reported.
    if !fits(&p.phase, 96) || !fits(&p.state, 96) || !fits(&p.order, 128) {
        return Ok(false);
    }
    db::transaction(async |_| {
        let held = sql(
            "SELECT p.state, p.seconds, p.orders FROM operations o
             LEFT JOIN operation_progress p ON p.operation_id = o.id AND p.phase = ?3
             WHERE o.id = ?1 AND o.node IN ((SELECT id FROM nodes WHERE name = ?2), ?2) AND o.status = 'running'",
        )?
        .bind(id.to_string())
        .bind(node)
        .bind(&p.phase)
        .select_one()
        .await?;
        let Some(held) = held else {
            return Ok(false);
        };
        let orders = match held.try_get::<Option<String>>(0)? {
            None => Some(vec![p.order.clone()]),
            Some(state) => {
                let orders: Option<String> = held.try_get(2)?;
                let phase = Phase {
                    state,
                    seconds: held.try_get(1)?,
                    // A phase from before the Hub noted its orders has none.
                    orders: orders
                        .and_then(|orders| serde_json::from_str(&orders).ok())
                        .unwrap_or_default(),
                };
                phase.after(p)
            }
        };
        let Some(orders) = orders else {
            return Ok(false);
        };
        sql("INSERT INTO operation_progress (operation_id, position, phase, state, seconds, updated_at, orders)
         SELECT ?1, (SELECT COUNT(*) FROM operation_progress WHERE operation_id = ?1), ?2, ?3, ?4, ?5, ?6
         WHERE true
         ON CONFLICT (operation_id, phase) DO UPDATE SET state = excluded.state, seconds = excluded.seconds,
             updated_at = excluded.updated_at, orders = excluded.orders")?
        .bind(id.to_string())
        .bind(&p.phase)
        .bind(&p.state)
        .bind(p.seconds)
        .bind(ts(Utc::now()))
        .bind(db::json_list(&orders)?)
        .update()
        .await?;
        crate::realtime::updated(crate::realtime::Record::Operation(id)).await?;
        Ok(true)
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
    use laravel::crypt::{Cipher, Encrypter};
    use laravel::db::{__Migration, __Step, __StepFuture, AssertSqlSafe, Migrations, Transaction};
    use laravel_database::db::migrations::{MigrationsInternals as _, Migrator};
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

    /// A report comes again, over either transport and at any time while the Operation runs. A phase that ended keeps its state
    /// and time, and nobody hears of it twice. Another order of the Operation can go through the same phase.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_report_that_comes_again_changes_nothing_however_late(app: laravel::Application) {
        use crate::asks::{INVALID, UNKNOWN_NODE};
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
        // Over NATS and over the bus.
        let tell = async |node: &str, p: &Progress, bus: bool| {
            if bus {
                let payload = serde_json::to_vec(p).unwrap();
                let answer = state.asks.test_ask(ask::PROGRESS, node, payload).await;
                assert_eq!(answer.unwrap(), "null");
            } else {
                record(node, p).await.unwrap();
            }
        };
        let shown = async |phase: &str| {
            let phases = json!(list(op.id).await.unwrap());
            let phases = phases.as_array().unwrap().clone();
            let phase = phases.into_iter().find(|p| p["phase"] == phase);
            phase.map(|p| {
                (
                    p["state"].as_str().unwrap().to_owned(),
                    p["seconds"].as_f64(),
                )
            })
        };
        let events = async || crate::realtime::drain(&state, |_, _| std::future::ready(true)).await;
        let started = |order: &str, phase: &str| Progress {
            seconds: None,
            ..report(order, phase, RUNNING)
        };
        events().await;
        let done = Some(("done".to_owned(), Some(1.5)));
        for (phase, first, second) in [
            ("both", false, true),
            ("and back", true, false),
            ("nats", false, false),
            ("bus", true, true),
        ] {
            let (running, ended) = (started(&order, phase), report(&order, phase, "done"));
            tell("n1", &running, first).await;
            tell("n1", &running, second).await;
            assert_eq!(events().await, 1, "{phase}");
            tell("n1", &ended, first).await;
            assert_eq!(events().await, 1, "{phase}");
            for again in [&running, &ended, &running] {
                tell("n1", again, second).await;
                assert_eq!(shown(phase).await, done, "{phase}");
            }
            assert_eq!(events().await, 0, "{phase}");
        }

        // Much later, and to a Hub that restarted: it holds none of this in memory.
        for n in 0..1100 {
            let other = report(&format!("{}.0", Uuid::new_v4()), &n.to_string(), "done");
            assert!(!record("n1", &other).await.unwrap());
        }
        for bus in [false, true] {
            tell("n1", &started(&order, "bus"), bus).await;
            assert_eq!(shown("bus").await, done);
        }
        assert_eq!(events().await, 0);

        // The next order goes through the phase again, and the one before says nothing about that.
        let next = format!("{}.1", op.id);
        tell("n1", &started(&next, "bus"), true).await;
        assert_eq!(events().await, 1);
        for late in [started(&order, "bus"), report(&order, "bus", "done")] {
            tell("n1", &late, true).await;
            assert_eq!(shown("bus").await, Some(("running".into(), None)));
        }
        assert_eq!(events().await, 0);
        tell("n1", &report(&next, "bus", "failed"), false).await;
        assert_eq!(shown("bus").await, Some(("failed".into(), Some(1.5))));

        tell("n2", &started(&order, "theirs"), true).await;
        assert_eq!(shown("theirs").await, None, "it is another node's");
        for (node, code) in [("n1", INVALID), ("stranger", UNKNOWN_NODE)] {
            let refused = state.asks.test_ask(ask::PROGRESS, node, "synthetic-secret");
            let refused = refused.await.unwrap_err();
            assert_eq!(refused.code, code);
            assert!(!refused.message.contains("synthetic-secret"));
        }
    }

    /// The migration that has a phase keep its orders.
    const NODE_REPORTS: &str = "2026_12_28_980000_node_reports";

    /// The registered migrations whose name `keep` takes.
    fn migrations(keep: impl Fn(&str) -> bool) -> Vec<__Migration> {
        let all = crate::app::migrations();
        let kept = all.by_name().into_iter().filter(|(name, _)| keep(name));
        kept.map(|(_, migration)| *migration).collect()
    }

    /// Runs an Operation on a Hub from right before [`NODE_REPORTS`], updates that Hub through `later`, and has the orders
    /// report on. An error is one of the records.
    fn report_across_an_update(later: Vec<__Migration>) -> laravel::Result<()> {
        async fn migrate(migrations: Vec<__Migration>) -> laravel::Result<()> {
            Migrator {
                connection: laravel::db::default_connection()?,
                migrations: &Migrations::__new(0, false, migrations),
            }
            .migrate(|_| {})
            .await
            .map(drop)
        }

        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        let path = dir.path().join("hub.db");
        let app = crate::testing::file_builder(&path, &key, agent).create();
        laravel::testing::__run(app.scope(async || {
            // A running Hub may have had every migration before it, and none after it.
            migrate(migrations(|name| name < NODE_REPORTS)).await?;
            let id = Uuid::new_v4();
            let order = format!("{id}.0");
            for statement in [
                "INSERT INTO nodes (name, host, created_at) VALUES ('n1', 'h', '2026-12-18 00:00:00+00:00')".to_owned(),
                format!(
                    "INSERT INTO operations (id, node, kind, params, status, created_at)
                     VALUES ('{id}', 'n1', 'instance.create', '{{}}', 'running', '2026-12-28 00:00:00+00:00')"
                ),
                format!(
                    "INSERT INTO operation_progress (operation_id, position, phase, state, seconds, updated_at) VALUES
                        ('{id}', 0, 'container', 'running', 1.5, '2026-12-28 00:00:00+00:00'),
                        ('{id}', 1, 'checkout', 'running', 1.5, '2026-12-28 00:00:00+00:00')"
                ),
            ] {
                let connection = laravel::db::default_connection()?;
                connection.query(AssertSqlSafe(statement)).statement().await?;
            }
            let before = json!(list(id).await?);
            assert_eq!(before[1]["phase"], "checkout");

            migrate(later).await?;
            assert_eq!(json!(list(id).await?), before);
            let done = report(&order, "container", "done");
            assert!(record("n1", &done).await?);
            for again in [&report(&order, "container", RUNNING), &done] {
                assert!(!record("n1", again).await?);
            }
            Ok(())
        }))
    }

    /// An Operation runs while the Hub is updated. Its phases stay as they are, and its orders go on reporting, whatever
    /// else the update brings.
    #[test]
    fn the_orders_of_a_phase_join_the_phases_there_are() {
        fn unrelated<'a>(tx: &'a mut Transaction<'_>) -> __StepFuture<'a> {
            let table = "CREATE TABLE unrelated (id INTEGER PRIMARY KEY)";
            Box::pin(async move { tx.query(table).statement().await.map(drop) })
        }
        fn breaking<'a>(tx: &'a mut Transaction<'_>) -> __StepFuture<'a> {
            let column = "ALTER TABLE operation_progress DROP COLUMN orders";
            Box::pin(async move { tx.query(column).statement().await.map(drop) })
        }
        let and = |step| {
            let mut all = migrations(|_| true);
            all.push(__Migration::__new(
                "9999_12_31_000000_later",
                __Step::Transaction(step),
            ));
            all
        };
        report_across_an_update(migrations(|_| true)).unwrap();
        report_across_an_update(and(unrelated)).unwrap();

        // The records of the orders are what it takes.
        for broken in [migrations(|name| name != NODE_REPORTS), and(breaking)] {
            let err = report_across_an_update(broken).unwrap_err();
            assert!(format!("{err:?}").contains("orders"), "{err:?}");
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
