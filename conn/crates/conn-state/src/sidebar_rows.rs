//! What a sidebar thread row says about its thread, as Conn derives it (`SidebarThreadRow.tsx`,
//! `presentThreadShell` in `packages/client-runtime/src/state/models.ts`): what it asks of the
//! user, its goal's state and its Orbit tasks ([`row_attention`]), whether background work parks
//! the thread at idle, whether its latest completion is unseen, the time the row shows, and its
//! linked-issue badge. Plain data in and out, so desktop and the iPhone app share one rule; each
//! client keeps only its own labels, glyphs and colours.

use conn_contract::{
    OrchestrationV2PendingBackgroundTask as BackgroundTask,
    OrchestrationV2PendingRuntimeRequestSummaryKind as RequestKind,
    OrchestrationV2ProviderGoal as Goal, OrchestrationV2ProviderGoalStatus as GoalWire,
    OrchestrationV2ShellThreadStatus as Status,
};

use crate::orbit_tasks::orbit_task_attention;
use crate::thread::parse_iso8601_epoch_ms;
use crate::thread_details::{ThreadRecord, shell_thread_live};
use crate::{PendingSubagentRequest, RunStatus, ThreadShell, ThreadState, TimelineEntry};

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
/// waits, work and an unseen completion. While the thread itself is quiet, the Orbit tasks it owns
/// speak in these same states, ahead of the unseen completion. A lost connection is no property of
/// the thread; each client puts it first.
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

/// `resolveSidebarThreadStatus` plus the goal's state, the owned Orbit tasks' and the
/// unseen-completion Done.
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
    if thread.status == Status::Waiting {
        return Some(RowAttention::Waiting);
    }
    if shell_thread_live(thread) {
        return Some(RowAttention::Working);
    }
    orbit_task_attention(thread)
        .or_else(|| has_unseen_completion(thread).then_some(RowAttention::Done))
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

/// What the open thread's own stream says, as [`OpenThreadState::project`] reads it: plain data,
/// so a client replays `tests/fixtures/open_thread_transitions.json` without building a stream.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenTimelineFacts {
    /// The stream has caught up with the server.
    pub synchronized: bool,
    /// A turn runs.
    pub working: bool,
    /// The latest run failed.
    pub failed: bool,
    /// The active provider thread's retained goal field: `None` when omitted, `Some(None)` when
    /// cleared, as [`ThreadState::goal_field`].
    #[serde(with = "goal_field")]
    pub goal: Option<Option<Goal>>,
    /// Approval cards whose runtime request is still pending, in timeline order.
    pub approvals: Vec<TimelineRequest>,
    /// Pending question cards (`user_input_request`), in timeline order.
    pub questions: Vec<TimelineRequest>,
}

/// One pending request card on the timeline.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineRequest {
    /// The timeline entry that carries what the request asks.
    pub entry_id: String,
    /// The server's runtime request id.
    pub request_id: String,
}

/// Reads a goal field so an omitted key stays `None` and `null` becomes `Some(None)`.
mod goal_field {
    use super::Goal;

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<Option<Goal>>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        <Option<Goal> as serde::Deserialize>::deserialize(deserializer).map(Some)
    }
}

impl OpenTimelineFacts {
    /// What `timeline` says about its thread.
    #[must_use]
    pub fn of(timeline: &ThreadState) -> Self {
        crate::visits::entries(timeline.entries.len());
        Self {
            synchronized: timeline.synchronized,
            working: timeline.working,
            failed: timeline
                .latest_run_id()
                .is_some_and(|run| timeline.run_status(run) == Some(RunStatus::Failed)),
            goal: timeline.goal_field().map(|goal| goal.cloned()),
            approvals: timeline
                .pending_approvals()
                .into_iter()
                .map(|approval| TimelineRequest {
                    entry_id: approval.entry_id,
                    request_id: approval.request_id,
                })
                .collect(),
            questions: timeline
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    TimelineEntry::UserInputRequest {
                        id,
                        request_id,
                        pending: true,
                        ..
                    } => Some(TimelineRequest {
                        entry_id: id.clone(),
                        request_id: request_id.clone(),
                    }),
                    _ => None,
                })
                .collect(),
        }
    }
}

