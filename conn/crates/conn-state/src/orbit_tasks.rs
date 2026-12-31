//! The Orbit tasks a thread owns (`orbitTasks`), as the thread lists of the Mac and iPhone apps
//! show them: whether the thread belongs in their `Tasks` section, and what the tasks add to the
//! badge on its row's icon ([`row_attention`](crate::sidebar_rows::row_attention)).
//! Orbit's Hub decides which thread owns a task; no drag or other sidebar action changes it.

use conn_contract::ThreadOrbitTask;

use crate::ThreadShell;
use crate::sidebar_rows::RowAttention;

/// Whether the thread owns an Orbit task. Such a thread is listed under `Tasks` unless it is
/// settled or pinned, which both come first.
#[must_use]
pub fn has_orbit_tasks(thread: &ThreadShell) -> bool {
    !owned_orbit_tasks(thread).is_empty()
}

/// The Orbit tasks the thread owns; none when the server sent no field.
#[must_use]
pub fn owned_orbit_tasks(thread: &ThreadShell) -> &[ThreadOrbitTask] {
    thread.orbit_tasks.as_deref().unwrap_or_default()
}

/// What the thread's Orbit tasks say on its row while the thread itself is quiet: one that waits on
/// the user, else a failed one, else one in work, else one that waits. A finished or backlog task,
/// and a stage this app does not know, says nothing.
pub(crate) fn orbit_task_attention(thread: &ThreadShell) -> Option<RowAttention> {
    owned_orbit_tasks(thread)
        .iter()
        .filter_map(task_attention)
        .min_by_key(|attention| match attention {
            RowAttention::Question => 0,
            RowAttention::Failed => 1,
            RowAttention::Working => 2,
            _ => 3,
        })
}

