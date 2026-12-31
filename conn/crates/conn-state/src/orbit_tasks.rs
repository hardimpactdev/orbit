//! The Orbit tasks a thread owns (`orbitTasks`), as the thread lists of the Mac and iPhone apps
//! show them: whether the thread belongs in their `Tasks` section, and the pill on its row.
//! Orbit's Hub decides which thread owns a task; no drag or other sidebar action changes it.

use conn_contract::ThreadOrbitTask;

use crate::ThreadShell;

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

/// The compact pill on the row of a thread that owns Orbit tasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrbitTaskPill {
    /// The primary task's state, its pull request, then its place in its chain or how many more
    /// tasks the thread owns: `Implementing · PR #42 · 2/5`. It never names the task's id.
    pub label: String,
    /// Any of the tasks waits on the user, the primary one or not.
    pub attention: bool,
}

impl OrbitTaskPill {
    /// The pill for `tasks`, or none for a thread that owns none.
    #[must_use]
    pub fn for_tasks(tasks: &[ThreadOrbitTask]) -> Option<Self> {
        let primary = primary_task(tasks)?;
        let mut label = state_label(primary);
        if let Some(number) = primary.pull_request_number {
            label.push_str(&format!(" · PR #{number}"));
        }
        match (primary.chain_index, primary.chain_total) {
            (Some(index), Some(total)) if total > 1 => {
                label.push_str(&format!(" · {index}/{total}"));
            }
            _ if tasks.len() > 1 => label.push_str(&format!(" · +{}", tasks.len() - 1)),
            _ => {}
        }
        Some(Self {
            label,
            attention: tasks.iter().any(wants_user),
        })
    }

    /// The pill for the tasks `thread` owns.
    #[must_use]
    pub fn for_thread(thread: &ThreadShell) -> Option<Self> {
        Self::for_tasks(owned_orbit_tasks(thread))
    }
}

/// The task waits on the user: it is held at a gate or asks for attention.
fn wants_user(task: &ThreadOrbitTask) -> bool {
    task.needs_attention || task.gate.is_some()
}

/// An agent or a check works on the task now.
fn is_working(task: &ThreadOrbitTask) -> bool {
    matches!(
        task.stage.as_str(),
        "preparing" | "implementing" | "checking" | "reviewing" | "publishing"
    )
}

/// The task the pill speaks for: one that waits on the user, else one in work, else the next in
/// the queue, else the first.
fn primary_task(tasks: &[ThreadOrbitTask]) -> Option<&ThreadOrbitTask> {
    tasks
        .iter()
        .find(|task| wants_user(task))
        .or_else(|| tasks.iter().find(|task| is_working(task)))
        .or_else(|| {
            tasks
                .iter()
                .filter(|task| task.stage == "queued")
                // A queued task with no position yet comes after those that have one.
                .min_by_key(|task| task.queue_position.unwrap_or(i64::MAX))
        })
        .or_else(|| tasks.first())
}

fn state_label(task: &ThreadOrbitTask) -> String {
    if task.gate.is_some() {
        return "Gate".to_owned();
    }
    if task.needs_attention {
        return "Attention".to_owned();
    }
    match (task.stage.as_str(), task.queue_position) {
        ("queued", Some(position)) => format!("Queued #{position}"),
        (stage, _) => title_case(stage),
    }
}

