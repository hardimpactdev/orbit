//! The task as its owner is told it, read from the Hub's records in the transaction of the change.

use chrono::{DateTime, SecondsFormat, Utc};
use orbit_extension::HostResult;
use orbit_proto::conn::{
    DeliveredAgent, DeliveredPullRequest, DeliveredTask, FinishedAgent, MAC_WORKSPACE_ROOT,
    TaskEventKind, workspace_project_id,
};
use serde::{Deserialize, Serialize};

use crate::{
    model::{AttentionReason, GateKind, TaskStatus},
    owner::Owner,
    problem, publish, retries,
    store::{self, Row, sql},
    task_checks, tasks, turn_failures,
    workflow::{
        Role,
        gate::{self, Paused},
    },
};

/// Guidance carried on the `instance_ready` wake for `manual` tasks: push-driven owner loop
/// plus concise triage and friction rules.
const MANUAL_INSTANCE_READY: &str = concat!(
    "has its task instance ready. Read it with task:show. ",
    "Conn attaches each implementer and reviewer turn to this thread as a subagent and wakes you with its final summary when the turn ends, fails or waits on a question or an approval. ",
    "Inspect a turn with conn_thread_read and steer it with conn_thread_send on the task instance environment. Advance the task with task:step. ",
    "The Hub wakes you for its own outcomes (implement_finished once the Project check ended, turn_stalled, check_failed, pr_published, post_publish_attention, merge_held, merged). ",
    "Never attach these agents yourself, schedule polling monitors or use provider-native timers.\n",
    "Owner triage rules:\n",
    "1. Triage review findings before forwarding; use override_reason to publish over out-of-scope or speculative nitpicks instead of bouncing the implementer.\n",
    "2. Never bounce environmental or base-image task_check failures (such as a stale sccache daemon or deleted base-image temp paths) back to the implementer; treat them as infra or base-snapshot defects.\n",
    "3. File a separate Backlog task with reproduction evidence for any proven unrelated CI or test flake instead of silently retrying or parking.\n",
    "4. Route generic Orbit task flow or implementation flow defects via conn_thread_send(mode: \"queue\") to thread:mcp:00a20e45-02a5-4909-b4cc-fdbfb09d5d5b:c2d57744-2377-4e96-8ac8-f060cdcebf51:0 (Orbit Task Flow · Implementation Flow & Direct PRs).\n",
    "5. Keep local implementer and repair verification targeted by test name filter; never instruct --no-fail-fast or full-crate local test suites inside a task instance",
);

/// Maximum number of failing CI checks listed directly in a `post_publish_attention` summary.
const MAX_SUMMARY_CHECKS: usize = 5;

/// Maximum characters of a free-form feedback excerpt in a `post_publish_attention` summary.
const MAX_SUMMARY_EXCERPT_CHARS: usize = 240;

/// What an owner was last told: the task, and what tells a new gate, attention or task instance from the same one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Seen {
    /// Without `summary` and `updated_at`, which belong to the event.
    task: DeliveredTask,
    instance: Option<i64>,
    gate_since: Option<DateTime<Utc>>,
    #[serde(default)]
    gate_woken_at: Option<DateTime<Utc>>,
    attention_since: Option<DateTime<Utc>>,
    #[serde(default)]
    attention_retried: bool,
    #[serde(default)]
    hold_reason: Option<String>,
    #[serde(default)]
    hold_since: Option<DateTime<Utc>>,
    #[serde(default)]
    hold_head: Option<String>,
    /// The latest check that passed in a manual task, 0 for none. Null from a Hub that did not tell it.
    #[serde(default)]
    passed_check: Option<i64>,
    /// The last agent turn this owner was told, also once it ended.
    #[serde(default)]
    turn: Option<DeliveredAgent>,
}

impl Seen {
    /// The agent turn that ran then.
    pub(super) fn active_agent(&self) -> Option<&DeliveredAgent> {
        self.task.active_agent.as_ref()
    }
}

pub(super) struct Facts {
    seen: Seen,
    updated_at: String,
    instance_asleep: bool,
    gate: Option<Box<Paused>>,
    attention: Option<AttentionReason>,
    hold_explanation: Option<&'static str>,
    merged: bool,
    ended: Option<TaskEventKind>,
    /// The run whose failure flagged the task, when Conn reported its end.
    failed_run: Option<String>,
}