fn task_attention(task: &ThreadOrbitTask) -> Option<RowAttention> {
    if task.needs_attention || task.gate.is_some() {
        return Some(RowAttention::Question);
    }
    match task.stage.as_str() {
        "failed" => Some(RowAttention::Failed),
        "running" | "reviewing" | "preparing" | "implementing" | "checking" | "publishing" => {
            Some(RowAttention::Working)
        }
        "todo" | "queued" | "waiting_for_review" | "awaiting_merge" | "parked" => {
            Some(RowAttention::Waiting)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::PendingSubagentRequest;
    use crate::sidebar_rows::{GoalState, row_attention};
    use crate::test_threads::thread;

    const WORKING: [&str; 6] = [
        "running",
        "reviewing",
        "preparing",
        "implementing",
        "checking",
        "publishing",
    ];
    const WAITING: [&str; 5] = [
        "todo",
        "queued",
        "waiting_for_review",
        "awaiting_merge",
        "parked",
    ];
    const SILENT: [&str; 5] = ["completed", "merged", "cancelled", "backlog", "not_known"];

    fn task(stage: &str) -> Value {
        json!({
            "taskId": 3,
            "taskKey": "ACME-3",
            "projectSlug": "acme",
            "title": "Build the thing",
            "stage": stage,
            "needsAttention": false,
            "updatedAt": "2026-12-30T09:00:00.000Z"
        })
    }

    fn gated(stage: &str) -> Value {
        let mut task = task(stage);
        task["gate"] = json!("merge");
        task
    }

    fn needing_attention(stage: &str) -> Value {
        let mut task = task(stage);
        task["needsAttention"] = json!(true);
        task
    }

    /// An idle thread that owns `tasks`, with `patch` on top.
    fn owner(tasks: &[Value], patch: impl FnOnce(&mut Value)) -> ThreadShell {
        thread("t", "p", |value| {
            value["status"] = json!("idle");
            value["orbitTasks"] = json!(tasks);
            patch(value);
        })
    }

    fn unseen(value: &mut Value) {
        value["status"] = json!("completed");
        value["latestRunCompletedAt"] = json!("2026-12-30T10:00:00.000Z");
        value["lastVisitedAt"] = json!("2026-12-30T09:00:00.000Z");
    }

    #[test]
    fn a_thread_has_tasks_only_when_the_server_lists_one() {
        assert!(!has_orbit_tasks(&thread("t", "p", |_| {})));
        assert!(!has_orbit_tasks(&owner(&[], |_| {})));
        assert!(has_orbit_tasks(&owner(&[task("checking")], |_| {})));
    }

    #[test]
    fn an_idle_thread_shows_what_its_orbit_task_says() {
        let shown = |task: Value| row_attention(&owner(&[task], |_| {}), None);
        for stage in WORKING
            .into_iter()
            .chain(WAITING)
            .chain(SILENT)
            .chain(["failed"])
        {
            for task in [gated(stage), needing_attention(stage)] {
                assert_eq!(shown(task), Some(RowAttention::Question), "{stage}");
            }
        }
        assert_eq!(shown(task("failed")), Some(RowAttention::Failed));
        for stage in WORKING {
            assert_eq!(shown(task(stage)), Some(RowAttention::Working), "{stage}");
        }
        for stage in WAITING {
            assert_eq!(shown(task(stage)), Some(RowAttention::Waiting), "{stage}");
        }
        for stage in SILENT {
            assert_eq!(shown(task(stage)), None, "{stage}");
        }
    }

    #[test]
    fn the_most_pressing_of_several_tasks_wins_in_any_order() {
        let ladder = [
            (gated("parked"), Some(RowAttention::Question)),
            (task("failed"), Some(RowAttention::Failed)),
            (task("implementing"), Some(RowAttention::Working)),
            (task("queued"), Some(RowAttention::Waiting)),
            (task("merged"), None),
        ];
        for top in 0..ladder.len() {
            let mut tasks: Vec<Value> =
                ladder[top..].iter().map(|(task, _)| task.clone()).collect();
            for _ in 0..2 {
                assert_eq!(row_attention(&owner(&tasks, |_| {}), None), ladder[top].1);
                tasks.reverse();
            }
        }
    }

    #[test]
    fn a_live_task_beats_an_unseen_completion_and_a_finished_one_does_not() {
        for (stage, expected) in [
            ("implementing", RowAttention::Working),
            ("queued", RowAttention::Waiting),
            ("failed", RowAttention::Failed),
            ("completed", RowAttention::Done),
            ("merged", RowAttention::Done),
            ("cancelled", RowAttention::Done),
            ("backlog", RowAttention::Done),
        ] {
            let thread = owner(&[task(stage)], unseen);
            assert_eq!(row_attention(&thread, None), Some(expected), "{stage}");
        }
        assert_eq!(
            row_attention(&owner(&[], unseen), None),
            Some(RowAttention::Done),
            "an empty list changes nothing"
        );
    }

    #[test]
    fn the_threads_own_status_beats_every_task() {
        type Patch = fn(&mut Value);
        let request = |value: &mut Value, kind: &str| {
            value["pendingRuntimeRequest"] = json!({
                "id": "req", "kind": kind, "createdAt": "2026-12-30T09:00:00.000Z"
            });
        };
        let own: [(&str, Patch, RowAttention); 7] = [
            (
                "goal",
                |value| value["goal"] = json!({ "objective": "Ship it", "status": "active" }),
                RowAttention::Goal(GoalState::Active),
            ),
            (
                "blocked goal",
                |value| value["goal"] = json!({ "objective": "Ship it", "status": "blocked" }),
                RowAttention::Goal(GoalState::Blocked),
            ),
            (
                "parked at idle",
                |value| {
                    value["pendingBackgroundTasks"] =
                        json!([{ "kind": "subagent", "taskId": "s" }]);
                },
                RowAttention::Waiting,
            ),
            (
                "failed",
                |value| value["status"] = json!("failed"),
                RowAttention::Failed,
            ),
            (
                "waiting",
                |value| value["status"] = json!("waiting"),
                RowAttention::Waiting,
            ),
            (
                "running",
                |value| value["status"] = json!("running"),
                RowAttention::Working,
            ),
            (
                "queued",
                |value| value["status"] = json!("queued"),
                RowAttention::Working,
            ),
        ];
        for task in [
            gated("reviewing"),
            task("failed"),
            task("implementing"),
            task("parked"),
        ] {
            for (kind, expected) in [
                ("permission", RowAttention::Approval),
                ("user_input", RowAttention::Question),
            ] {
                let thread = owner(std::slice::from_ref(&task), |value| request(value, kind));
                assert_eq!(
                    row_attention(&thread, None),
                    Some(expected),
                    "{kind}: {task}"
                );
            }
            for (child, expected) in [
                (PendingSubagentRequest::Approval, RowAttention::Approval),
                (PendingSubagentRequest::UserInput, RowAttention::Question),
            ] {
                let thread = owner(std::slice::from_ref(&task), |_| {});
                assert_eq!(
                    row_attention(&thread, Some(child)),
                    Some(expected),
                    "{task}"
                );
            }
            for (name, patch, expected) in own {
                let thread = owner(std::slice::from_ref(&task), patch);
                assert_eq!(
                    row_attention(&thread, None),
                    Some(expected),
                    "{name}: {task}"
                );
            }
        }
    }
}