/// What the open thread shows, one fact each, read the same way by desktop and the iPhone app.
///
/// The facts are independent: opening a thread whose goal was met clears `unread` while `goal`
/// still reads [`OpenGoalStatus::Complete`] with its objective, and a lost connection changes
/// only `activity`. [`row_attention`] stays the sidebar's one winning badge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenThreadState {
    /// The thread's `/goal`, when it has one with an objective.
    pub goal: Option<GoalFacts>,
    /// What the thread's run does.
    pub activity: OpenActivity,
    /// What the thread, or a child of it, asks of the user.
    pub pending_request: Option<PendingRequestFacts>,
    /// The latest completion came after the last visit.
    pub unread: bool,
}

/// A `/goal` as the open thread shows it: unlike the row's [`GoalState`], a met goal stays met
/// after the thread is seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoalFacts {
    pub objective: String,
    pub status: OpenGoalStatus,
    /// Claude's evaluated turns.
    pub checks: Option<i64>,
    /// Codex's counters.
    pub tokens_used: Option<i64>,
    pub token_budget: Option<i64>,
    pub time_used_seconds: Option<i64>,
}

/// A goal's state on the open thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpenGoalStatus {
    /// A run works toward the goal.
    Checking,
    /// Set, with no run working on it.
    Active,
    Paused,
    Blocked,
    UsageLimited,
    BudgetLimited,
    /// The goal's run failed.
    RunFailed,
    /// Met; it stays so once seen.
    Complete,
}

impl OpenGoalStatus {
    /// The row's badge for this goal state: a met goal shows only while `unread`. It reads the
    /// same as [`goal_state`] for a listed thread.
    #[must_use]
    pub fn row_badge(self, unread: bool) -> Option<GoalState> {
        Some(match self {
            Self::Checking => GoalState::Checking,
            Self::Active => GoalState::Active,
            Self::Paused => GoalState::Paused,
            Self::Blocked => GoalState::Blocked,
            Self::UsageLimited | Self::BudgetLimited => GoalState::Limited,
            Self::RunFailed => GoalState::RunFailed,
            Self::Complete => return unread.then_some(GoalState::Met),
        })
    }
}

/// What the open thread's run does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OpenActivity {
    /// The thread's environment is lost: every other fact is the last one seen.
    Disconnected,
    #[default]
    Idle,
    Working,
    /// Held by work the agent waits on, another thread, or the provider.
    Waiting,
    Failed,
}

/// What a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpenRequestKind {
    Approval,
    Question,
}

/// What the open thread asks of the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRequestFacts {
    pub kind: OpenRequestKind,
    /// A subagent, side chat or delegated task asks; its own stream holds what.
    pub child: bool,
    /// The server's runtime request id, when known.
    pub request_id: Option<String>,
    /// The timeline entry with what the request asks, `None` until the timeline has it.
    pub entry_id: Option<String>,
}

impl PendingRequestFacts {
    /// Whether the open thread can show and answer it now.
    #[must_use]
    pub fn actionable(&self) -> bool {
        self.entry_id.is_some()
    }

    fn own(kind: OpenRequestKind, card: Option<&TimelineRequest>, id: Option<&str>) -> Self {
        Self {
            kind,
            child: false,
            request_id: card
                .map(|c| c.request_id.clone())
                .or_else(|| id.map(str::to_owned)),
            entry_id: card.map(|c| c.entry_id.clone()),
        }
    }

    fn child(kind: OpenRequestKind) -> Self {
        Self {
            kind,
            child: true,
            request_id: None,
            entry_id: None,
        }
    }
}

/// The card for the shell's request `id`: its own, else the latest card of that kind, so what
/// the request asks survives a timeline that numbers it differently.
fn card_for<'a>(cards: &'a [TimelineRequest], id: &str) -> Option<&'a TimelineRequest> {
    cards
        .iter()
        .find(|card| card.request_id == id)
        .or_else(|| cards.last())
}

/// The timeline's own request cards that no longer count as pending: the timeline has not
/// caught up (a cached reopen, a disconnect or a resubscribe) and the shell confirms no request
/// of the thread's own. Such a card may be long answered; a client keeps what the user typed
/// into it, offers it again once the timeline catches up and confirms it, and drops it if not.
#[must_use]
pub fn stale_timeline_requests(
    shell: Option<&ThreadShell>,
    timeline: Option<&OpenTimelineFacts>,
) -> Vec<String> {
    let Some(timeline) = timeline.filter(|t| !t.synchronized) else {
        return Vec::new();
    };
    let confirmed = shell.is_some_and(|thread| {
        thread
            .pending_runtime_request
            .as_ref()
            .is_some_and(|r| r.kind != RequestKind::AuthRefresh)
    });
    if confirmed {
        return Vec::new();
    }
    timeline
        .approvals
        .iter()
        .chain(&timeline.questions)
        .map(|card| card.entry_id.clone())
        .collect()
}