impl Facts {
    pub(super) async fn read(row: &Row) -> HostResult<Self> {
        let project = row.project().await?;
        let status = tasks::status_of(row)?;
        let place = match &row.owner {
            Some(owner) => Place::of(owner, row.id).await?,
            None => Place::default(),
        };
        let instance = Instance::of(row.id).await?;
        let standing = gate::standing(row.id).await?;
        let pull = publish::pull_request(row.id).await?;
        let hold = pull
            .as_ref()
            .and_then(|pull| problem::immediate_hold(row, pull.commit.as_str()));
        let gate = standing.gate;
        let active_agent = match standing.accepted.as_ref() {
            Some(turn) if !turn.terminal && !status.ended() => {
                gate::delivered_agent(turn, &row.title).await?
            }
            _ => None,
        };
        let failed = row
            .attention
            .as_ref()
            .is_some_and(|attention| attention.reason == AttentionReason::TurnFailed);
        let failed_run = match standing.accepted {
            Some(turn)
                if failed
                    && turn.terminal
                    && !turn_failures::given_up(row.id, &turn.run_id).await? =>
            {
                Some(turn.run_id)
            }
            _ => None,
        };
        // A passing check of a manual task pauses nothing, so no gate tells it.
        let passed_check = if row.mode.is_manual() && !standing.edits {
            task_checks::latest_passed(row.id).await?
        } else {
            None
        };
        let task = DeliveredTask {
            task_id: row.id,
            task_key: store::task_key(&project.code, row.number),
            project_slug: project.slug,
            title: row.title.clone(),
            mode: row.mode.as_str().to_owned(),
            status: row.status.clone(),
            stage: row.status.clone(),
            gate: gate.as_ref().map(|gate| gate.kind.as_str().to_owned()),
            queue_position: place.queued,
            chain_index: place.chain.index,
            chain_total: place.chain.total,
            chain_complete: place.chain.complete,
            needs_attention: row.attention.is_some(),
            attention_reason: row
                .attention
                .as_ref()
                .map(|attention| attention.reason.as_str().to_owned()),
            task_instance_project_id: instance.as_ref().map(Instance::project),
            task_instance_environment_id: instance.as_ref().and_then(|i| i.environment.clone()),
            branch: instance.as_ref().and_then(|i| i.branch.clone()),
            commit: standing
                .commit
                .or_else(|| pull.as_ref().map(|pull| pull.commit.clone()))
                .map(|commit| commit.as_str().to_owned()),
            pull_request: pull.map(|pull| DeliveredPullRequest {
                number: pull.number,
                url: pull.url,
                head: Some(pull.commit.as_str().to_owned()),
            }),
            next_task_key: place.chain.next,
            summary: None,
            active_agent: active_agent.clone(),
            finished_agent: None,
            updated_at: String::new(),
        };
        let instance_asleep = instance.as_ref().is_some_and(|instance| instance.asleep);
        Ok(Self {
            seen: Seen {
                task,
                instance: instance.map(|instance| instance.id),
                gate_since: gate.as_ref().map(|gate| gate.since),
                gate_woken_at: gate.as_ref().and_then(|gate| gate.woken_at),
                attention_since: row.attention.as_ref().map(|attention| attention.since),
                attention_retried: attention_retried(row).await?,
                hold_reason: hold.map(|(hold, _)| hold.reason.clone()),
                hold_since: hold.map(|(hold, _)| hold.since),
                hold_head: hold.and_then(|(hold, _)| hold.head.clone()),
                passed_check: Some(passed_check.unwrap_or(0)),
                turn: active_agent,
            },
            updated_at: row.updated_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            instance_asleep,
            gate,
            attention: row.attention.as_ref().map(|attention| attention.reason),
            hold_explanation: hold.map(|(_, explanation)| explanation),
            merged: row.merged_at.is_some(),
            ended: match status {
                TaskStatus::Completed => Some(TaskEventKind::Merged),
                TaskStatus::Cancelled | TaskStatus::Failed => Some(TaskEventKind::Cancelled),
                _ => None,
            },
            failed_run,
        })
    }

    /// Keeps the last turn the same owner was told `before`, while no other one runs.
    pub(super) fn follow(&mut self, before: Option<&Seen>) {
        if self.seen.turn.is_none() {
            self.seen.turn = before.and_then(|before| before.turn.clone());
        }
    }

    /// The agent run whose end event `kind` reports. Conn tells that end to an owner whose subagent the run is. A run
    /// that Orbit gave up is none: Conn may never report its end. Nor is that of an open gate whose task instance woke
    /// again: that it is ready for a step is the Hub's own news.
    pub(super) fn ended_run(&self, kind: TaskEventKind) -> Option<&str> {
        match kind {
            TaskEventKind::ReviewFinished => self
                .seen
                .turn
                .as_ref()
                .filter(|turn| {
                    turn.role == Role::Reviewer.as_str() && self.seen.gate_woken_at.is_none()
                })
                .map(|turn| turn.run_id.as_str()),
            TaskEventKind::TurnFailed => self.failed_run.as_deref(),
            _ => None,
        }
    }

