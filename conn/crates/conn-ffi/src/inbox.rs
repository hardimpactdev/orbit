//! The inbox's cross-environment roll-up. Each environment's core computes its own statuses, so a
//! task delegated to another machine cannot flag the thread that delegated it there.

use std::sync::Arc;

use conn_state::ShellState;
use conn_state::environments::LinkedShells;

use crate::session::{ConnSession, FfiSessionPhase};

/// One thread of one environment.
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct FfiThreadKey {
    pub environment_id: String,
    pub thread_id: String,
}

/// The threads a child's request needs the user on, with the inbox's environments merged as the
/// desktop sidebar merges them: a task on one machine flags the thread on another that delegated
/// it. Pass every session the inbox lists, the primary first, whatever the inbox filter shows.
#[uniffi::export]
pub fn inbox_attention(sessions: Vec<Arc<ConnSession>>) -> Vec<FfiThreadKey> {
    let shells: Vec<(String, Arc<ShellState>)> = sessions
        .iter()
        .filter_map(|session| {
            let state = session.state();
            if !matches!(state.phase, FfiSessionPhase::Live { .. }) {
                return None;
            }
            let environment_id = state.environment_id?;
            Some((environment_id, session.core()?.roll_up_shell()?))
        })
        .collect();
    let borrowed: Vec<(&str, &ShellState)> = shells
        .iter()
        .map(|(id, shell)| (id.as_str(), shell.as_ref()))
        .collect();
    rolled_up_attention(&borrowed)
}

fn rolled_up_attention(shells: &[(&str, &ShellState)]) -> Vec<FfiThreadKey> {
    // Only a delegated task reaches across environments; each core flags everything else.
    let mut targets: Vec<&str> = shells
        .iter()
        .flat_map(|(_, shell)| shell.threads.iter().chain(&shell.archived_threads))
        .filter_map(|thread| thread.delegated_from.as_ref())
        .map(|from| from.environment_id.as_str())
        .filter(|target| shells.iter().any(|(id, _)| id == target))
        .collect();
    targets.sort_unstable();
    targets.dedup();
    // A merge keeps one copy of a thread id that two environments share. Merging each delegating
    // environment with the others' ids qualified by their environment keeps every thread, so a
    // task never loses to an unrelated thread with its id.
    let mut keys = Vec::new();
    for target in targets {
        let Some(primary) = shells.iter().find(|(id, _)| *id == target).map(|(_, s)| *s) else {
            continue;
        };
        let mut environments = LinkedShells::default();
        for (id, shell) in shells.iter().filter(|(id, _)| *id != target) {
            environments.ensure(id, id);
            environments.restore(id, qualified(id, shell, target));
        }
        let merged = environments.merged(target, target, primary);
        keys.extend(
            merged
                .shell
                .threads
                .iter()
                .chain(&merged.shell.archived_threads)
                .filter(|thread| !merged.origins.is_linked_thread(&thread.id))
                .filter(|thread| merged.shell.subagent_request(&thread.id).is_some())
                .map(|thread| FfiThreadKey {
                    environment_id: target.to_owned(),
                    thread_id: thread.id.clone(),
                }),
        );
    }
    keys
}

/// A copy of `environment_id`'s `shell` whose thread ids, and the ids its threads point to, carry
/// their environment, so they never meet `target`'s or another environment's ids in a merge. A
/// `delegatedFrom` naming `target` keeps `target`'s bare id. Only the threads that roll requests
/// up are kept; the Settled paging is left out.
fn qualified(environment_id: &str, shell: &ShellState, target: &str) -> ShellState {
    let qualify = |environment: &str, id: &str| format!("{environment}\u{1f}{id}");
    let rename = |thread: &conn_state::ThreadShell| {
        let mut thread = thread.clone();
        thread.id = qualify(environment_id, &thread.id);
        thread.lineage.root_thread_id = qualify(environment_id, &thread.lineage.root_thread_id);
        if let Some(parent) = thread.lineage.parent_thread_id.as_mut() {
            *parent = qualify(environment_id, parent);
        }
        if let Some(from) = thread.delegated_from.as_mut()
            && from.environment_id != target
        {
            from.thread_id = qualify(&from.environment_id, &from.thread_id);
        }
        thread
    };
    ShellState::from_parts(
        shell.projects.clone(),
        shell.threads.iter().map(rename).collect(),
        shell.archived_threads.iter().map(rename).collect(),
        shell.sequence,
    )
}