impl OpenThreadState {
    /// The open thread's state from its [`ThreadRecord`] and timeline: a listed thread reads its
    /// shell row, an open-only one its own stream, including the retained goal a cached reopen
    /// keeps before the shell arrives.
    #[must_use]
    pub fn of_record(
        record: Option<ThreadRecord<'_>>,
        timeline: Option<&ThreadState>,
        child: Option<PendingSubagentRequest>,
        connected: bool,
    ) -> Self {
        let mut facts = timeline.map(OpenTimelineFacts::of);
        if let (Some(ThreadRecord::Open(open)), Some(facts)) = (record, facts.as_mut()) {
            facts.goal = open.goal_field().map(|goal| goal.cloned());
        }
        Self::project(
            record.and_then(ThreadRecord::listed),
            facts.as_ref(),
            child,
            connected,
        )
    }

    /// The open thread's state. `shell` is its row when listed; `timeline` what its own stream
    /// says; `child` what a child asks ([`crate::ShellState::subagent_request`]); `connected`
    /// whether its environment is reachable.
    ///
    /// The shell decides the goal, the run and whether the thread asks anything; the timeline
    /// fills in what a question or approval asks. Without a shell row the timeline decides.
    #[must_use]
    pub fn project(
        shell: Option<&ThreadShell>,
        timeline: Option<&OpenTimelineFacts>,
        child: Option<PendingSubagentRequest>,
        connected: bool,
    ) -> Self {
        let (goal, live, failed) = match (shell, timeline) {
            (Some(thread), _) => (
                thread_goal(thread).cloned(),
                shell_thread_live(thread),
                thread.status == Status::Failed,
            ),
            (None, Some(timeline)) => (
                timeline.goal.clone().flatten(),
                timeline.working,
                timeline.failed,
            ),
            (None, None) => (None, false, false),
        };
        let goal = goal
            .filter(|goal| !goal.objective.trim().is_empty())
            .map(|goal| GoalFacts {
                objective: goal.objective.trim().to_owned(),
                status: match goal.status {
                    GoalWire::Active if live => OpenGoalStatus::Checking,
                    GoalWire::Active if failed => OpenGoalStatus::RunFailed,
                    GoalWire::Active => OpenGoalStatus::Active,
                    GoalWire::Paused => OpenGoalStatus::Paused,
                    GoalWire::Blocked => OpenGoalStatus::Blocked,
                    GoalWire::UsageLimited => OpenGoalStatus::UsageLimited,
                    GoalWire::BudgetLimited => OpenGoalStatus::BudgetLimited,
                    GoalWire::Complete => OpenGoalStatus::Complete,
                },
                checks: goal.checks,
                tokens_used: goal.tokens_used,
                token_budget: goal.token_budget.flatten(),
                time_used_seconds: goal.time_used_seconds,
            });
        let activity = if !connected {
            OpenActivity::Disconnected
        } else {
            match (shell, timeline) {
                (Some(thread), _) => shell_activity(thread),
                (None, Some(timeline)) if timeline.failed => OpenActivity::Failed,
                (None, Some(timeline)) if timeline.working => OpenActivity::Working,
                _ => OpenActivity::Idle,
            }
        };
        Self {
            goal,
            activity,
            pending_request: pending_request(shell, timeline, child),
            unread: shell.is_some_and(has_unseen_completion),
        }
    }
}

fn shell_activity(thread: &ThreadShell) -> OpenActivity {
    if thread.status == Status::Failed {
        OpenActivity::Failed
    } else if parks_at_idle(thread) || thread.status == Status::Waiting {
        OpenActivity::Waiting
    } else if matches!(
        thread.status,
        Status::Preparing | Status::Queued | Status::Starting | Status::Running
    ) {
        OpenActivity::Working
    } else {
        OpenActivity::Idle
    }
}