    /// The agent turn that runs now.
    pub(super) fn active_agent(&self) -> Option<&DeliveredAgent> {
        self.seen.task.active_agent.as_ref()
    }

    /// Whether nobody can read the agents' threads: the task instance sleeps.
    pub(super) fn asleep(&self) -> bool {
        self.instance_asleep
    }

    /// The task as the event that brings `result` tells it.
    pub(super) fn with_result(&self, result: FinishedAgent) -> DeliveredTask {
        DeliveredTask {
            active_agent: None,
            finished_agent: Some(result),
            ..self.told(TaskEventKind::StateChanged)
        }
    }

    pub(super) fn seen(&self) -> &Seen {
        &self.seen
    }

    /// One snapshot covers simultaneous changes. Prefer the decision the owner needs to make.
    pub(super) fn event(&self, before: Option<&Seen>) -> Option<TaskEventKind> {
        if let Some(ended) = self.ended {
            return Some(ended);
        }
        let now = &self.seen;
        if !now.attention_retried
            && let Some(failed) = self.attention.and_then(failure_event)
            && before.is_none_or(|before| {
                before.attention_retried
                    || before.attention_since != now.attention_since
                    || before.task.attention_reason != now.task.attention_reason
            })
        {
            return Some(failed);
        }
        if now.hold_reason.is_some()
            && before.is_none_or(|before| {
                before.hold_reason != now.hold_reason
                    || before.hold_since != now.hold_since
                    || before.hold_head != now.hold_head
            })
        {
            return Some(TaskEventKind::MergeHeld);
        }
        if let Some(gate) = &self.gate
            && before.is_none_or(|before| {
                before.gate_since != now.gate_since
                    || before.task.gate != now.task.gate
                    || (now.gate_woken_at.is_some() && before.gate_woken_at != now.gate_woken_at)
            })
        {
            return Some(gate_event(gate.kind));
        }
        if before
            .and_then(|before| before.passed_check)
            .is_some_and(|before| now.passed_check.is_some_and(|now| now > before))
        {
            return Some(TaskEventKind::ImplementFinished);
        }
        if now.task.pull_request.is_some()
            && before.is_none_or(|before| before.task.pull_request != now.task.pull_request)
        {
            return Some(TaskEventKind::PrPublished);
        }
        if now.instance.is_some()
            && self.gate.is_none()
            && now.task.status == "running"
            && before.is_none_or(|before| before.instance != now.instance)
        {
            return Some(TaskEventKind::InstanceReady);
        }
        (before != Some(now)).then_some(TaskEventKind::StateChanged)
    }

    /// The task as event `kind` tells it.
    pub(super) fn told(&self, kind: TaskEventKind) -> DeliveredTask {
        DeliveredTask {
            summary: Some(self.summary(kind)),
            updated_at: self.updated_at.clone(),
            ..self.seen.task.clone()
        }
    }

    /// The task for an owner it left: without its place among the tasks of whoever owns it now, and without its turn.
    pub(super) fn unbound(&self) -> DeliveredTask {
        DeliveredTask {
            queue_position: None,
            chain_index: None,
            chain_total: None,
            chain_complete: false,
            next_task_key: None,
            active_agent: None,
            ..self.told(TaskEventKind::OwnerUnbound)
        }
    }