#[cfg(test)]
mod tests {
    use conn_contract::{OrchestrationV2ShellStreamItem, from_json};
    use serde_json::{Value, json};

    use super::*;

    fn thread(id: &str, edit: impl FnOnce(&mut Value)) -> Value {
        let mut value = json!({
            "createdBy": "user",
            "creationSource": "web",
            "id": id,
            "projectId": "p",
            "title": id,
            "providerInstanceId": "claudeAgent",
            "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "branch": null,
            "worktreePath": null,
            "lineage": { "rootThreadId": id, "parentThreadId": null, "relationshipToParent": null },
            "forkedFrom": null,
            "activeProviderThreadId": null,
            "latestRunId": null,
            "activeRunId": null,
            "status": "idle",
            "pendingRuntimeRequest": null,
            "latestVisibleMessage": null,
            "latestUserMessageAt": null,
            "hasActionableProposedPlan": false,
            "itemCount": 0,
            "visibleItemCount": 0,
            "createdAt": "2026-11-13T09:00:00.000Z",
            "updatedAt": "2026-11-13T09:00:00.000Z",
            "archivedAt": null,
            "settledOverride": null,
            "settledAt": null,
            "deletedAt": null
        });
        edit(&mut value);
        value
    }

    fn shell(threads: Vec<Value>) -> ShellState {
        let item: OrchestrationV2ShellStreamItem = from_json(json!({
            "kind": "snapshot",
            "snapshot": {
                "schemaVersion": 1,
                "snapshotSequence": 1,
                "projects": [],
                "threads": threads,
                "archivedThreads": []
            }
        }))
        .expect("snapshot decodes");
        let mut shell = ShellState::default();
        shell.apply(item);
        shell
    }

    fn task(id: &str, from: (&str, &str), approval: bool) -> Value {
        thread(id, |t| {
            t["delegatedFrom"] = json!({"environmentId": from.0, "threadId": from.1, "title": "P"});
            t["status"] = json!("running");
            if approval {
                t["pendingRuntimeRequest"] =
                    json!({"id": "r", "kind": "command", "createdAt": "2026-11-13T09:00:00.000Z"});
            }
        })
    }

    fn key(environment_id: &str, thread_id: &str) -> FfiThreadKey {
        FfiThreadKey {
            environment_id: environment_id.into(),
            thread_id: thread_id.into(),
        }
    }

    #[test]
    fn a_task_on_another_machine_flags_the_thread_that_delegated_it() {
        let x = shell(vec![thread("parent", |_| {})]);
        let y = shell(vec![task("task", ("x", "parent"), true)]);
        // Each core alone sees nothing to flag on `parent`.
        assert_eq!(x.subagent_request("parent"), None);

        let flagged = rolled_up_attention(&[("x", &x), ("y", &y)]);
        assert!(flagged.contains(&key("x", "parent")), "{flagged:?}");
        // The order of the inbox's environments does not matter.
        let flagged = rolled_up_attention(&[("y", &y), ("x", &x)]);
        assert!(flagged.contains(&key("x", "parent")), "{flagged:?}");
    }

