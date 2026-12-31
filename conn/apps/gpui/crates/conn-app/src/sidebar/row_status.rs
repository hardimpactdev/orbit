//! The status a sidebar row shows over its mark, and the badge each status draws
//! (`RowStatusBadge.tsx` in the desktop lab).
//!
//! Priority, highest first (Nick, 2026-12-06):
//! 1. Disconnected: the row's environment is switched on but lost, so every other status is stale.
//! 2. The thread's attention, by `conn-state`'s shared ladder ([`row_attention`]), which the
//!    iPhone app reads too: approval, then question, then the goal's state, then failed, the
//!    waits, working, the Orbit tasks the thread owns and an unseen done. Only the labels,
//!    glyphs and colours live here.
//!
//! [`row_attention`]: conn_state::sidebar_rows::row_attention

use std::collections::HashSet;

use conn_state::environments::Origins;
pub(crate) use conn_state::sidebar_rows::{GoalState as GoalBadge, thread_goal};
use conn_state::sidebar_rows::{RowAttention, row_attention};
use conn_state::{PendingSubagentRequest, ThreadShell};
use conn_theme::{Rgba, Tokens};

/// The status at the top-right corner of the row's mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowStatus {
    /// The environment the thread lives on is switched on but lost.
    Disconnected,
    Working,
    /// The thread pursues a `/goal`: the goal's state wins over the run's.
    Goal(GoalBadge),
    Waiting,
    Approval,
    Input,
    Failed,
    Done,
}

impl RowStatus {
    /// Native agents may have no run or shell row. In that case the parent owns the status.
    pub(crate) fn from_agent(state: conn_state::thread_details::ThreadAgentState) -> Option<Self> {
        use conn_state::thread_details::ThreadAgentState as Agent;
        match state {
            Agent::Running => Some(Self::Working),
            Agent::Waiting => Some(Self::Waiting),
            Agent::Failed => Some(Self::Failed),
            Agent::Done | Agent::Idle | Agent::Stopped => None,
        }
    }

    /// Whether the badge turns: work in progress.
    #[must_use]
    pub(crate) fn turns(self) -> bool {
        matches!(self, Self::Working | Self::Goal(GoalBadge::Checking))
    }

    /// The status a row keeps over what its working agents say about it: the working-child rule
    /// turns any other status into Waiting.
    #[must_use]
    pub(crate) fn beats_working_children(self) -> bool {
        matches!(
            self,
            Self::Disconnected | Self::Approval | Self::Input | Self::Goal(_) | Self::Failed
        )
    }
}

/// The badge a status draws over the thread mark: its label, glyph and colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Badge {
    pub(crate) label: &'static str,
    pub(crate) glyph: &'static str,
    pub(crate) color: Rgba,
}

const DASHED_DOT: &str = "superhero/circle-dashed-dot.svg";

/// The badge `status` draws, or `None` for Done. Blue is work, green is done, pink is the goal and
/// red is failure or a lost connection.
#[must_use]
pub(crate) fn status_badge(status: RowStatus, tokens: &Tokens) -> Option<Badge> {
    let badge = |label, glyph, color| {
        Some(Badge {
            label,
            glyph,
            color,
        })
    };
    match status {
        RowStatus::Disconnected => badge("Disconnected", "superhero/fast.svg", tokens.destructive),
        RowStatus::Working => badge("Working", DASHED_DOT, tokens.info),
        RowStatus::Goal(goal) => match goal {
            GoalBadge::Checking => badge("Goal", DASHED_DOT, tokens.goal),
            GoalBadge::Active => badge("Goal set", DASHED_DOT, tokens.goal),
            GoalBadge::Paused => badge("Goal paused", "superhero/pause.svg", tokens.goal),
            GoalBadge::Limited => badge("Goal hit a limit", "superhero/warning.svg", tokens.goal),
            GoalBadge::Met => badge("Goal met", "superhero/check-circle.svg", tokens.success),
            GoalBadge::Blocked => badge(
                "Goal blocked",
                "superhero/error-circle.svg",
                tokens.destructive,
            ),
            GoalBadge::RunFailed => badge(
                "Goal run failed",
                "superhero/error-circle.svg",
                tokens.destructive,
            ),
        },
        RowStatus::Waiting | RowStatus::Approval => {
            badge("Waiting", "superhero/clock.svg", tokens.muted_foreground)
        }
        RowStatus::Input => badge("Question", "superhero/help.svg", tokens.warning),
        RowStatus::Failed => badge("Failed", "superhero/error-circle.svg", tokens.destructive),
        RowStatus::Done => None,
    }
}