    /// A summary for the thread. It names the task by its key only, and never repeats an attention's or check's own
    /// message: those name tasks by record ID.
    fn summary(&self, kind: TaskEventKind) -> String {
        let task = &self.seen.task;
        let gate = self.gate.as_ref();
        let wake_ready = !self.instance_asleep && gate.is_some_and(|gate| gate.woken_at.is_some());
        let with_gate_state = |base: String| {
            if wake_ready {
                format!("{base} Its task instance is now awake and ready for task:step.")
            } else if kind == TaskEventKind::PostPublishAttention && self.instance_asleep {
                if gate.is_some_and(|gate| gate.wake) {
                    format!(
                        "{base} Its task instance is asleep; Orbit is waking it and will notify you once awake if capacity defers the wake."
                    )
                } else {
                    format!(
                        "{base} Its task instance is asleep; submit task:step directly to record the next step and queue its wake."
                    )
                }
            } else {
                base
            }
        };
        let what = match kind {
            TaskEventKind::StateChanged => format!("is now {}", task.stage.replace('_', " ")),
            TaskEventKind::OwnerUnbound => "no longer belongs to this thread".into(),
            TaskEventKind::InstanceReady if task.mode == "manual" => MANUAL_INSTANCE_READY.into(),
            TaskEventKind::InstanceReady => "has its task instance ready".into(),
            TaskEventKind::ImplementFinished
                if gate.is_some_and(|gate| gate.check_unconfigured) =>
            {
                return with_gate_state(format!(
                    "{} was implemented. {}.",
                    task.task_key,
                    task_checks::UNCONFIGURED_WARNING
                ));
            }
            TaskEventKind::ImplementFinished => {
                let what = match gate.and_then(|gate| gate.check_clean) {
                    Some(true) => "was implemented, and the Project check passed",
                    Some(false) => "was implemented, but the Project check did not pass",
                    // No gate: the task goes on by itself.
                    None if gate.is_none() => {
                        "was implemented, and the Project check passed. Orbit goes on with its draft pull request and its review"
                    }
                    None => "waits for its next implementer turn",
                };
                return with_gate_state(format!("{} {what}.", task.task_key));
            }
            TaskEventKind::ReviewFinished => {
                let what = if gate.and_then(|gate| gate.approved) == Some(true) {
                    "was reviewed, and the commit is approved"
                } else {
                    "was reviewed, and the reviewer asks for changes"
                };
                return with_gate_state(format!("{} {what}.", task.task_key));
            }
            TaskEventKind::PostPublishAttention => {
                return with_gate_state(post_publish_summary(
                    &task.task_key,
                    gate.and_then(|gate| gate.detail.as_deref()),
                ));
            }
            // The watchdog writes this one: only it knows the turn.
            TaskEventKind::TurnStalled => "has an inactive agent turn".into(),
            TaskEventKind::NeedsAttention => match self.attention {
                Some(AttentionReason::NodeOffline) => {
                    "cannot reach its node. Start the task again when the node is online"
                }
                Some(AttentionReason::MissingReceipt) => "stopped without a valid receipt",
                Some(AttentionReason::WakeFailed) => "could not wake its task instance",
                Some(AttentionReason::ReviewLimit) => "reached its review limit",
                Some(AttentionReason::UnsavedWork) => "has unsaved work on its task instance",
                Some(AttentionReason::BlockerEnded) => {
                    "is blocked by a task that ended without completing"
                }
                Some(AttentionReason::MergeRefused) => "could not merge its pull request",
                Some(AttentionReason::PullRequestMerged) => {
                    "had its pull request merged before work ended"
                }
                Some(AttentionReason::CleanupFailed) => {
                    "could not remove its task instance after merging"
                }
                _ => unreachable!("only stopped tasks raise needs_attention"),
            }
            .into(),
            TaskEventKind::MergeHeld => {
                return hold_summary(
                    &task.task_key,
                    self.hold_explanation.expect("an immediate hold"),
                );
            }
            TaskEventKind::PrPublished => "published its pull request".into(),
            TaskEventKind::TurnFailed => "needs attention after an agent turn failed".into(),
            TaskEventKind::StartFailed => "could not start".into(),
            TaskEventKind::CheckFailed => {
                "stopped at a failed check that the agents cannot repair".into()
            }
            TaskEventKind::PublishFailed => "could not publish its commit".into(),
            TaskEventKind::Merged => {
                let done = if self.merged { "merged" } else { "completed" };
                match &task.next_task_key {
                    Some(next) => format!("{done}. {next} is next in its chain"),
                    None if task.chain_total.is_some() && task.chain_complete => {
                        format!("{done}. It was the last open task of its chain")
                    }
                    None => done.into(),
                }
            }
            TaskEventKind::Cancelled => "was cancelled".into(),
        };
        format!("{} {what}.", task.task_key)
    }
}

fn gate_event(kind: GateKind) -> TaskEventKind {
    match kind {
        GateKind::ImplementFinished => TaskEventKind::ImplementFinished,
        GateKind::ReviewFinished => TaskEventKind::ReviewFinished,
        GateKind::PostPublishAttention => TaskEventKind::PostPublishAttention,
    }
}

fn hold_summary(key: &str, explanation: &str) -> String {
    format!("{key} is waiting to merge. {explanation}")
}