    #[test]
    fn a_subagent_of_a_delegated_task_flags_the_delegating_thread() {
        let x = shell(vec![thread("parent", |_| {})]);
        let y = shell(vec![
            task("task", ("x", "parent"), false),
            thread("sub", |t| {
                t["lineage"]["rootThreadId"] = json!("task");
                t["lineage"]["parentThreadId"] = json!("task");
                t["lineage"]["relationshipToParent"] = json!("subagent");
                t["status"] = json!("running");
                t["pendingRuntimeRequest"] =
                    json!({"id": "r", "kind": "command", "createdAt": "2026-11-13T09:00:00.000Z"});
            }),
        ]);
        let flagged = rolled_up_attention(&[("x", &x), ("y", &y)]);
        assert!(flagged.contains(&key("x", "parent")), "{flagged:?}");
    }

    #[test]
    fn an_answered_or_misaddressed_task_flags_nothing() {
        let x = shell(vec![thread("parent", |_| {})]);
        let answered = shell(vec![task("task", ("x", "parent"), false)]);
        assert!(rolled_up_attention(&[("x", &x), ("y", &answered)]).is_empty());
        // Delegated from another machine's `parent`, not x's.
        let elsewhere = shell(vec![task("task", ("z", "parent"), true)]);
        let flagged = rolled_up_attention(&[("x", &x), ("y", &elsewhere)]);
        assert!(!flagged.contains(&key("x", "parent")), "{flagged:?}");
    }

    #[test]
    fn a_thread_id_two_environments_share_keeps_each_ones_roll_up() {
        // A and B both hold `t`; only B's copy delegated the task on C.
        let a = shell(vec![thread("t", |_| {})]);
        let b = shell(vec![thread("t", |_| {})]);
        let c = shell(vec![task("task", ("b", "t"), true)]);
        let flagged = rolled_up_attention(&[("a", &a), ("b", &b), ("c", &c)]);
        assert!(flagged.contains(&key("b", "t")), "{flagged:?}");
        assert!(!flagged.contains(&key("a", "t")), "{flagged:?}");
    }

    /// A pending runtime request of `kind` with id `id` on a running thread.
    fn asking(t: &mut Value, id: &str, kind: &str) {
        t["status"] = json!("running");
        t["pendingRuntimeRequest"] =
            json!({"id": id, "kind": kind, "createdAt": "2026-11-13T09:00:00.000Z"});
    }

    /// A on one machine, B on another: both hold a `parent` and a `task`. Only B's `task` is
    /// delegated, from A's `parent`; A's `task` and B's `parent` are unrelated threads.
    fn colliding(b_request: Option<&str>) -> (ShellState, ShellState) {
        let a = shell(vec![thread("parent", |_| {}), thread("task", |_| {})]);
        let b = shell(vec![
            thread("parent", |_| {}),
            thread("task", |t| {
                t["delegatedFrom"] =
                    json!({"environmentId": "a", "threadId": "parent", "title": "P"});
                t["status"] = json!("running");
                if let Some(id) = b_request {
                    asking(t, id, "command");
                }
            }),
        ]);
        (a, b)
    }

    fn both_orders(a: &ShellState, b: &ShellState) -> [Vec<FfiThreadKey>; 2] {
        [
            rolled_up_attention(&[("a", a), ("b", b)]),
            rolled_up_attention(&[("b", b), ("a", a)]),
        ]
    }

    #[test]
    fn a_delegated_approval_survives_thread_ids_the_delegating_machine_also_holds() {
        let (a, b) = colliding(Some("r1"));
        for flagged in both_orders(&a, &b) {
            assert_eq!(flagged, vec![key("a", "parent")], "{flagged:?}");
        }

        // Answering B's approval clears the mark.
        let (a, b_resolved) = colliding(None);
        for flagged in both_orders(&a, &b_resolved) {
            assert!(flagged.is_empty(), "{flagged:?}");
        }
        // B leaves, then reconnects with the answered snapshot: the approval stays gone.
        assert!(rolled_up_attention(&[("a", &a)]).is_empty());
        for flagged in both_orders(&a, &b_resolved) {
            assert!(flagged.is_empty(), "{flagged:?}");
        }
        // A fresh approval marks A's parent again, and nothing else.
        let (a, b_fresh) = colliding(Some("r2"));
        for flagged in both_orders(&a, &b_fresh) {
            assert_eq!(flagged, vec![key("a", "parent")], "{flagged:?}");
        }
    }