/// An approval before a question, the thread's own before a child's, as [`row_attention`].
///
/// The shell says whether the thread asks; the timeline holds what it asks. A card the shell
/// does not confirm counts only from a synchronized timeline: a question a cached or recovering
/// timeline still shows may be long answered, and the timeline settles it once it catches up.
fn pending_request(
    shell: Option<&ThreadShell>,
    timeline: Option<&OpenTimelineFacts>,
    child: Option<PendingSubagentRequest>,
) -> Option<PendingRequestFacts> {
    let empty = OpenTimelineFacts::default();
    let cards = timeline.unwrap_or(&empty);
    let own = shell.and_then(|thread| {
        thread
            .pending_runtime_request
            .as_ref()
            .filter(|r| r.kind != RequestKind::AuthRefresh)
    });
    let shell_approval = own.filter(|r| r.kind != RequestKind::UserInput);
    let shell_question = own.filter(|r| r.kind == RequestKind::UserInput);
    // What the timeline alone says, once it has caught up.
    let unconfirmed = |kind, list: &[TimelineRequest]| {
        list.last()
            .filter(|_| cards.synchronized)
            .map(|card| PendingRequestFacts::own(kind, Some(card), None))
    };
    if let Some(request) = shell_approval {
        return Some(PendingRequestFacts::own(
            OpenRequestKind::Approval,
            card_for(&cards.approvals, &request.id),
            Some(&request.id),
        ));
    }
    if own.is_none()
        && let Some(approval) = unconfirmed(OpenRequestKind::Approval, &cards.approvals)
    {
        return Some(approval);
    }
    if child == Some(PendingSubagentRequest::Approval) {
        return Some(PendingRequestFacts::child(OpenRequestKind::Approval));
    }
    if let Some(request) = shell_question {
        return Some(PendingRequestFacts::own(
            OpenRequestKind::Question,
            card_for(&cards.questions, &request.id),
            Some(&request.id),
        ));
    }
    if let Some(question) = unconfirmed(OpenRequestKind::Question, &cards.questions) {
        return Some(question);
    }
    (child == Some(PendingSubagentRequest::UserInput))
        .then(|| PendingRequestFacts::child(OpenRequestKind::Question))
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

    /// Older servers and saved shells still carry `blockedOnThreadWait`. It decodes, is dropped
    /// and moves no thread; background work the agent waits on still does.
    #[test]
    fn a_legacy_thread_wait_is_ignored_while_awaited_work_still_waits() {
        for legacy in [json!(true), json!(false), json!(null)] {
            let running = thread("t", "p", |value| {
                value["status"] = json!("running");
                value["blockedOnThreadWait"] = legacy.clone();
            });
            assert_eq!(row_attention(&running, None), Some(RowAttention::Working));
            assert_eq!(shell_activity(&running), OpenActivity::Working);
            let saved = serde_json::to_value(&running).expect("thread encodes");
            assert!(saved.get("blockedOnThreadWait").is_none(), "{saved}");

            let parked = thread("t", "p", |value| {
                value["status"] = json!("running");
                value["blockedOnThreadWait"] = legacy.clone();
                value["pendingBackgroundTasks"] = json!([{ "kind": "subagent", "taskId": "s" }]);
            });
            assert_eq!(row_attention(&parked, None), Some(RowAttention::Waiting));
            assert_eq!(shell_activity(&parked), OpenActivity::Waiting);
        }
    }

    /// The open-thread replay every client runs: `conn-app` and `conn-ffi` include the same file.
    const OPEN_THREAD_FIXTURE: &str =
        include_str!("../tests/fixtures/open_thread_transitions.json");

    fn goal_status_name(status: OpenGoalStatus) -> &'static str {
        match status {
            OpenGoalStatus::Checking => "checking",
            OpenGoalStatus::Active => "active",
            OpenGoalStatus::Paused => "paused",
            OpenGoalStatus::Blocked => "blocked",
            OpenGoalStatus::UsageLimited => "usage_limited",
            OpenGoalStatus::BudgetLimited => "budget_limited",
            OpenGoalStatus::RunFailed => "run_failed",
            OpenGoalStatus::Complete => "complete",
        }
    }

    fn activity_name(activity: OpenActivity) -> &'static str {
        match activity {
            OpenActivity::Disconnected => "disconnected",
            OpenActivity::Idle => "idle",
            OpenActivity::Working => "working",
            OpenActivity::Waiting => "waiting",
            OpenActivity::Failed => "failed",
        }
    }

    /// The four facts of `state` in the fixture's words.
    fn open_state_json(state: &OpenThreadState) -> serde_json::Value {
        json!({
            "goal": state.goal.as_ref().map(|goal| json!({
                "objective": goal.objective,
                "status": goal_status_name(goal.status),
            })),
            "activity": activity_name(state.activity),
            "pendingRequest": state.pending_request.as_ref().map(|request| json!({
                "kind": match request.kind {
                    OpenRequestKind::Approval => "approval",
                    OpenRequestKind::Question => "question",
                },
                "child": request.child,
                "requestId": request.request_id,
                "entryId": request.entry_id,
            })),
            "unread": state.unread,
        })
    }

    #[test]
    fn open_thread_transitions_replay_the_shared_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(OPEN_THREAD_FIXTURE).expect("fixture is JSON");
        let steps = fixture["steps"].as_array().expect("fixture has steps");
        let mut phases = std::collections::BTreeSet::new();
        for step in steps {
            let name = step["name"].as_str().expect("step name");
            phases.insert(step["phase"].as_str().expect("phase").to_owned());
            let shell: Option<ThreadShell> = step["shell"].as_object().map(|patch| {
                let mut value = fixture["base"].clone();
                for (key, field) in patch {
                    value[key] = field.clone();
                }
                conn_contract::from_json(value)
                    .unwrap_or_else(|error| panic!("{name}: shell does not decode: {error}"))
            });
            let timeline: Option<OpenTimelineFacts> = (!step["timeline"].is_null()).then(|| {
                serde_json::from_value(step["timeline"].clone())
                    .unwrap_or_else(|error| panic!("{name}: timeline does not decode: {error}"))
            });
            let child = match step["child"].as_str() {
                None => None,
                Some("approval") => Some(PendingSubagentRequest::Approval),
                Some("user_input") => Some(PendingSubagentRequest::UserInput),
                Some(other) => panic!("{name}: unknown child request {other}"),
            };
            let connected = step["connected"].as_bool().expect("connected");
            let state =
                OpenThreadState::project(shell.as_ref(), timeline.as_ref(), child, connected);
            let expect = &step["expect"];
            let mut actual = open_state_json(&state);
            actual["listed"] = json!(shell.is_some());
            actual["staleTimelineRequests"] =
                json!(stale_timeline_requests(shell.as_ref(), timeline.as_ref()));
            actual["sidebar"] = json!(
                shell
                    .as_ref()
                    .and_then(|thread| attention_name(row_attention(thread, child)))
            );
            assert_eq!(&actual, expect, "step {name}");
            // The open goal reads as the row's goal badge for a listed thread.
            if let (Some(thread), Some(goal)) = (&shell, &state.goal) {
                assert_eq!(
                    goal.status.row_badge(state.unread),
                    goal_state(thread),
                    "step {name}: row badge"
                );
            }
        }
        for phase in [
            "cold_start",
            "cached_reopen",
            "disconnect",
            "recovery",
            "shell_only",
        ] {
            assert!(phases.contains(phase), "the fixture never covers {phase}");
        }
    }

    #[test]
    fn a_seen_met_goal_keeps_its_objective_while_unread_clears() {
        let met = |visited: &str| {
            thread("t", "p", |value| {
                value["providerInstanceId"] = json!("codex");
                value["status"] = json!("completed");
                value["latestRunId"] = json!("run-1");
                value["latestRunCompletedAt"] = json!("2026-12-01T10:05:00.000Z");
                value["lastVisitedAt"] = json!(visited);
                value["goal"] = json!({ "objective": " Ship it ", "status": "complete" });
            })
        };
        let unseen =
            OpenThreadState::project(Some(&met("2026-12-01T10:00:00.000Z")), None, None, true);
        let seen =
            OpenThreadState::project(Some(&met("2026-12-01T10:06:00.000Z")), None, None, true);
        assert!(unseen.unread && !seen.unread);
        for state in [&unseen, &seen] {
            let goal = state
                .goal
                .as_ref()
                .expect("a met goal stays on the open thread");
            assert_eq!(
                (goal.objective.as_str(), goal.status),
                ("Ship it", OpenGoalStatus::Complete)
            );
        }
        assert_eq!(goal_state(&met("2026-12-01T10:06:00.000Z")), None);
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