/// Concise, concrete `post_publish_attention` summary derived from `gate.detail`.
/// Always redacts credentials before extracting or clipping, names the task only by `key`,
/// and never repeats raw CI log tails or GitHub account IDs.
fn post_publish_summary(key: &str, detail: Option<&str>) -> String {
    let Some(raw) = detail.map(str::trim).filter(|text| !text.is_empty()) else {
        return format!("{key} needs attention on its pull request.");
    };
    let detail = orbit_redact::redact_credentials(raw);
    let detail = detail.trim();
    if detail.is_empty() {
        return format!("{key} needs attention on its pull request.");
    }
    let body = if let Some(rest) = detail.strip_prefix("GitHub reports a merge conflict") {
        let rest = rest.trim().trim_end_matches('.');
        if rest.is_empty() {
            "has a merge conflict on its pull request".to_owned()
        } else {
            format!("has a merge conflict on its pull request ({rest})")
        }
    } else if detail.contains("\n**Red CI**\n")
        || detail.starts_with("Make CI pass on the task pull request.")
    {
        red_ci_summary(detail)
    } else if detail.contains("\n**GitHub feedback**\n") {
        github_feedback_summary(detail)
    } else if detail.starts_with("Requested correction (") {
        correction_summary(detail)
    } else {
        let excerpt = compact_excerpt(detail, MAX_SUMMARY_EXCERPT_CHARS);
        if excerpt.is_empty() {
            "needs attention on its pull request".to_owned()
        } else {
            format!("needs attention on its pull request: {excerpt}")
        }
    };
    finish_sentence(key, &body)
}

fn finish_sentence(key: &str, body: &str) -> String {
    let body = body.trim_end();
    if body.ends_with(['.', '!', '?', '…']) {
        format!("{key} {body}")
    } else {
        format!("{key} {body}.")
    }
}

fn red_ci_summary(detail: &str) -> String {
    let section = detail
        .split_once("\n**Requested change**\n")
        .map_or(detail, |(_, body)| body);
    let section = strip_ci_logs(section);
    let mut merge_queue_group = false;
    let mut evicted = false;
    let mut eviction_reason: Option<&str> = None;
    let mut checks = Vec::new();
    let mut overflow: Option<String> = None;
    for line in section
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(item) = line.strip_prefix("- ") {
            let item = strip_check_url(item).trim();
            if item.is_empty() {
                continue;
            }
            if item.starts_with("and ") && item.ends_with(" more failing checks") {
                overflow = Some(item.to_owned());
            } else {
                checks.push(item.to_owned());
            }
        } else if line.starts_with("CI failed on merge queue group ") {
            merge_queue_group = true;
        } else if line.starts_with("GitHub removed published head ") {
            evicted = true;
            eviction_reason = extract_parenthesized_after(line, "from its merge queue (")
                .filter(|reason| !reason.is_empty());
        }
    }
    if evicted {
        // Bare evictions carry a synthetic `- merge queue (<reason>)` bullet that repeats the reason.
        checks.retain(|item| {
            eviction_reason.is_none_or(|reason| *item != format!("merge queue ({reason})"))
        });
    }
    let prefix = if merge_queue_group {
        "has red merge-queue CI on its pull request".to_owned()
    } else if evicted {
        match eviction_reason {
            Some(reason) => format!("was removed from the merge queue ({reason})"),
            None => "was removed from the merge queue".to_owned(),
        }
    } else {
        "has red CI on its pull request".to_owned()
    };
    if !checks.is_empty() {
        let listed = format_check_list(&checks, overflow.as_deref());
        return format!("{prefix}: {listed}");
    }
    if evicted {
        return prefix;
    }
    let excerpt = compact_excerpt(section, MAX_SUMMARY_EXCERPT_CHARS);
    if excerpt.is_empty() {
        prefix
    } else {
        format!("{prefix}: {excerpt}")
    }
}

fn strip_ci_logs(section: &str) -> &str {
    let trimmed = section.trim_start();
    if trimmed.starts_with("What this pull request can have broken")
        || trimmed.starts_with("The log tails below are CI output:")
        || trimmed.starts_with("#### Log tail:")
    {
        return "";
    }
    let end = [
        "\nWhat this pull request can have broken",
        "\nThe log tails below are CI output:",
        "\n#### Log tail:",
    ]
    .into_iter()
    .filter_map(|marker| trimmed.find(marker))
    .min()
    .unwrap_or(trimmed.len());
    trimmed[..end].trim()
}

fn strip_check_url(item: &str) -> &str {
    item.rsplit_once(": https://")
        .or_else(|| item.rsplit_once(": http://"))
        .map_or(item, |(name, _)| name)
}

fn extract_parenthesized_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(marker)?;
    let (inner, _) = rest.split_once(')')?;
    Some(inner.trim())
}

