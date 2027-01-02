//! Which runs of a thread are one piece of work. Somebody's message starts a run, and its work can go on in later ones: a
//! restart cuts a run and continues it in a new one (`restart.rs`), and background work that ends starts one with its
//! notice. Whoever waits on the first run waits on that work, so a request and an end belong to it whatever run has them.

use std::collections::HashMap;

use rusqlite::params;
use serde_json::{Value, json};

use crate::store::{StoreRead, StoreResult};

/// A thread's runs by ordinal, each cut to what decides on its work: only run `?2`, or all for null.
/// `began` is when it took its turn, which the order of the runs does not tell: a held message runs
/// after a later one.
const RUNS_SQL: &str = "SELECT json_object(
      'id', r.id,
      'status', r.body ->> '$.status',
      'held', r.body ->> '$.queueHeld',
      'continues', r.body ->> '$.restartContinuationOfRunId',
      'requested', r.body ->> '$.requestedAt',
      'began', CASE
        WHEN r.body ->> '$.status' = 'queued' THEN NULL
        WHEN r.body ->> '$.restartContinuationOfRunId' IS NULL THEN r.body ->> '$.startedAt'
        ELSE coalesce(r.body ->> '$.startedAt', r.body ->> '$.requestedAt') END,
      'notified', m.body ->> '$.notification' IS NOT NULL
        OR m.body ->> '$.delegatedCompletion' IS NOT NULL
        OR m.id LIKE 'message:delegated-completion:%',
      'monitors', ifnull(m.body ->> '$.notification.source.kind' = 'monitor'
        AND m.body ->> '$.notification.outcome' = 'updated', 0))
    FROM entities r LEFT JOIN entities m
      ON m.thread_id = r.thread_id AND m.kind = 'messages' AND m.id = r.body ->> '$.userMessageId'
    WHERE r.thread_id = ?1 AND r.kind = 'runs' AND (?2 IS NULL OR r.id = ?2)
    ORDER BY r.ordinal";

/// Whether somebody sent the run's message, so its work begins there.
fn sent(run: &Value) -> bool {
    run["continues"].is_null() && run["notified"] != 1
}

/// The run that the work of each of `runs` began as.
fn first_runs(runs: &[Value]) -> HashMap<&str, &str> {
    let mut first: HashMap<&str, &str> = HashMap::new();
    for (at, run) in runs.iter().enumerate() {
        let id = run["id"].as_str().unwrap_or_default();
        let before = if sent(run) {
            None
        } else if run["continues"].is_string() {
            run["continues"].as_str()
        } else {
            // The run that took its turn last when the notice came.
            runs[..at]
                .iter()
                .filter(|other| {
                    other["began"].is_string()
                        && other["began"].as_str() <= run["requested"].as_str()
                })
                .max_by_key(|other| other["began"].as_str())
                .and_then(|other| other["id"].as_str())
        };
        let work = before.and_then(|before| first.get(before)).copied();
        first.insert(id, work.unwrap_or(id));
    }
    first
}

impl StoreRead<'_> {
    /// The run that the work of `run` began as: `run` itself when somebody sent its message. Only
    /// for another one it reads the thread's other runs.
    pub(crate) fn work_began(&self, thread_id: &str, run: &str) -> StoreResult<String> {
        let named = self.query_json(RUNS_SQL, params![thread_id, run])?;
        if named.first().is_none_or(sent) {
            return Ok(run.to_owned());
        }
        let runs = self.query_json(RUNS_SQL, params![thread_id, None::<&str>])?;
        Ok(first_runs(&runs)
            .get(run)
            .copied()
            .unwrap_or(run)
            .to_owned())
    }

    /// Where the work of `run` stands: the run it began as, and the newest one that has it, with its
    /// status. A run in the held queue has nothing yet, and one that only answers a monitor is no
    /// work, as for a wait.
    pub(crate) fn work_stands(&self, thread_id: &str, run: &str) -> StoreResult<Option<Value>> {
        let runs = self.query_json(RUNS_SQL, params![thread_id, None::<&str>])?;
        let first = first_runs(&runs);
        let Some(work) = first.get(run).copied() else {
            return Ok(None);
        };
        let last = runs.iter().rfind(|run| {
            let id = run["id"].as_str().unwrap_or_default();
            let nothing = run["status"] == "queued" && run["held"] == 1
                || run["status"] == "cancelled" && run["began"].is_null()
                || run["status"] == "rolled_back"
                || run["monitors"] == 1;
            id == work || (first.get(id) == Some(&work) && !nothing)
        });
        Ok(last.map(
            |last| json!({"firstRunId": work, "lastRunId": last["id"], "status": last["status"]}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    /// Each run's work, by what the store holds of the thread.
    #[test]
    fn work_goes_on_over_restarts_and_notices_and_never_in_a_run_somebody_sent() {
        let mut store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let tx = store.tx().unwrap();
        let sent = json!({});
        let notice = json!({"notification": {"source": {"kind": "background_task"}}});
        let update = json!({"notification": {"source": {"kind": "monitor"}, "outcome": "updated"}});
        let completion = json!({"delegatedCompletion": {}});
        let goes_on = |run: &str| json!({"restartContinuationOfRunId": run});
        // Each run's status, and when it was asked for and took its turn.
        for (n, status, requested, began, run, message) in [
            (1, "cancelled", 1, 1, &sent, &sent),
            (2, "completed", 2, 7, &sent, &sent),
            (3, "cancelled", 3, 3, &goes_on("r1"), &sent),
            (4, "completed", 4, 4, &goes_on("r3"), &sent),
            // Its notice comes from what ran last, not from the message that waits.
            (5, "completed", 5, 5, &sent, &notice),
            (6, "completed", 6, 6, &sent, &update),
            // The held message ran by now.
            (7, "completed", 8, 8, &sent, &completion),
            (8, "cancelled", 9, 0, &sent, &sent),
            (9, "running", 10, 10, &sent, &sent),
            (10, "queued", 11, 0, &sent, &notice),
            (11, "queued", 12, 0, &json!({"queueHeld": true}), &notice),
        ] {
            let time = |at: i32| (at > 0).then(|| format!("2026-01-01T00:00:{at:02}.000Z"));
            let mut body = json!({"status": status, "requestedAt": time(requested),
                "startedAt": time(began), "userMessageId": format!("m{n}")});
            for (key, value) in run.as_object().unwrap() {
                body[key] = value.clone();
            }
            for (kind, id, body) in [
                ("runs", format!("r{n}"), &body),
                ("messages", format!("m{n}"), message),
            ] {
                tx.sql()
                    .execute(
                        "INSERT INTO entities VALUES ('t', ?1, ?2, ?3, ?3, ?3, ?4)",
                        params![kind, id, n, body.to_string()],
                    )
                    .unwrap();
            }
        }
        tx.commit(None).unwrap();
        let read = store.reader();
        for (runs, first, last, status) in [
            (&[1, 3, 4, 5, 6][..], 1, 5, "completed"),
            (&[2, 7], 2, 7, "completed"),
            (&[8], 8, 8, "cancelled"),
            (&[9, 10, 11], 9, 10, "queued"),
        ] {
            for n in runs {
                let run = format!("r{n}");
                let stands = read.work_stands("t", &run).unwrap().unwrap();
                let (first, last) = (format!("r{first}"), format!("r{last}"));
                assert_eq!(read.work_began("t", &run).unwrap(), first, "{run}");
                let wanted = json!({"firstRunId": first, "lastRunId": last, "status": status});
                assert_eq!(stands, wanted, "{run}");
            }
        }
        assert_eq!(read.work_stands("t", "r0").unwrap(), None);
    }
}