    #[test]
    fn answering_a_delegated_approval_keeps_the_parents_own_question() {
        let a = shell(vec![
            thread("parent", |t| asking(t, "q", "user_input")),
            thread("task", |_| {}),
        ]);
        let (_, b) = colliding(Some("r1"));
        for flagged in both_orders(&a, &b) {
            assert_eq!(flagged, vec![key("a", "parent")], "{flagged:?}");
        }
        let (_, b_resolved) = colliding(None);
        for flagged in both_orders(&a, &b_resolved) {
            assert!(flagged.is_empty(), "{flagged:?}");
        }
        // A's core still shows the parent's own question; the roll-up never touched it.
        let status = a.thread_status("parent");
        let attention = status.as_ref().map(|s| &s.attention);
        assert!(
            attention.is_some_and(|at| at.question && !at.approval),
            "{status:?}"
        );
        assert_eq!(a.subagent_request("parent"), None, "{status:?}");
    }

    #[test]
    fn coordinator_answerable_or_idle_children_and_unrelated_threads_flag_nothing() {
        let a = shell(vec![thread("parent", |_| {}), thread("task", |_| {})]);
        let b = shell(vec![
            thread("parent", |_| {}),
            // The coordinator answers a task's question.
            thread("task", |t| {
                t["delegatedFrom"] =
                    json!({"environmentId": "a", "threadId": "parent", "title": "P"});
                asking(t, "q", "user_input");
            }),
            // A task whose run ended no longer waits on its approval.
            thread("idle", |t| {
                t["delegatedFrom"] =
                    json!({"environmentId": "a", "threadId": "parent", "title": "P"});
                asking(t, "r", "command");
                t["status"] = json!("idle");
            }),
            // B's own subagent asks on B's `parent`, which A's core and B's core flag themselves.
            thread("sub", |t| {
                t["lineage"]["rootThreadId"] = json!("parent");
                t["lineage"]["parentThreadId"] = json!("parent");
                t["lineage"]["relationshipToParent"] = json!("subagent");
                asking(t, "s", "command");
            }),
        ]);
        for flagged in both_orders(&a, &b) {
            assert!(flagged.is_empty(), "{flagged:?}");
        }
        // One machine alone rolls nothing up across machines.
        assert!(rolled_up_attention(&[("b", &b)]).is_empty());
    }

    #[test]
    fn two_approvals_for_one_parent_mark_it_once() {
        let (a, b) = colliding(Some("r1"));
        let c = shell(vec![thread("task", |t| {
            t["delegatedFrom"] = json!({"environmentId": "a", "threadId": "parent", "title": "P"});
            asking(t, "r2", "file-change");
        })]);
        for shells in [
            [("a", &a), ("b", &b), ("c", &c)],
            [("c", &c), ("b", &b), ("a", &a)],
            [("b", &b), ("a", &a), ("c", &c)],
        ] {
            let flagged = rolled_up_attention(&shells);
            assert_eq!(flagged, vec![key("a", "parent")], "{flagged:?}");
        }
    }

    #[test]
    fn a_task_chain_across_three_machines_keeps_its_links_when_ids_collide() {
        // A's `parent` delegated B's `task`, which delegated C's `task`. A holds its own `task`.
        let (a, b) = colliding(None);
        let c = shell(vec![thread("task", |t| {
            t["delegatedFrom"] = json!({"environmentId": "b", "threadId": "task", "title": "T"});
            asking(t, "r", "command");
        })]);
        for shells in [
            [("a", &a), ("b", &b), ("c", &c)],
            [("c", &c), ("b", &b), ("a", &a)],
        ] {
            let flagged = rolled_up_attention(&shells);
            // B's `task` delegated C's, so it is flagged too; A's unrelated `task` is not.
            assert_eq!(
                flagged,
                vec![key("a", "parent"), key("b", "task")],
                "{flagged:?}"
            );
        }
    }
}