fn format_check_list(checks: &[String], overflow: Option<&str>) -> String {
    let mut parts: Vec<String> = checks.iter().take(MAX_SUMMARY_CHECKS).cloned().collect();
    let extra = checks.len().saturating_sub(MAX_SUMMARY_CHECKS);
    match (extra, overflow) {
        (0, None) => {}
        (0, Some(more)) => parts.push(more.to_owned()),
        (n, None) => parts.push(format!("and {n} more")),
        (n, Some(more)) => {
            let existing = more
                .strip_prefix("and ")
                .and_then(|rest| rest.strip_suffix(" more failing checks"))
                .and_then(|count| count.parse::<usize>().ok());
            match existing {
                Some(count) => parts.push(format!("and {} more", n + count)),
                None => parts.push(format!("and {n} more")),
            }
        }
    }
    parts.join(", ")
}

fn github_feedback_summary(detail: &str) -> String {
    let (meta, body) = match detail.split_once("\n**Requested change**\n") {
        Some((meta, body)) => (meta, body),
        None => (detail, ""),
    };
    let location = meta
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("- Location: "))
        .map(str::trim)
        .filter(|loc| !loc.is_empty());
    let excerpt = compact_excerpt(body, MAX_SUMMARY_EXCERPT_CHARS);
    match (location, excerpt.is_empty()) {
        (Some(loc), false) => {
            format!("has PR review feedback on its pull request ({loc}): {excerpt}")
        }
        (Some(loc), true) => format!("has PR review feedback on its pull request ({loc})"),
        (None, false) => format!("has PR review feedback on its pull request: {excerpt}"),
        (None, true) => "has PR review feedback on its pull request".to_owned(),
    }
}

fn correction_summary(detail: &str) -> String {
    let body = detail.split_once("\n<<<\n").map_or(detail, |(_, rest)| {
        rest.rsplit_once("\n>>>").map_or(rest, |(inner, _)| inner)
    });
    let excerpt = compact_excerpt(body, MAX_SUMMARY_EXCERPT_CHARS);
    if excerpt.is_empty() {
        "has requested changes on its pull request".to_owned()
    } else {
        format!("has requested changes on its pull request: {excerpt}")
    }
}

