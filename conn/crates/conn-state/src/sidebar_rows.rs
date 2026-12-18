//! What a sidebar thread row says about its thread, as Conn derives it (`SidebarThreadRow.tsx`,
//! `presentThreadShell` in `packages/client-runtime/src/state/models.ts`): what it asks of the
//! user and its goal's state ([`row_attention`]), whether background work parks the thread at
//! idle, whether its latest completion is unseen, the time the row shows, and its linked-issue
//! badge. Plain data in and out, so desktop and the iPhone app share one rule; each client keeps
//! only its own labels, glyphs and colours.

use conn_contract::{
    OrchestrationV2PendingBackgroundTask as BackgroundTask,
    OrchestrationV2PendingRuntimeRequestSummaryKind as RequestKind,
    OrchestrationV2ProviderGoal as Goal, OrchestrationV2ProviderGoalStatus as GoalWire,
    OrchestrationV2ShellThreadStatus as Status,
};

use crate::thread::parse_iso8601_epoch_ms;
use crate::thread_details::shell_thread_live;
use crate::{PendingSubagentRequest, ThreadShell};

/// `backgroundWorkHoldsCompletion`: a subagent or background task holds the thread; a command or
/// monitor does so only when the agent marks it awaited (it is as often a dev server).
#[must_use]
pub fn background_work_holds_completion(tasks: &[BackgroundTask]) -> bool {
    tasks.iter().any(|task| match task {
        BackgroundTask::Subagent(_) | BackgroundTask::BackgroundTask(_) => true,
        BackgroundTask::Command(task) => task.awaited.is_some(),
        BackgroundTask::Monitor(task) => task.awaited.is_some(),
        BackgroundTask::Unknown(task) => task.awaited.is_some(),
    })
}

/// `shellRuntime`'s `parkAtIdle`: work the agent waits on holds the thread at `idle`, which the
/// row reads as Waiting, whatever the run itself says. A failed thread stays failed.
#[must_use]
pub fn parks_at_idle(thread: &ThreadShell) -> bool {
    thread.status != Status::Failed
        && thread
            .pending_background_tasks
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|tasks| background_work_holds_completion(tasks))
}

/// `hasUnseenCompletion`: whether `thread` has a run completion strictly later than its last
/// visit, comparing absolute instants at millisecond precision (including valid UTC offsets) so
/// `thread.mark-unread` (`lastVisitedAt = completedAt - 1 ms`) stays unread on desktop and iPhone.
///
/// Absent or null timestamps on either side return `false` (unvisited threads are never unread).
/// A malformed `latestRunCompletedAt` returns `false`; a valid completion paired with a malformed
/// `lastVisitedAt` returns `true`, preserving the existing agreed desktop/iPhone rule.
#[must_use]
pub fn has_unseen_completion(thread: &ThreadShell) -> bool {
    let Some(completed) = thread
        .latest_run_completed_at
        .as_ref()
        .and_then(Option::as_deref)
        .and_then(parse_iso8601_epoch_ms)
    else {
        return false;
    };
    let Some(visited) = thread.last_visited_at.as_ref().and_then(Option::as_deref) else {
        return false;
    };
    parse_iso8601_epoch_ms(visited).is_none_or(|v| completed > v)
}

/// What a sidebar row shows over its mark, highest priority first (Nick, 2026-12-06):
/// what the user owes (an approval, then a question), the goal's state, then a failure, the
/// waits, work and an unseen completion. A lost connection is no property of the thread; each
/// client puts it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowAttention {
    /// The thread or a child waits on the user's approval.
    Approval,
    /// The thread or a child asks the user a question.
    Question,
    /// The thread pursues a `/goal`: the goal's state wins over the run's.
    Goal(GoalState),
    Failed,
    Waiting,
    Working,
    /// Completed after the last visit.
    Done,
}