/// [`resolve_listed_row_status`] for a thread whose subagents ask nothing.
#[must_use]
#[cfg(test)]
pub(crate) fn resolve_row_status(thread: &ThreadShell) -> Option<RowStatus> {
    resolve_listed_row_status(thread, None)
}

/// The row's status by `conn-state`'s shared [`row_attention`] ladder. What a subagent, side
/// chat or delegated task asks of the user counts as the thread's own request
/// (`pendingSubagentRequest`). A lost connection is no property of the thread; the sidebar puts
/// it first ([`Offline`]).
#[must_use]
pub(crate) fn resolve_listed_row_status(
    thread: &ThreadShell,
    subagent: Option<PendingSubagentRequest>,
) -> Option<RowStatus> {
    row_attention(thread, subagent).map(RowStatus::from)
}

impl From<RowAttention> for RowStatus {
    fn from(attention: RowAttention) -> Self {
        match attention {
            RowAttention::Approval => Self::Approval,
            RowAttention::Question => Self::Input,
            RowAttention::Goal(goal) => Self::Goal(goal),
            RowAttention::Failed => Self::Failed,
            RowAttention::Waiting => Self::Waiting,
            RowAttention::Working => Self::Working,
            RowAttention::Done => Self::Done,
        }
    }
}

#[cfg(test)]
fn has_unseen_completion(thread: &ThreadShell) -> bool {
    conn_state::sidebar_rows::has_unseen_completion(thread)
}

/// The environments that are switched on but lost, so their rows wear the Disconnected badge.
/// Environments switched off and those connected only on demand are never here.
#[derive(Debug, Default)]
pub(crate) struct Offline<'a> {
    /// Where each thread of the list lives, when it spans linked environments.
    pub(crate) origins: Option<&'a Origins>,
    /// The primary connection is lost.
    pub(crate) primary: bool,
    /// Linked environments that are lost, by id.
    pub(crate) linked: HashSet<String>,
}

impl Offline<'_> {
    /// Whether the environment `thread_id` lives on is lost.
    #[must_use]
    pub(crate) fn holds(&self, thread_id: &str) -> bool {
        match self.origins {
            Some(origins) if origins.is_linked_thread(thread_id) => self
                .linked
                .contains(origins.environment_of_thread(thread_id)),
            _ => self.primary,
        }
    }
}

#[cfg(test)]
mod tests {
    use conn_contract::OrchestrationV2PendingRuntimeRequestSummary as Request;
    use conn_contract::OrchestrationV2PendingRuntimeRequestSummaryKind as Kind;
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;
    use conn_theme::Tokens;

    use super::*;

    fn request(kind: Kind) -> Option<Request> {
        Some(Request {
            id: "req".to_owned(),
            kind,
            created_at: "2026-11-21T00:54:00.000Z".to_owned(),
            blocking: Some(true),
            user_only: None,
        })
    }

    fn goal(status: &str) -> Option<Option<conn_contract::OrchestrationV2ProviderGoal>> {
        Some(Some(
            serde_json::from_value(serde_json::json!({
                "objective": "Ship the sidebar goal badge",
                "status": status,
            }))
            .expect("goal decodes"),
        ))
    }

    /// A fixture thread with no request, no background work and no goal.
    fn quiet_thread() -> ThreadShell {
        let shell = crate::fixture::demo_shell_state();
        let mut thread = shell
            .find_thread("thread-sqlite-wal")
            .expect("fixture thread")
            .clone();
        thread.pending_runtime_request = None;
        thread.pending_background_tasks = None;
        thread.goal = None;
        thread
    }