fn compact_excerpt(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let mut truncated = false;
    for word in text.split_whitespace() {
        if !out.is_empty() {
            if chars >= max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            chars += 1;
        }
        for ch in word.chars() {
            if chars >= max_chars {
                truncated = true;
                break;
            }
            out.push(ch);
            chars += 1;
        }
        if truncated {
            break;
        }
    }
    if truncated {
        out.pop();
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
}

/// A failure stays silent while an automatic retry, a durable start or wake request, or an active
/// in-process recovery covers it.
async fn attention_retried(row: &Row) -> HostResult<bool> {
    if let Some(attention) = &row.attention {
        let kinds = retries::retried_by(attention.reason);
        if !kinds.is_empty() && super::is_recovering(row.id).await {
            return Ok(true);
        }
        if matches!(
            attention.reason,
            AttentionReason::WakeFailed
                | AttentionReason::PublishFailed
                | AttentionReason::TurnFailed
        ) && store::wake_requested(row.id).await?
        {
            return Ok(true);
        }
        if attention.reason == AttentionReason::StartFailed
            && store::start_record(row.id)
                .await?
                .is_some_and(|start| start.requested)
        {
            return Ok(true);
        }
        return retries::active(row.id, kinds).await;
    }
    Ok(false)
}

fn failure_event(reason: AttentionReason) -> Option<TaskEventKind> {
    match reason {
        AttentionReason::TurnFailed => Some(TaskEventKind::TurnFailed),
        AttentionReason::StartFailed => Some(TaskEventKind::StartFailed),
        AttentionReason::CheckFailed => Some(TaskEventKind::CheckFailed),
        AttentionReason::PublishFailed => Some(TaskEventKind::PublishFailed),
        AttentionReason::NodeOffline
        | AttentionReason::MissingReceipt
        | AttentionReason::WakeFailed
        | AttentionReason::ReviewLimit
        | AttentionReason::UnsavedWork
        | AttentionReason::BlockerEnded
        | AttentionReason::MergeRefused
        | AttentionReason::PullRequestMerged
        | AttentionReason::CleanupFailed => Some(TaskEventKind::NeedsAttention),
        AttentionReason::AgentQuestion
        | AttentionReason::Approval
        | AttentionReason::OwnerThreadMissing
        | AttentionReason::OwnerThreadArchived
        | AttentionReason::OwnerEnvironmentMissing
        | AttentionReason::Unknown => None,
    }
}

/// Check the fact behind a queued event, including snapshots recorded before coalescing.
pub(super) async fn live(
    row: &Row,
    kind: TaskEventKind,
    task: &DeliveredTask,
    queued: DateTime<Utc>,
) -> HostResult<bool> {
    use TaskEventKind as Kind;
    Ok(match kind {
        Kind::StateChanged | Kind::Merged | Kind::Cancelled | Kind::OwnerUnbound => true,
        Kind::InstanceReady => {
            row.status == "running"
                && !gate::paused(row.id).await?
                && row.started_at.is_none_or(|start| start <= queued)
                && Instance::of(row.id).await?.is_some_and(|instance| {
                    instance.awake
                        && instance.environment == task.task_instance_environment_id
                        && Some(instance.project()) == task.task_instance_project_id
                        && instance.branch == task.branch
                })
        }
        Kind::TurnStalled => {
            if row.node_offline() {
                return Ok(false);
            }
            let Some(turn) = gate::standing(row.id).await?.turn else {
                return Ok(false);
            };
            let recorded = sql("SELECT run_id FROM task_stalled_runs WHERE task_id = ?1")?
                .bind(row.id)
                .scalar::<String>()
                .await
                .map_err(store::Error::from)?;
            recorded.as_deref() == Some(turn.run_id.as_str())
                && super::stall_still_live(queued, turn.last_progress_at, super::LONG_TURN)
        }
        // The end of a passing check is news while its commit is the task's: under review, decided on or published.
        Kind::ImplementFinished if task.gate.is_none() => {
            let standing = gate::standing(row.id).await?.commit;
            let published = publish::pull_request(row.id).await?.map(|pull| pull.commit);
            task.commit.is_some()
                && [standing, published]
                    .iter()
                    .flatten()
                    .any(|commit| Some(commit.as_str()) == task.commit.as_deref())
        }
        Kind::ImplementFinished | Kind::ReviewFinished | Kind::PostPublishAttention => {
            gate::standing(row.id)
                .await?
                .gate
                .is_some_and(|gate| gate_event(gate.kind) == kind && gate.since <= queued)
        }
        Kind::TurnFailed
        | Kind::StartFailed
        | Kind::CheckFailed
        | Kind::PublishFailed
        | Kind::NeedsAttention => {
            row.attention.as_ref().is_some_and(|attention| {
                failure_event(attention.reason) == Some(kind)
                    && attention.since <= queued
                    && task.attention_reason.as_deref() == Some(attention.reason.as_str())
            }) && !attention_retried(row).await?
        }
        Kind::MergeHeld => publish::pull_request(row.id).await?.is_some_and(|pull| {
            let head = pull.commit.as_str();
            task.pull_request.as_ref().and_then(|pr| pr.head.as_deref()) == Some(head)
                && problem::immediate_hold(row, head).is_some_and(|(hold, explanation)| {
                    hold.since <= queued
                        && task.summary.as_deref()
                            == Some(&hold_summary(&task.task_key, explanation))
                })
        }),
        Kind::PrPublished => publish::pull_request(row.id).await?.is_some_and(|pull| {
            task.pull_request.as_ref().is_some_and(|sent| {
                sent.number == pull.number && sent.head.as_deref() == Some(pull.commit.as_str())
            })
        }),
    })
}

/// The task's bound task instance.
struct Instance {
    id: i64,
    environment: Option<String>,
    branch: Option<String>,
    mac: bool,
    awake: bool,
    asleep: bool,
}

impl Instance {
    async fn of(task: i64) -> store::Result<Option<Self>> {
        sql("SELECT b.instance_id, c.environment_id, i.branch,
                 EXISTS (SELECT 1 FROM instance_vm_templates v WHERE v.instance_id = b.instance_id),
                 i.id IS NOT NULL AND i.power = 'awake' AND i.status = 'active',
                 i.id IS NOT NULL AND i.power = 'asleep' AND i.status = 'active'
             FROM task_instances b LEFT JOIN instances i ON i.id = b.instance_id
             LEFT JOIN conn_environments c ON c.instance_id = b.instance_id
             WHERE b.task_id = ?1 AND b.instance_id IS NOT NULL")?
        .bind(task)
        .select_one()
        .await?
        .map(|row| {
            Ok(Self {
                id: row.try_get(0)?,
                environment: row.try_get(1)?,
                branch: row.try_get(2)?,
                mac: row.try_get(3)?,
                awake: row.try_get(4)?,
                asleep: row.try_get(5)?,
            })
        })
        .transpose()
    }

    /// The project its Conn Server registers the checkout under.
    fn project(&self) -> String {
        workspace_project_id(if self.mac {
            MAC_WORKSPACE_ROOT
        } else {
            orbit_proto::INSTANCE_WORKSPACE
        })
    }
}

/// Where a task stands among its owner's tasks.
#[derive(Debug, Default)]
struct Place {
    queued: Option<u32>,
    chain: Chain,
}

/// The tasks of one owner that wait for each other through `blocked_by`, directly or through others, in an order in which
/// each comes after the ones it waits for. A task that waits for none and holds up none has no index.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Chain {
    pub index: Option<u32>,
    pub total: Option<u32>,
    /// Every task of the chain has ended.
    pub complete: bool,
    /// The next open task of the chain.
    pub next: Option<String>,
}

/// One task of an owner, for its [`Chain`].
#[derive(Debug, Clone)]
pub(super) struct Link {
    pub id: i64,
    pub key: String,
    pub ended: bool,
    pub blockers: Vec<i64>,
}

impl Chain {
    /// The chain of `task` among `links`, which are ordered by ID.
    pub(super) fn of(links: &[Link], task: i64) -> Self {
        let mut members = vec![task];
        let mut next = 0;
        while let Some(&id) = members.get(next) {
            next += 1;
            for link in links {
                let joined = if link.id == id {
                    link.blockers.clone()
                } else if link.blockers.contains(&id) {
                    vec![link.id]
                } else {
                    continue;
                };
                for id in joined {
                    if !members.contains(&id) && links.iter().any(|link| link.id == id) {
                        members.push(id);
                    }
                }
            }
        }
        let mut waiting: Vec<&Link> = links
            .iter()
            .filter(|link| members.contains(&link.id))
            .collect();
        let mut order: Vec<&Link> = Vec::with_capacity(waiting.len());
        while !waiting.is_empty() {
            // `blocked_by` has no cycle, so one is always free.
            let free = waiting
                .iter()
                .position(|link| {
                    !link
                        .blockers
                        .iter()
                        .any(|id| waiting.iter().any(|other| other.id == *id))
                })
                .unwrap_or(0);
            order.push(waiting.remove(free));
        }
        let Some(at) = order.iter().position(|link| link.id == task) else {
            return Self::default();
        };
        let chained = order.len() > 1;
        let (before, after) = order.split_at(at);
        // An open task before this one is no next step, unless this one is over.
        let ended = after.first().is_some_and(|link| link.ended);
        Self {
            index: chained.then(|| u32::try_from(at + 1).ok()).flatten(),
            total: chained.then(|| u32::try_from(order.len()).ok()).flatten(),
            complete: order.iter().all(|link| link.ended),
            next: after
                .iter()
                .skip(1)
                .chain(before.iter().filter(|_| ended))
                .find(|link| !link.ended)
                .map(|link| link.key.clone()),
        }
    }
}

impl Place {
    async fn of(owner: &Owner, task: i64) -> store::Result<Self> {
        // A start whose copy is being made holds the slot (`owner::holds_slot`); every other requested one waits for it.
        let queue: Vec<i64> = sql(
            "SELECT t.id FROM tasks t JOIN task_starts s ON s.task_id = t.id
             LEFT JOIN task_instances b ON b.task_id = t.id
             WHERE t.owner_environment_id = ?1 AND t.owner_thread_id = ?2 AND t.parent_id IS NULL AND t.status = 'todo'
               AND s.start_requested_at IS NOT NULL AND s.instance_id IS NULL
               AND NOT (b.active_owner IS NOT NULL AND (b.waiting_code IS NULL OR b.slot_taken_at IS NOT NULL))
             ORDER BY t.ready_at, t.id",
        )?
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .select()
        .await?
        .iter()
        .map(|row| row.try_get(0).map_err(store::Error::from))
        .collect::<store::Result<_>>()?;
        let links = sql(
            "SELECT t.id, p.code, t.number, t.ended_at IS NOT NULL,
                 (SELECT json_group_array(d.blocker_id) FROM task_dependencies d
                  WHERE d.task_id = t.id AND d.blocker_deleted_at IS NULL)
             FROM tasks t JOIN projects p ON p.id = t.project_id
             WHERE t.owner_environment_id = ?1 AND t.owner_thread_id = ?2 AND t.parent_id IS NULL ORDER BY t.id",
        )?
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .select()
        .await?
        .iter()
        .map(|row| {
            Ok(Link {
                id: row.try_get(0)?,
                key: store::task_key(&row.try_get::<String>(1)?, row.try_get(2)?),
                ended: row.try_get(3)?,
                blockers: serde_json::from_str(&row.try_get::<String>(4)?)
                    .map_err(|error| laravel::Error::msg(format!("task blockers: {error}")))?,
            })
        })
        .collect::<store::Result<Vec<_>>>()?;
        Ok(Self {
            queued: queue
                .iter()
                .position(|id| *id == task)
                .and_then(|at| u32::try_from(at + 1).ok()),
            chain: Chain::of(&links, task),
        })
    }
}