/// A `/goal`'s state as its row shows it (`goalBadge`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GoalState {
    /// A run works toward the goal.
    Checking,
    /// Set, with no run working on it.
    Active,
    Paused,
    /// The provider stopped on its usage or token budget.
    Limited,
    /// Met, and not seen since: it goes once the thread is opened, like an unread Done.
    Met,
    Blocked,
    /// The goal's run failed.
    RunFailed,
}

/// `resolveSidebarThreadStatus` plus the goal's state and the unseen-completion Done.
///
/// `child` is what a subagent, side chat or delegated task asks of the user
/// (`pendingSubagentRequest`, [`crate::ShellState::subagent_request`]); it counts as the
/// thread's own request. An approval, the thread's own or a child's, shows before any question.
/// An auth refresh asks nothing of the user and draws no attention.
#[must_use]
pub fn row_attention(
    thread: &ThreadShell,
    child: Option<PendingSubagentRequest>,
) -> Option<RowAttention> {
    let own = thread.pending_runtime_request.as_ref().map(|r| r.kind);
    if child == Some(PendingSubagentRequest::Approval)
        || own
            .is_some_and(|kind| !matches!(kind, RequestKind::UserInput | RequestKind::AuthRefresh))
    {
        return Some(RowAttention::Approval);
    }
    if child == Some(PendingSubagentRequest::UserInput) || own == Some(RequestKind::UserInput) {
        return Some(RowAttention::Question);
    }
    if let Some(goal) = goal_state(thread) {
        return Some(RowAttention::Goal(goal));
    }
    // Work the agent waits on parks the thread at `idle`, which reads as Waiting whatever its run
    // says (`shellRuntime` `parkAtIdle`).
    if parks_at_idle(thread) {
        return Some(RowAttention::Waiting);
    }
    if thread.status == Status::Failed {
        return Some(RowAttention::Failed);
    }
    if thread.status == Status::Waiting
        || thread.blocked_on_thread_wait == Some(true) && thread.status == Status::Running
    {
        return Some(RowAttention::Waiting);
    }
    if shell_thread_live(thread) {
        return Some(RowAttention::Working);
    }
    has_unseen_completion(thread).then_some(RowAttention::Done)
}

/// The goal's state on the row, as the strip above the composer reads it: `None` without a goal,
/// for a cleared one, and for a met goal once the thread was seen.
#[must_use]
pub fn goal_state(thread: &ThreadShell) -> Option<GoalState> {
    let goal = thread_goal(thread)?;
    Some(match goal.status {
        GoalWire::Active if shell_thread_live(thread) => GoalState::Checking,
        GoalWire::Active if thread.status == Status::Failed => GoalState::RunFailed,
        GoalWire::Active => GoalState::Active,
        GoalWire::Paused => GoalState::Paused,
        GoalWire::Blocked => GoalState::Blocked,
        GoalWire::UsageLimited | GoalWire::BudgetLimited => GoalState::Limited,
        // A met goal is news until the thread is opened, then the row goes quiet.
        GoalWire::Complete => return has_unseen_completion(thread).then_some(GoalState::Met),
    })
}

/// The thread's `/goal`, when it has one with an objective.
#[must_use]
pub fn thread_goal(thread: &ThreadShell) -> Option<&Goal> {
    thread
        .goal
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|goal| !goal.objective.trim().is_empty())
}

fn terminal(status: Status) -> bool {
    matches!(
        status,
        Status::Completed
            | Status::Interrupted
            | Status::Failed
            | Status::Cancelled
            | Status::RolledBack
    )
}

/// Keeps `candidate` when it is dated and later than the best so far (the first of equals wins).
fn later<'a>(latest: &mut Option<(&'a str, i64)>, candidate: Option<&'a str>) {
    let Some(candidate) = candidate.filter(|c| !c.is_empty()) else {
        return;
    };
    let Some(at) = parse_iso8601_epoch_ms(candidate) else {
        return;
    };
    if latest.is_none_or(|(_, best)| at > best) {
        *latest = Some((candidate, at));
    }
}