/// `awaiting_merge` as `Awaiting Merge`, so a stage this app does not know yet reads as words.
fn title_case(stage: &str) -> String {
    stage
        .replace('_', " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect::<Vec<String>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_threads::thread;

    /// An id no label may show; no other number in these tests has its digits.
    const TASK_ID: i64 = 98_765;

    fn task(stage: &str) -> ThreadOrbitTask {
        ThreadOrbitTask {
            task_id: TASK_ID,
            task_key: "ACME-3".to_owned(),
            project_slug: "acme".to_owned(),
            title: "Build the thing".to_owned(),
            stage: stage.to_owned(),
            gate: None,
            queue_position: None,
            chain_index: None,
            chain_total: None,
            needs_attention: false,
            attention_reason: None,
            pull_request_number: None,
            pull_request_url: None,
            updated_at: "2026-12-30T09:00:00.000Z".to_owned(),
        }
    }

    fn queued(position: Option<i64>) -> ThreadOrbitTask {
        ThreadOrbitTask {
            queue_position: position,
            ..task("queued")
        }
    }

    fn pill(tasks: &[ThreadOrbitTask]) -> OrbitTaskPill {
        let pill = OrbitTaskPill::for_tasks(tasks).expect("a thread with tasks has a pill");
        assert!(
            !pill.label.contains(&TASK_ID.to_string()),
            "the label shows a task id: {}",
            pill.label
        );
        pill
    }

    fn label(tasks: &[ThreadOrbitTask]) -> String {
        pill(tasks).label
    }

    #[test]
    fn a_thread_has_tasks_only_when_the_server_lists_one() {
        assert!(!has_orbit_tasks(&thread("t", "p", |_| {})));
        let empty = thread("t", "p", |json| json["orbitTasks"] = json!([]));
        assert!(!has_orbit_tasks(&empty));
        assert_eq!(OrbitTaskPill::for_thread(&empty), None);

        let owner = thread("t", "p", |json| {
            json["orbitTasks"] = json!([conn_contract::to_json(&task("checking"))]);
        });
        assert!(has_orbit_tasks(&owner));
        assert_eq!(
            OrbitTaskPill::for_thread(&owner),
            Some(OrbitTaskPill {
                label: "Checking".to_owned(),
                attention: false,
            })
        );
    }

    #[test]
    fn every_stage_has_its_label() {
        for (stage, expected) in [
            ("queued", "Queued"),
            ("preparing", "Preparing"),
            ("implementing", "Implementing"),
            ("checking", "Checking"),
            ("reviewing", "Reviewing"),
            ("publishing", "Publishing"),
            ("parked", "Parked"),
            ("awaiting_merge", "Awaiting Merge"),
        ] {
            assert_eq!(
                pill(&[task(stage)]),
                OrbitTaskPill {
                    label: expected.to_owned(),
                    attention: false,
                },
                "{stage}"
            );
        }
        assert_eq!(label(&[queued(Some(4))]), "Queued #4");
        let working = ThreadOrbitTask {
            queue_position: Some(4),
            ..task("checking")
        };
        assert_eq!(label(&[working]), "Checking", "only a queue has a place");
    }

    #[test]
    fn a_gate_then_attention_replaces_the_stage() {
        let attention = ThreadOrbitTask {
            needs_attention: true,
            ..task("reviewing")
        };
        let gated = ThreadOrbitTask {
            gate: Some("merge".to_owned()),
            ..task("reviewing")
        };
        let both = ThreadOrbitTask {
            needs_attention: true,
            ..gated.clone()
        };
        for (task, expected) in [(attention, "Attention"), (gated, "Gate"), (both, "Gate")] {
            assert_eq!(
                pill(&[task]),
                OrbitTaskPill {
                    label: expected.to_owned(),
                    attention: true,
                }
            );
        }
    }

    #[test]
    fn the_pull_request_and_the_chain_follow_the_state() {
        let with = |number, index, total| ThreadOrbitTask {
            pull_request_number: number,
            chain_index: index,
            chain_total: total,
            ..task("publishing")
        };
        assert_eq!(label(&[with(Some(42), None, None)]), "Publishing · PR #42");
        assert_eq!(label(&[with(None, Some(2), Some(5))]), "Publishing · 2/5");
        assert_eq!(
            label(&[with(Some(42), Some(2), Some(5))]),
            "Publishing · PR #42 · 2/5"
        );
        assert_eq!(
            label(&[with(None, Some(1), Some(1))]),
            "Publishing",
            "a chain of one is no chain"
        );
        assert_eq!(label(&[with(None, None, Some(5))]), "Publishing");
    }

    #[test]
    fn more_tasks_are_counted_unless_the_primary_one_is_in_a_chain() {
        let other = task("parked");
        assert_eq!(
            label(&[task("checking"), other.clone(), other.clone()]),
            "Checking · +2"
        );
        let chained = |total| ThreadOrbitTask {
            chain_index: Some(1),
            chain_total: Some(total),
            ..task("checking")
        };
        assert_eq!(label(&[chained(3), other.clone()]), "Checking · 1/3");
        assert_eq!(label(&[chained(1), other]), "Checking · +1");
    }

    #[test]
    fn the_primary_task_waits_on_the_user_then_works_then_is_next_in_the_queue() {
        let gated = ThreadOrbitTask {
            gate: Some("plan".to_owned()),
            ..task("parked")
        };
        let attention = ThreadOrbitTask {
            needs_attention: true,
            ..task("parked")
        };
        for waiting in [gated, attention] {
            let expected = state_label(&waiting);
            assert_eq!(
                label(&[queued(Some(1)), task("implementing"), waiting]),
                format!("{expected} · +2")
            );
        }
        for stage in [
            "preparing",
            "implementing",
            "checking",
            "reviewing",
            "publishing",
        ] {
            assert_eq!(
                label(&[task("parked"), queued(Some(1)), task(stage)]),
                format!("{} · +2", title_case(stage))
            );
        }
        assert_eq!(
            label(&[
                task("parked"),
                queued(None),
                queued(Some(7)),
                queued(Some(3))
            ]),
            "Queued #3 · +3"
        );
        assert_eq!(label(&[task("parked"), task("merged")]), "Parked · +1");
        assert_eq!(OrbitTaskPill::for_tasks(&[]), None);
    }

    #[test]
    fn a_task_beside_the_primary_one_is_enough_for_attention() {
        let gated = ThreadOrbitTask {
            gate: Some("plan".to_owned()),
            ..task("parked")
        };
        let attention = ThreadOrbitTask {
            needs_attention: true,
            ..task("parked")
        };
        assert_eq!(
            pill(&[attention, gated]),
            OrbitTaskPill {
                label: "Attention · +1".to_owned(),
                attention: true,
            }
        );
        assert!(!pill(&[task("checking"), task("parked")]).attention);
    }
}