    /// Completed after it was last visited.
    fn unseen(thread: &mut ThreadShell) {
        thread.status = Status::Completed;
        thread.activity_run_status = None;
        thread.latest_run_completed_at = Some(Some("2026-11-21T02:00:00.000Z".to_owned()));
        thread.last_visited_at = Some(Some("2026-11-21T01:00:00.000Z".to_owned()));
    }

    #[test]
    fn agent_badges_follow_the_list_through_run_and_request_transitions() {
        use super::super::thread_list::SidebarAgents;
        use conn_state::thread_details::ThreadAgentState as Agent;

        let mut thread = quiet_thread();
        thread.activity_run_status = None;
        thread.latest_run_completed_at = None;
        let check = |child: &ThreadShell, offline: Offline<'_>, expected| {
            let mut shell = conn_state::ShellState::default();
            shell.threads.push(child.clone());
            let agents = SidebarAgents::from_subagents(
                &shell,
                |_| std::iter::empty::<&conn_state::SubagentRecord>(),
                offline,
            );
            let actual = agents.agent_status(
                &shell,
                "parent",
                &child.id,
                None,
                Agent::from_shell(child.status),
            );
            assert_eq!(actual, expected);
            assert_eq!(actual, agents.thread_status(&shell, child));
        };
        for (status, expected) in [
            (Status::Running, Some(RowStatus::Working)),
            (Status::Waiting, Some(RowStatus::Waiting)),
            (Status::Completed, None),
            (Status::Running, Some(RowStatus::Working)),
            (Status::Failed, Some(RowStatus::Failed)),
        ] {
            thread.status = status;
            check(&thread, Offline::default(), expected);
            assert_eq!(RowStatus::from_agent(Agent::from_shell(status)), expected);
        }
        thread.status = Status::Running;
        thread.pending_runtime_request = request(Kind::UserInput);
        check(&thread, Offline::default(), Some(RowStatus::Input));
        thread.pending_runtime_request = None;
        check(&thread, Offline::default(), Some(RowStatus::Working));
        for (wire, run, badge) in [
            ("active", Status::Running, GoalBadge::Checking),
            ("active", Status::Idle, GoalBadge::Active),
            ("paused", Status::Running, GoalBadge::Paused),
            ("usage_limited", Status::Running, GoalBadge::Limited),
            ("budget_limited", Status::Running, GoalBadge::Limited),
            ("blocked", Status::Running, GoalBadge::Blocked),
            ("active", Status::Failed, GoalBadge::RunFailed),
        ] {
            thread.status = run;
            thread.goal = goal(wire);
            check(&thread, Offline::default(), Some(RowStatus::Goal(badge)));
        }
        unseen(&mut thread);
        thread.goal = goal("complete");
        check(
            &thread,
            Offline::default(),
            Some(RowStatus::Goal(GoalBadge::Met)),
        );
        thread.last_visited_at = thread.latest_run_completed_at.clone();
        check(&thread, Offline::default(), None);
        thread.goal = goal("blocked");
        thread.pending_runtime_request = request(Kind::Permission);
        check(&thread, Offline::default(), Some(RowStatus::Approval));
        check(
            &thread,
            Offline {
                primary: true,
                ..Offline::default()
            },
            Some(RowStatus::Disconnected),
        );
        // A quiet thread shows its Orbit task, and a lost connection replaces that too.
        thread.goal = None;
        thread.pending_runtime_request = None;
        thread.orbit_tasks = Some(vec![crate::fixture::orbit_task("implementing")]);
        check(&thread, Offline::default(), Some(RowStatus::Working));
        check(
            &thread,
            Offline {
                primary: true,
                ..Offline::default()
            },
            Some(RowStatus::Disconnected),
        );
    }

    /// `conn-state`'s shared attention and goal replay, read through desktop's row status.
    const ATTENTION_FIXTURE: &str = include_str!(
        "../../../../../../crates/conn-state/tests/fixtures/sidebar_attention_goal.json"
    );

    fn row_name(status: Option<RowStatus>) -> Option<&'static str> {
        Some(match status? {
            RowStatus::Approval => "approval",
            RowStatus::Input => "question",
            RowStatus::Goal(GoalBadge::Checking) => "goal_checking",
            RowStatus::Goal(GoalBadge::Active) => "goal_active",
            RowStatus::Goal(GoalBadge::Paused) => "goal_paused",
            RowStatus::Goal(GoalBadge::Limited) => "goal_limited",
            RowStatus::Goal(GoalBadge::Met) => "goal_met",
            RowStatus::Goal(GoalBadge::Blocked) => "goal_blocked",
            RowStatus::Goal(GoalBadge::RunFailed) => "goal_run_failed",
            RowStatus::Failed => "failed",
            RowStatus::Waiting => "waiting",
            RowStatus::Working => "working",
            RowStatus::Done => "done",
            RowStatus::Disconnected => "disconnected",
        })
    }

    #[test]
    fn row_status_replays_the_shared_attention_and_goal_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(ATTENTION_FIXTURE).expect("fixture is JSON");
        let cases = fixture["cases"].as_array().expect("fixture has cases");
        assert!(cases.len() >= 40, "the fixture covers the whole ladder");
        for case in cases {
            let name = case["name"].as_str().expect("case name");
            let mut value = fixture["base"].clone();
            for (key, patch) in case["thread"].as_object().expect("thread patch") {
                value[key] = patch.clone();
            }
            let thread: ThreadShell = serde_json::from_value(value)
                .unwrap_or_else(|error| panic!("{name} does not decode: {error}"));
            let subagent = match case["child"].as_str() {
                None => None,
                Some("approval") => Some(PendingSubagentRequest::Approval),
                Some("user_input") => Some(PendingSubagentRequest::UserInput),
                Some(other) => panic!("{name}: unknown child request {other}"),
            };
            assert_eq!(
                row_name(resolve_listed_row_status(&thread, subagent)),
                case["expect"].as_str(),
                "case {name}"
            );
        }
    }

    #[test]
    fn a_pending_request_resolves_to_input_or_approval_unless_auth_refresh() {
        let mut thread = quiet_thread();
        thread.pending_runtime_request = request(Kind::UserInput);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Input));
        thread.pending_runtime_request = request(Kind::Permission);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Approval));
        thread.pending_runtime_request = request(Kind::McpElicitation);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Approval));
        thread.pending_runtime_request = request(Kind::AuthRefresh);
        assert_ne!(resolve_row_status(&thread), Some(RowStatus::Approval));
    }

    /// Approval comes before Question, and neither hides the other: with an approval and a
    /// question both pending, the row shows the approval; once it is answered, the question.
    #[test]
    fn approval_shows_before_question_and_the_question_follows_once_the_approval_is_answered() {
        let mut thread = quiet_thread();
        thread.status = Status::Running;
        // The thread's own approval and a subagent's question.
        thread.pending_runtime_request = request(Kind::Permission);
        let question = Some(PendingSubagentRequest::UserInput);
        assert_eq!(
            resolve_listed_row_status(&thread, question),
            Some(RowStatus::Approval)
        );
        thread.pending_runtime_request = None;
        assert_eq!(
            resolve_listed_row_status(&thread, question),
            Some(RowStatus::Input),
            "the question shows once the approval is answered"
        );
        // The thread's own question and a subagent's approval.
        thread.pending_runtime_request = request(Kind::UserInput);
        assert_eq!(
            resolve_listed_row_status(&thread, Some(PendingSubagentRequest::Approval)),
            Some(RowStatus::Approval)
        );
        assert_eq!(
            resolve_listed_row_status(&thread, None),
            Some(RowStatus::Input),
            "the question shows once the subagent's approval is answered"
        );
    }

    #[test]
    fn requests_beat_the_goal_and_the_goal_beats_failure_and_both_waits() {
        let mut thread = quiet_thread();
        thread.status = Status::Running;
        thread.goal = goal("blocked");
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.pending_runtime_request = request(Kind::UserInput);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Input));
        thread.pending_runtime_request = request(Kind::Permission);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Approval));
        thread.pending_runtime_request = None;
        for (subagent, status) in [
            (PendingSubagentRequest::UserInput, RowStatus::Input),
            (PendingSubagentRequest::Approval, RowStatus::Approval),
        ] {
            assert_eq!(
                resolve_listed_row_status(&thread, Some(subagent)),
                Some(status)
            );
        }
        // An auth refresh is no request of the user's.
        thread.pending_runtime_request = request(Kind::AuthRefresh);
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.pending_runtime_request = None;

        // A server wait and parked work: the goal still shows.
        thread.status = Status::Waiting;
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.status = Status::Running;
        thread.pending_background_tasks = Some(Some(vec![
            serde_json::from_value(serde_json::json!({ "kind": "subagent", "taskId": "s" }))
                .expect("task decodes"),
        ]));
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.pending_background_tasks = None;
        // A failed run.
        thread.status = Status::Failed;
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
    }

    #[test]
    fn the_goal_state_maps_onto_its_badge() {
        let mut thread = quiet_thread();
        thread.status = Status::Running;
        for (wire, live, failed) in [
            ("active", GoalBadge::Checking, GoalBadge::RunFailed),
            ("paused", GoalBadge::Paused, GoalBadge::Paused),
            ("blocked", GoalBadge::Blocked, GoalBadge::Blocked),
            ("usage_limited", GoalBadge::Limited, GoalBadge::Limited),
            ("budget_limited", GoalBadge::Limited, GoalBadge::Limited),
        ] {
            thread.goal = goal(wire);
            thread.status = Status::Running;
            assert_eq!(
                resolve_row_status(&thread),
                Some(RowStatus::Goal(live)),
                "{wire} while a run works"
            );
            thread.status = Status::Failed;
            assert_eq!(
                resolve_row_status(&thread),
                Some(RowStatus::Goal(failed)),
                "{wire} after a failed run"
            );
        }
        // Active with no run: still.
        thread.goal = goal("active");
        thread.status = Status::Completed;
        thread.activity_run_status = None;
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Active))
        );
        // Cleared: back to the run's status.
        thread.status = Status::Running;
        let blank = Some(Some(
            serde_json::from_value(serde_json::json!({ "objective": "  ", "status": "active" }))
                .expect("goal decodes"),
        ));
        for cleared in [Some(None), None, blank] {
            thread.goal = cleared;
            assert_eq!(resolve_row_status(&thread), Some(RowStatus::Working));
        }
    }

    /// A met goal is news like an unseen Done: it shows until the thread is opened, then the row
    /// has no badge.
    #[test]
    fn a_met_goal_shows_until_the_thread_is_opened() {
        let mut thread = quiet_thread();
        thread.goal = goal("complete");
        unseen(&mut thread);
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Met))
        );
        // Opened after the run completed.
        thread.last_visited_at = Some(Some("2026-11-21T03:00:00.000Z".to_owned()));
        assert_eq!(resolve_row_status(&thread), None);
        // A new run on a met goal is plain work.
        thread.status = Status::Running;
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Working));
    }

    #[test]
    fn work_the_agent_waits_on_parks_a_finished_thread_at_waiting() {
        let task =
            |json: serde_json::Value| -> conn_contract::OrchestrationV2PendingBackgroundTask {
                serde_json::from_value(json).expect("task decodes")
            };
        let mut thread = quiet_thread();
        thread.status = Status::Completed;
        thread.activity_run_status = None;
        thread.latest_run_completed_at = Some(Some("2026-11-21T01:00:00.000Z".to_owned()));
        thread.last_visited_at = Some(Some("2026-11-21T02:00:00.000Z".to_owned()));
        assert_eq!(
            resolve_row_status(&thread),
            None,
            "a visited, finished thread is quiet"
        );

        thread.pending_background_tasks = Some(Some(vec![task(
            serde_json::json!({ "kind": "subagent", "taskId": "s" }),
        )]));
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Waiting));

        thread.pending_background_tasks = Some(Some(vec![task(
            serde_json::json!({ "kind": "command", "taskId": "c" }),
        )]));
        assert_eq!(
            resolve_row_status(&thread),
            None,
            "a command the agent does not wait on holds nothing"
        );
        thread.pending_background_tasks = Some(Some(vec![task(
            serde_json::json!({ "kind": "command", "taskId": "c", "awaited": true }),
        )]));
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Waiting));

        // A failure is not parked.
        thread.status = Status::Failed;
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Failed));
    }

    #[test]
    fn an_unseen_finished_run_reads_done_and_draws_no_badge() {
        let mut thread = quiet_thread();
        unseen(&mut thread);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Done));
        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("a theme"));
        assert_eq!(status_badge(RowStatus::Done, &tokens), None);
    }

    #[test]
    fn unseen_completion_preserves_milliseconds_and_offsets_across_23_replay_pairs() {
        let a = "2026-11-22T09:05:00.500Z";
        let b = "2026-11-22T09:05:00.499Z";
        let c = "2026-11-22T09:05:01.000Z";
        let d = "2026-11-22T09:05:00.999Z";
        let text = |s: &str| Some(Some(s.to_owned()));

        let cases = [
            ("same_second_mark", text(a), text(b), true),
            ("equal", text(a), text(a), false),
            (
                "equal_offset",
                text(a),
                text("2026-11-22T10:05:00.500+01:00"),
                false,
            ),
            ("reversed", text(b), text(a), false),
            (
                "before_boundary",
                text(d),
                text("2026-11-22T09:05:00.998Z"),
                true,
            ),
            ("across_boundary", text(c), text(d), true),
            ("across_boundary_reversed", text(d), text(c), false),
            (
                "after_boundary",
                text("2026-11-22T09:05:01.001Z"),
                text(c),
                true,
            ),
            (
                "whole_second_later",
                text(c),
                text("2026-11-22T09:05:00.000Z"),
                true,
            ),
            ("missing_completion", None, text(b), false),
            ("missing_visit", text(a), None, false),
            ("missing_both", None, None, false),
            ("null_completion", Some(None), text(b), false),
            ("null_visit", text(a), Some(None), false),
            ("null_both", Some(None), Some(None), false),
            ("malformed_completion", text("bad-time"), text(b), false),
            ("malformed_visit", text(a), text("bad-time"), true),
            ("malformed_both", text("bad-time"), text("bad-time"), false),
            ("cached_read", text(a), text(a), false),
            ("replacement_mark", text(a), text(b), true),
            ("replacement_visit", text(a), text(c), false),
            ("cached_unread", text(c), text(d), true),
            ("replacement_running", Some(None), text(d), false),
        ];

        assert_eq!(cases.len(), 23, "must replay all 23 pairs");

        let mut cached = quiet_thread();
        cached.status = Status::Completed;
        cached.activity_run_status = None;
        cached.latest_run_completed_at = None;
        cached.last_visited_at = None;
        assert!(
            !has_unseen_completion(&cached),
            "initial quiet thread without timestamps is not unread"
        );
        for (name, completed, visited, expected) in cases {
            let mut next = quiet_thread();
            next.status = Status::Completed;
            next.activity_run_status = None;
            next.latest_run_completed_at = completed;
            next.last_visited_at = visited;
            let _prior = std::mem::replace(&mut cached, next);
            assert_eq!(
                has_unseen_completion(&cached),
                expected,
                "desktop has_unseen_completion mismatch on {name}"
            );
            assert_eq!(
                resolve_row_status(&cached),
                expected.then_some(RowStatus::Done),
                "desktop resolve_row_status mismatch on {name}"
            );
        }

        // Valid offsets with 1 ms separation, met goal, and priority preservation.
        cached.latest_run_completed_at = text("2026-11-22T10:05:00.500+01:00");
        cached.last_visited_at = text(b);
        assert_eq!(resolve_row_status(&cached), Some(RowStatus::Done));

        cached.latest_run_completed_at = text(a);
        cached.last_visited_at = text(b);
        cached.goal = goal("complete");
        assert_eq!(
            resolve_row_status(&cached),
            Some(RowStatus::Goal(GoalBadge::Met)),
            "same-second mark keeps a met goal visible until visited"
        );
        cached.last_visited_at = text(a);
        assert_eq!(resolve_row_status(&cached), None);

        cached.goal = None;
        cached.last_visited_at = text(b);
        cached.status = Status::Running;
        assert_eq!(
            resolve_row_status(&cached),
            Some(RowStatus::Working),
            "running priority still beats unseen Done"
        );
    }

    /// Blue is work, green is done, pink is the goal, red is failure or a lost connection, in
    /// light and dark; every glyph ships.
    #[test]
    fn each_badge_has_its_glyph_and_colour_in_light_and_dark() {
        for theme_id in ["dark-ocean", "conn-light"] {
            let tokens = Tokens::derive(&conn_theme::theme_by_id(theme_id).expect("a theme"));
            let dashed = "superhero/circle-dashed-dot.svg";
            for (status, label, glyph, color) in [
                (RowStatus::Working, "Working", dashed, tokens.info),
                (
                    RowStatus::Goal(GoalBadge::Checking),
                    "Goal",
                    dashed,
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Active),
                    "Goal set",
                    dashed,
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Paused),
                    "Goal paused",
                    "superhero/pause.svg",
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Limited),
                    "Goal hit a limit",
                    "superhero/warning.svg",
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Met),
                    "Goal met",
                    "superhero/check-circle.svg",
                    tokens.success,
                ),
                (
                    RowStatus::Goal(GoalBadge::Blocked),
                    "Goal blocked",
                    "superhero/error-circle.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Goal(GoalBadge::RunFailed),
                    "Goal run failed",
                    "superhero/error-circle.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Disconnected,
                    "Disconnected",
                    "superhero/fast.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Failed,
                    "Failed",
                    "superhero/error-circle.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Input,
                    "Question",
                    "superhero/help.svg",
                    tokens.warning,
                ),
                (
                    RowStatus::Waiting,
                    "Waiting",
                    "superhero/clock.svg",
                    tokens.muted_foreground,
                ),
                (
                    RowStatus::Approval,
                    "Waiting",
                    "superhero/clock.svg",
                    tokens.muted_foreground,
                ),
            ] {
                assert_eq!(
                    status_badge(status, &tokens),
                    Some(Badge {
                        label,
                        glyph,
                        color
                    }),
                    "{theme_id} {status:?}"
                );
                assert!(
                    gpui_kit::AssetSource::load(&crate::superhero::AppAssets, glyph)
                        .ok()
                        .flatten()
                        .is_some(),
                    "{glyph} ships"
                );
            }
            assert_ne!(tokens.goal, tokens.info, "{theme_id}");
            assert_ne!(tokens.goal, tokens.success, "{theme_id}");
            assert_ne!(tokens.goal, tokens.destructive, "{theme_id}");
        }
    }

    #[test]
    fn only_work_in_progress_turns() {
        let turning: Vec<_> = [
            RowStatus::Disconnected,
            RowStatus::Working,
            RowStatus::Goal(GoalBadge::Checking),
            RowStatus::Goal(GoalBadge::Active),
            RowStatus::Goal(GoalBadge::Paused),
            RowStatus::Goal(GoalBadge::Met),
            RowStatus::Waiting,
            RowStatus::Approval,
            RowStatus::Input,
            RowStatus::Failed,
            RowStatus::Done,
        ]
        .into_iter()
        .filter(|status| status.turns())
        .collect();
        assert_eq!(
            turning,
            [RowStatus::Working, RowStatus::Goal(GoalBadge::Checking)]
        );
    }

    #[test]
    fn a_thread_is_offline_when_its_own_environment_is_lost() {
        let mut shells = conn_state::environments::LinkedShells::default();
        shells.ensure("mini", "mini");
        shells.restore(
            "mini",
            crate::ui_tests::linked_mini_shell("/tmp/mini", "On mini"),
        );
        let merged = shells.merged("nick", "nick", &conn_state::ShellState::default());
        let mut offline = Offline {
            origins: Some(&merged.origins),
            primary: false,
            linked: HashSet::from(["mini".to_owned()]),
        };
        assert!(offline.holds("thread-mini"));
        assert!(!offline.holds("primary-thread"));
        offline.linked.clear();
        offline.primary = true;
        assert!(!offline.holds("thread-mini"));
        assert!(offline.holds("primary-thread"));
        assert!(!Offline::default().holds("primary-thread"));
    }
}
