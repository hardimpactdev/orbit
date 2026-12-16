//! When a thread's work is settled (`delegatedTaskProgress` and the wait's
//! `delegatedWorkResult`): no run is active or queued, no question or approval is pending (a
//! pending request keeps its run `waiting`), no subagent is at work or still owes its result,
//! and no background command or monitor the agent waits on still runs.
//!
//! One rule for every reader: `/mcp`'s `conn_thread_wait` with `untilDelegatedWorkSettled`,
//! automatic thread settlement, and the sidecar's `work_settled` event (`conn-server`'s
//! `orbit_events`). Each reads a thread projection (`orchestration.getThreadProjection`).

use serde_json::Value;

/// `isTerminalRunStatus`.
pub const TERMINAL_RUN_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];

/// A run in a terminal status.
pub fn is_terminal_run(run: &Value) -> bool {
    TERMINAL_RUN_STATUSES.contains(&run["status"].as_str().unwrap_or_default())
}

/// `subagentHoldsCompletion` (`subagentProjection.ts`): a subagent still at work, or one whose
/// result the thread still owes a follow-up.
pub fn subagent_holds_completion(task: &Value) -> bool {
    let status = task["status"].as_str().unwrap_or_default();
    let delivery = task["completionDelivery"]["state"]
        .as_str()
        .unwrap_or_default();
    matches!(status, "pending" | "running" | "waiting")
        || (status != "idle" && matches!(delivery, "pending" | "claimed"))
}

/// `backgroundWorkHoldsCompletion` (`orchestrationV2PendingBackgroundWork.ts:90`): commands and
/// monitors are as often a dev server or its watchdog as a wait, so they hold only when the
/// agent marked them awaited.
pub fn background_holds_completion(task: &Value) -> bool {
    task["awaited"] == true || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
}

/// The projection's runs by ordinal; the last is the latest.
fn latest_run(projection: &Value) -> Option<&Value> {
    projection["runs"]
        .as_array()?
        .iter()
        .max_by_key(|run| run["ordinal"].as_u64().unwrap_or(0))
}

/// The run whose reply is the thread's answer, once its work is settled; `None` while work
/// goes on, or for a thread with no run.
pub fn settled_result(projection: &Value) -> Option<&Value> {
    let runs: Vec<&Value> = projection["runs"]
        .as_array()
        .map(|r| r.iter().collect())
        .unwrap_or_default();
    // `monitorUpdateRunIds`: a turn that only answers a monitor update is no work.
    let monitor: Vec<&Value> = projection["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| {
            m["notification"]["source"]["kind"] == "monitor"
                && m["notification"]["outcome"] == "updated"
        })
        .map(|m| &m["runId"])
        .collect();
    let work: Vec<&Value> = runs
        .iter()
        .copied()
        .filter(|run| run["status"] != "rolled_back" && !monitor.contains(&&run["id"]))
        .collect();
    let result = work
        .iter()
        .copied()
        .filter(|run| is_terminal_run(run) && (!run["startedAt"].is_null() || run["ordinal"] == 1))
        .max_by_key(|run| run["ordinal"].as_u64().unwrap_or(0));
    if result.is_none() && runs.iter().all(|run| is_terminal_run(run)) {
        return latest_run(projection);
    }
    let active = work.iter().any(|run| {
        !is_terminal_run(run) && !(run["status"] == "queued" && run["queueHeld"] == true)
    });
    let holding_subagent = projection["subagents"]
        .as_array()
        .is_some_and(|tasks| tasks.iter().any(subagent_holds_completion));
    let holding_background = projection["providerThreads"]
        .as_array()
        .is_some_and(|threads| {
            threads.iter().any(|thread| {
                thread["pendingBackgroundTasks"]
                    .as_array()
                    .is_some_and(|tasks| tasks.iter().any(background_holds_completion))
            })
        });
    if active || holding_subagent || holding_background {
        return None;
    }
    result
}

/// Whether the thread's work is settled: [`settled_result`] has the answer, or the thread has
/// no run at all.
pub fn work_settled(projection: &Value) -> bool {
    projection["runs"].as_array().is_none_or(Vec::is_empty) || settled_result(projection).is_some()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run(id: &str, ordinal: u64, status: &str) -> Value {
        json!({"id": id, "ordinal": ordinal, "status": status,
            "startedAt": "2026-12-16T10:00:00.000Z"})
    }

    #[test]
    fn a_finished_run_with_nothing_left_is_settled() {
        let projection = json!({"runs": [run("r1", 1, "completed")]});
        assert_eq!(settled_result(&projection).unwrap()["id"], "r1");
        assert!(work_settled(&projection));
        assert!(settled_result(&json!({"runs": []})).is_none());
        assert!(
            work_settled(&json!({"runs": []})),
            "a thread with no run has no work"
        );
    }

    #[test]
    fn active_runs_subagents_and_awaited_work_hold_it() {
        let held = [
            json!({"runs": [run("r1", 1, "completed"), run("r2", 2, "queued")]}),
            json!({"runs": [run("r1", 1, "waiting")]}),
            json!({"runs": [run("r1", 1, "completed")],
                "subagents": [{"status": "running"}]}),
            json!({"runs": [run("r1", 1, "completed")],
                "subagents": [{"status": "completed", "completionDelivery": {"state": "pending"}}]}),
            json!({"runs": [run("r1", 1, "completed")], "providerThreads": [
                {"pendingBackgroundTasks": [{"taskId": "b", "kind": "command", "awaited": true}]}]}),
        ];
        for projection in held {
            assert!(settled_result(&projection).is_none(), "{projection}");
            assert!(!work_settled(&projection), "{projection}");
        }
        let free = [
            json!({"runs": [run("r1", 1, "completed"), {"id": "r2", "ordinal": 2,
                "status": "queued", "queueHeld": true}]}),
            json!({"runs": [run("r1", 1, "completed")],
                "subagents": [{"status": "completed", "completionDelivery": {"state": "delivered"}}]}),
            json!({"runs": [run("r1", 1, "completed")], "providerThreads": [
                {"pendingBackgroundTasks": [{"taskId": "dev", "kind": "command"}]}]}),
        ];
        for projection in free {
            assert_eq!(
                settled_result(&projection).unwrap()["id"],
                "r1",
                "{projection}"
            );
        }
    }
}