/// `resolveThreadActivityTimestamp`: the latest of the last user message and the latest run's
/// request, start and completion; the last update when none of them is dated. The row's time.
#[must_use]
pub fn thread_activity_timestamp(thread: &ThreadShell) -> &str {
    let mut latest: Option<(&str, i64)> = None;
    later(&mut latest, thread.latest_user_message_at.as_deref());
    // `presentThreadShell` gives a thread with no run no `latestRun`.
    if thread.latest_run_id.is_some() {
        later(
            &mut latest,
            thread
                .latest_run_requested_at
                .as_ref()
                .and_then(Option::as_deref),
        );
        later(
            &mut latest,
            thread
                .latest_run_started_at
                .as_ref()
                .and_then(Option::as_deref),
        );
        // An older server leaves the completion out: a finished thread completed when it updated.
        later(
            &mut latest,
            match &thread.latest_run_completed_at {
                Some(completed) => completed.as_deref(),
                None => (thread.status == Status::Idle || terminal(thread.status))
                    .then_some(thread.updated_at.as_str()),
            },
        );
    }
    latest.map_or(thread.updated_at.as_str(), |(at, _)| at)
}

/// The linked-issue badge of a card row: the issue icon and, for one issue its key, else the count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueBadge {
    pub text: String,
    /// The badge's accessible label (`issueLabel`).
    pub label: String,
}

/// `issueBadge`: none for a thread with no linked issue.
#[must_use]
pub fn issue_badge(thread: &ThreadShell) -> Option<IssueBadge> {
    let issues = thread.issues.as_deref().unwrap_or_default();
    let first = issues.first()?;
    if let [_] = issues {
        return Some(IssueBadge {
            text: first.display_key.clone(),
            label: format!("Issue {}: {}", first.display_key, first.title),
        });
    }
    let count = issues.len();
    Some(IssueBadge {
        text: count.to_string(),
        label: format!("{count} linked issues"),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_threads::thread;

    /// The attention and goal replay every client runs: `conn-ffi` and desktop's `conn-app`
    /// include the same file and map their own badges onto the same names.
    const ATTENTION_FIXTURE: &str = include_str!("../tests/fixtures/sidebar_attention_goal.json");

    fn attention_name(attention: Option<RowAttention>) -> Option<&'static str> {
        Some(match attention? {
            RowAttention::Approval => "approval",
            RowAttention::Question => "question",
            RowAttention::Goal(GoalState::Checking) => "goal_checking",
            RowAttention::Goal(GoalState::Active) => "goal_active",
            RowAttention::Goal(GoalState::Paused) => "goal_paused",
            RowAttention::Goal(GoalState::Limited) => "goal_limited",
            RowAttention::Goal(GoalState::Met) => "goal_met",
            RowAttention::Goal(GoalState::Blocked) => "goal_blocked",
            RowAttention::Goal(GoalState::RunFailed) => "goal_run_failed",
            RowAttention::Failed => "failed",
            RowAttention::Waiting => "waiting",
            RowAttention::Working => "working",
            RowAttention::Done => "done",
        })
    }

    #[test]
    fn row_attention_replays_the_shared_attention_and_goal_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(ATTENTION_FIXTURE).expect("fixture is JSON");
        let cases = fixture["cases"].as_array().expect("fixture has cases");
        assert!(cases.len() >= 40, "the fixture covers the whole ladder");
        let mut seen = std::collections::BTreeSet::new();
        for case in cases {
            let name = case["name"].as_str().expect("case name");
            let mut value = fixture["base"].clone();
            for (key, patch) in case["thread"].as_object().expect("thread patch") {
                value[key] = patch.clone();
            }
            let thread: ThreadShell = conn_contract::from_json(value)
                .unwrap_or_else(|error| panic!("{name} does not decode: {error}"));
            let child = match case["child"].as_str() {
                None => None,
                Some("approval") => Some(PendingSubagentRequest::Approval),
                Some("user_input") => Some(PendingSubagentRequest::UserInput),
                Some(other) => panic!("{name}: unknown child request {other}"),
            };
            let actual = attention_name(row_attention(&thread, child));
            assert_eq!(actual, case["expect"].as_str(), "case {name}");
            // The goal's state reads the same alone as inside the ladder.
            if let Some(RowAttention::Goal(goal)) = row_attention(&thread, child) {
                assert_eq!(goal_state(&thread), Some(goal), "case {name} goal");
            }
            seen.insert(actual.unwrap_or("none"));
        }
        for expected in [
            "approval",
            "question",
            "goal_checking",
            "goal_active",
            "goal_paused",
            "goal_limited",
            "goal_met",
            "goal_blocked",
            "goal_run_failed",
            "failed",
            "waiting",
            "working",
            "done",
            "none",
        ] {
            assert!(
                seen.contains(expected),
                "the fixture never reaches {expected}"
            );
        }
    }

    fn with_tasks(kinds: &[(&str, bool)]) -> ThreadShell {
        let tasks: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(|(i, (kind, awaited))| {
                let mut task = json!({ "kind": kind, "taskId": format!("t{i}") });
                if *awaited {
                    task["awaited"] = json!(true);
                }
                task
            })
            .collect();
        thread("t", "p", |value| {
            value["status"] = json!("completed");
            value["pendingBackgroundTasks"] = json!(tasks);
        })
    }

    #[test]
    fn a_subagent_or_background_task_holds_the_thread_at_idle() {
        assert!(parks_at_idle(&with_tasks(&[("subagent", false)])));
        assert!(parks_at_idle(&with_tasks(&[("background_task", false)])));
    }

    #[test]
    fn a_command_or_monitor_holds_it_only_when_awaited() {
        assert!(!parks_at_idle(&with_tasks(&[
            ("command", false),
            ("monitor", false)
        ])));
        assert!(parks_at_idle(&with_tasks(&[("command", true)])));
        assert!(parks_at_idle(&with_tasks(&[("monitor", true)])));
    }

    #[test]
    fn no_background_work_or_a_failed_thread_does_not_park() {
        assert!(!parks_at_idle(&thread("t", "p", |_| {})));
        let failed = thread("t", "p", |value| {
            value["status"] = json!("failed");
            value["pendingBackgroundTasks"] = json!([{ "kind": "subagent", "taskId": "s" }]);
        });
        assert!(!parks_at_idle(&failed));
    }

    #[test]
    fn the_row_time_is_the_latest_of_the_message_and_the_run() {
        let thread = thread("t", "p", |value| {
            value["status"] = json!("completed");
            value["latestRunId"] = json!("run-1");
            value["latestUserMessageAt"] = json!("2026-11-23T10:00:00.000Z");
            value["latestRunRequestedAt"] = json!("2026-11-23T10:01:00.000Z");
            value["latestRunStartedAt"] = json!("2026-11-23T10:02:00.000Z");
            value["latestRunCompletedAt"] = json!("2026-11-23T10:30:00.000Z");
            value["updatedAt"] = json!("2026-11-23T12:00:00.000Z");
        });
        assert_eq!(
            thread_activity_timestamp(&thread),
            "2026-11-23T10:30:00.000Z"
        );
    }

    #[test]
    fn a_later_user_message_beats_an_older_run() {
        let thread = thread("t", "p", |value| {
            value["latestRunId"] = json!("run-1");
            value["latestRunCompletedAt"] = json!("2026-11-23T10:30:00.000Z");
            value["latestUserMessageAt"] = json!("2026-11-23T11:00:00.000Z");
        });
        assert_eq!(
            thread_activity_timestamp(&thread),
            "2026-11-23T11:00:00.000Z"
        );
    }

    #[test]
    fn a_thread_with_nothing_dated_shows_when_it_was_updated() {
        let thread = thread("t", "p", |value| {
            value["updatedAt"] = json!("2026-11-20T08:00:00.000Z");
        });
        assert_eq!(
            thread_activity_timestamp(&thread),
            "2026-11-20T08:00:00.000Z"
        );
    }

    #[test]
    fn a_run_is_ignored_when_the_thread_has_none() {
        let thread = thread("t", "p", |value| {
            value["latestRunId"] = json!(null);
            value["latestRunCompletedAt"] = json!("2026-11-23T10:30:00.000Z");
            value["updatedAt"] = json!("2026-11-20T08:00:00.000Z");
        });
        assert_eq!(
            thread_activity_timestamp(&thread),
            "2026-11-20T08:00:00.000Z"
        );
    }

    #[test]
    fn an_older_server_without_a_completion_dates_a_finished_run_by_its_update() {
        let finished = thread("t", "p", |value| {
            value["status"] = json!("completed");
            value["latestRunId"] = json!("run-1");
            value["updatedAt"] = json!("2026-11-23T09:00:00.000Z");
        });
        assert_eq!(
            thread_activity_timestamp(&finished),
            "2026-11-23T09:00:00.000Z"
        );
        let running = thread("t", "p", |value| {
            value["status"] = json!("running");
            value["latestRunId"] = json!("run-1");
            value["latestRunStartedAt"] = json!("2026-11-23T08:00:00.000Z");
            value["updatedAt"] = json!("2026-11-23T09:00:00.000Z");
        });
        assert_eq!(
            thread_activity_timestamp(&running),
            "2026-11-23T08:00:00.000Z"
        );
    }

    fn issue(key: &str, title: &str) -> serde_json::Value {
        json!({
            "tracker": "github", "host": "github.com", "scope": "nckrtl/conn", "key": key,
            "projectId": "p", "url": "https://github.com/nckrtl/conn/issues/1", "source": "agent",
            "linkedAt": "2026-11-23T10:00:00.000Z", "displayKey": format!("#{key}"), "title": title
        })
    }

    #[test]
    fn the_issue_badge_names_one_issue_and_counts_several() {
        assert!(issue_badge(&thread("t", "p", |_| {})).is_none());
        let one = thread("t", "p", |v| {
            v["issues"] = json!([issue("7", "Fix the thing")])
        });
        assert_eq!(
            issue_badge(&one),
            Some(IssueBadge {
                text: "#7".to_owned(),
                label: "Issue #7: Fix the thing".to_owned()
            })
        );
        let three = thread("t", "p", |v| {
            v["issues"] = json!([issue("1", "a"), issue("2", "b"), issue("3", "c")]);
        });
        assert_eq!(
            issue_badge(&three),
            Some(IssueBadge {
                text: "3".to_owned(),
                label: "3 linked issues".to_owned()
            })
        );
    }

    #[derive(Clone, Copy)]
    enum WireStamp<'a> {
        Absent,
        Null,
        Text(&'a str),
    }

    fn thread_with_stamps(completed: WireStamp<'_>, visited: WireStamp<'_>) -> ThreadShell {
        thread("t-unread", "p", |value| {
            let Some(map) = value.as_object_mut() else {
                panic!("test thread JSON must be an object");
            };
            match completed {
                WireStamp::Absent => {
                    map.remove("latestRunCompletedAt");
                }
                WireStamp::Null => {
                    map.insert("latestRunCompletedAt".to_owned(), serde_json::Value::Null);
                }
                WireStamp::Text(stamp) => {
                    map.insert("latestRunCompletedAt".to_owned(), json!(stamp));
                }
            }
            match visited {
                WireStamp::Absent => {
                    map.remove("lastVisitedAt");
                }
                WireStamp::Null => {
                    map.insert("lastVisitedAt".to_owned(), serde_json::Value::Null);
                }
                WireStamp::Text(stamp) => {
                    map.insert("lastVisitedAt".to_owned(), json!(stamp));
                }
            }
        })
    }

    #[test]
    fn unseen_completion_matches_all_23_replay_pairs_and_shell_replacements() {
        use WireStamp::{Absent, Null, Text};

        let a = "2026-11-22T09:05:00.500Z";
        let b = "2026-11-22T09:05:00.499Z";
        let c = "2026-11-22T09:05:01.000Z";
        let d = "2026-11-22T09:05:00.999Z";

        let cases = [
            ("same_second_mark", Text(a), Text(b), true),
            ("equal", Text(a), Text(a), false),
            (
                "equal_offset",
                Text(a),
                Text("2026-11-22T10:05:00.500+01:00"),
                false,
            ),
            ("reversed", Text(b), Text(a), false),
            (
                "before_boundary",
                Text(d),
                Text("2026-11-22T09:05:00.998Z"),
                true,
            ),
            ("across_boundary", Text(c), Text(d), true),
            ("across_boundary_reversed", Text(d), Text(c), false),
            (
                "after_boundary",
                Text("2026-11-22T09:05:01.001Z"),
                Text(c),
                true,
            ),
            (
                "whole_second_later",
                Text(c),
                Text("2026-11-22T09:05:00.000Z"),
                true,
            ),
            ("missing_completion", Absent, Text(b), false),
            ("missing_visit", Text(a), Absent, false),
            ("missing_both", Absent, Absent, false),
            ("null_completion", Null, Text(b), false),
            ("null_visit", Text(a), Null, false),
            ("null_both", Null, Null, false),
            ("malformed_completion", Text("bad-time"), Text(b), false),
            ("malformed_visit", Text(a), Text("bad-time"), true),
            ("malformed_both", Text("bad-time"), Text("bad-time"), false),
            ("cached_read", Text(a), Text(a), false),
            ("replacement_mark", Text(a), Text(b), true),
            ("replacement_visit", Text(a), Text(c), false),
            ("cached_unread", Text(c), Text(d), true),
            ("replacement_running", Null, Text(d), false),
        ];

        assert_eq!(cases.len(), 23, "must cover all 23 replay pairs");

        let mut cached = thread_with_stamps(Absent, Absent);
        assert!(
            !has_unseen_completion(&cached),
            "initial empty shell is not unread"
        );
        for (name, completed, visited, expected) in cases {
            let _prior = std::mem::replace(&mut cached, thread_with_stamps(completed, visited));
            assert_eq!(
                has_unseen_completion(&cached),
                expected,
                "case {name} unread mismatch"
            );
        }
    }

    #[test]
    fn unseen_completion_compares_absolute_instants_across_valid_offsets() {
        use WireStamp::Text;

        for (name, completed, visited, expected) in [
            (
                "positive_offset_1ms_later",
                "2026-11-22T10:05:00.500+01:00",
                "2026-11-22T09:05:00.499Z",
                true,
            ),
            (
                "positive_offset_1ms_earlier",
                "2026-11-22T10:05:00.499+01:00",
                "2026-11-22T09:05:00.500Z",
                false,
            ),
            (
                "negative_offset_equal",
                "2026-11-22T09:05:00.500Z",
                "2026-11-22T04:05:00.500-05:00",
                false,
            ),
            (
                "cross_offset_1ms_later",
                "2026-11-22T04:05:00.500-05:00",
                "2026-11-22T10:05:00.499+01:00",
                true,
            ),
            (
                "cross_offset_1ms_earlier",
                "2026-11-22T04:05:00.499-05:00",
                "2026-11-22T10:05:00.500+01:00",
                false,
            ),
            (
                "half_hour_offset_1ms_later",
                "2026-11-22T14:35:00.500+05:30",
                "2026-11-22T09:05:00.499Z",
                true,
            ),
            (
                "half_hour_offset_equal",
                "2026-11-22T14:35:00.500+05:30",
                "2026-11-22T09:05:00.500Z",
                false,
            ),
            (
                "fractional_second_boundary_across_offset",
                "2026-11-22T10:05:01.000+01:00",
                "2026-11-22T09:05:00.999Z",
                true,
            ),
        ] {
            let thread = thread_with_stamps(Text(completed), Text(visited));
            assert_eq!(
                has_unseen_completion(&thread),
                expected,
                "offset case {name} mismatch"
            );
        }
    }
}
