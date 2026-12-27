//! A merged, parked task can finish without a safety wake or work read unless its Mac VM needs Project teardown steps.
//! Otherwise, before completing or cancelling a task, Hub reads Conn Server's unsaved-work
//! snapshot (`GET /api/orbit/work`, the Orbit Agent's `task.work`) and removes it only when every checkout Hub expects is
//! there and explicitly clean, and no other checkout holds work.
//!
//! Conn Server's own `state` is not taken as proof: a checkout that is not a repository (`work: null`) and an empty list
//! both read `clean` there. Anything else holds the end: dirty, untracked, unpushed or stashed work, a row Conn Server could
//! not read, an unknown state, a truncated list, a missing task checkout, or a read that failed. A held end keeps the
//! task instance and flags `unsaved_work` with what was found. Nothing is committed, pushed, uploaded or discarded.
//!
//! Orbit pushes a task branch from Hub, so the guest has no remote-tracking ref for it and Conn Server counts its
//! published commits as unpushed. In a task checkout they count as saved only when HEAD, on its checked-out branch, is
//! the commit Orbit recorded as published and every unpushed commit on any local branch is one of HEAD's.
//!
//! A sleeping task instance is woken at most once per end for this check (doc 331, Option A): the end records its
//! pending teardown and the spent safety wake, releases the task lock and lets the wake ([`crate::wake`]) run without it,
//! within [`TEARDOWN_SAFETY_WAKE_TIMEOUT`]. The wake's end takes the task lock again and runs the end once more. A wake
//! that fails or times out holds the end as unknown work; no retry and no later merge wakes the task instance again for
//! that end. Reads never wake a task instance.
//!
//! `force: true` on `task:cancel` or `task:complete` skips the check: it is recorded in the Operation's input and its
//! result warns that unsaved work was not checked. It never skips the caller's authorization.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use orbit_extension::{Host, HostResult, InstanceFacts, Refusal};
use orbit_proto::{
    INSTANCE_WORKSPACE,
    conn::{CheckoutState, CheckoutWork, Work, WorkSummary},
    instance_check::Commit,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    lifecycle::End,
    model::AttentionReason,
    store::{self, Row, TaskInstance},
    tasks, wake, workflow,
};

/// How long the one safety wake of a teardown may take before its work counts as unknown. Its own short deadline, not
/// the provisioning timeout: an end must not wait hours for a task instance that cannot wake.
pub(crate) const TEARDOWN_SAFETY_WAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// The deadline a safety wake runs under: [`TEARDOWN_SAFETY_WAKE_TIMEOUT`], shortened in this crate's own tests so a
/// wake that never ends times out quickly.
pub(crate) fn safety_wake_timeout() -> Duration {
    if cfg!(test) {
        Duration::from_millis(400)
    } else {
        TEARDOWN_SAFETY_WAKE_TIMEOUT
    }
}

/// The code of an end held for unsaved or unknown work.
pub(crate) const HELD: &str = "tasks.unsaved_work";

/// The code of a safety wake that did not end within [`TEARDOWN_SAFETY_WAKE_TIMEOUT`].
const TIMED_OUT: &str = "tasks.safety_wake_timeout";

/// The code of an end that waits for its one safety wake.
pub(crate) const WAKING: &str = "tasks.instance_waking";

/// The canonical path of a macOS task VM's checkout, which Conn may name instead of [`INSTANCE_WORKSPACE`].
const MACOS_WORKSPACE: &str = "/Users/Shared/srv/workspace";

/// The warning a forced end records in its Operation's result.
pub(crate) const FORCED: &str = "force: true skipped the unsaved-work check: any uncommitted, untracked, unpushed, stashed or unknown work in the task Instance was not read and is lost with it.";

/// Whether an end reads the task instance's unsaved work before it removes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// Remove it only once its work is known to be safe.
    Work,
    /// A safety wake resumed this end. Guest commands may still be unavailable.
    AfterWake,
    /// `force: true`: remove it without reading its work.
    Skip,
}

/// The optional body of `task:cancel` and `task:complete`. An empty body is no force.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndInput {
    #[serde(default)]
    pub force: bool,
}

impl EndInput {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        let refused = || {
            crate::validation("Send an empty body or a JSON object with an optional boolean force.")
        };
        match serde_json::from_slice::<Value>(body) {
            Ok(value @ Value::Object(_)) => serde_json::from_value(value).map_err(|_| refused()),
            _ => Err(refused()),
        }
    }

    pub(crate) fn check(self) -> Check {
        if self.force { Check::Skip } else { Check::Work }
    }

    /// The Operation input of an end: the task, and `force` when it was asked for.
    pub(crate) fn operation_input(self, task: i64) -> Value {
        let mut input = crate::operation_input(task);
        if self.force {
            input["force"] = Value::Bool(true);
        }
        input
    }
}

/// The checkouts Hub expects in a task instance: its task checkout, under any name Conn may give it.
pub(crate) fn expected(binding: &TaskInstance) -> Vec<Vec<&'static str>> {
    if binding.host.is_some() {
        vec![vec![INSTANCE_WORKSPACE, MACOS_WORKSPACE]]
    } else {
        vec![vec![INSTANCE_WORKSPACE]]
    }
}

/// Whether the unpushed commits of a task checkout are all in `saved`, the commit Orbit published: HEAD is `saved` on
/// a checked-out branch that is the only one Conn Server lists with unpushed commits, and no other local branch holds one
/// HEAD does not. A truncated answer is forgiven only when HEAD's own commits passed Conn Server's list.
fn unpushed_saved(checkout: &CheckoutWork, saved: Option<&Commit>) -> bool {
    let (Some(saved), Some(head), Some(branch)) = (
        saved,
        checkout.head_commit.as_deref(),
        checkout.branch.as_deref(),
    ) else {
        return false;
    };
    let unpushed = &checkout.unpushed;
    head.eq_ignore_ascii_case(saved.as_str())
        && unpushed.count > 0
        && unpushed.count == unpushed.head
        && matches!(unpushed.branches.as_slice(), [only] if only.name == branch && only.count == unpushed.head)
        && (!unpushed.truncated
            || u64::try_from(unpushed.commits.len()).is_ok_and(|listed| unpushed.head > listed))
}

/// Why `work` does not prove that removing the task instance loses nothing: one line per problem, empty when every
/// expected checkout (each given as the paths it may have) is there and clean and no other checkout holds work.
/// `saved` is the commit Orbit published for the task, if any (see [`unpushed_saved`]).
pub(crate) fn problems(work: &Work, expected: &[Vec<&str>], saved: Option<&Commit>) -> Vec<String> {
    let mut out = Vec::new();
    if work.truncated {
        out.push(
            "Conn Server left some checkouts unread (truncated), and an unread checkout may hold work"
                .to_owned(),
        );
    }
    for paths in expected {
        if !work
            .checkouts
            .iter()
            .any(|row| paths.contains(&row.path.as_str()))
        {
            out.push(format!(
                "Conn Server did not report the task checkout {}",
                paths[0]
            ));
        }
    }
    let mut rows_dirty = false;
    // Conn Server reads a checkout with unpushed commits as dirty, also when they are all saved.
    let mut explained_dirty = false;
    for row in &work.checkouts {
        let path = &row.path;
        let Some(checkout) = &row.work else {
            rows_dirty = true;
            out.push(format!(
                "{path} could not be read ({})",
                row.reason.as_deref().unwrap_or("no work reported")
            ));
            continue;
        };
        let task_checkout = expected.iter().any(|paths| paths.contains(&path.as_str()));
        let saved_here = task_checkout && unpushed_saved(checkout, saved);
        let mut found = Vec::new();
        if checkout.uncommitted.files > 0 {
            found.push(format!(
                "{} uncommitted or untracked file(s){}",
                checkout.uncommitted.files,
                listed(&checkout.uncommitted.paths)
            ));
        }
        if checkout.unpushed.count > 0 && !saved_here {
            found.push(format!("{} unpushed commit(s)", checkout.unpushed.count));
        }
        if checkout.stashes > 0 {
            found.push(format!("{} stash(es)", checkout.stashes));
        }
        if checkout.uncommitted.truncated || (checkout.unpushed.truncated && !saved_here) {
            found.push("more work than Conn Server lists (truncated)".to_owned());
        }
        match checkout.state {
            CheckoutState::Clean if found.is_empty() => continue,
            CheckoutState::Dirty if found.is_empty() && saved_here => {
                explained_dirty = true;
                continue;
            }
            CheckoutState::Clean | CheckoutState::Dirty => {}
            CheckoutState::Unknown => found.push("an unknown work state".to_owned()),
        }
        if found.is_empty() {
            found.push("unsaved work".to_owned());
        }
        rows_dirty = true;
        out.push(format!("{path} holds {}", found.join(", ")));
    }
    match work.state {
        WorkSummary::Unknown => out.push("Conn Server reported the work as unknown".to_owned()),
        WorkSummary::Dirty if !rows_dirty && !explained_dirty => {
            out.push("Conn Server reported unsaved work".to_owned());
        }
        WorkSummary::Clean | WorkSummary::Dirty => {}
    }
    out
}

/// At most five of `paths`, for the message.
fn listed(paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    let more = if paths.len() > shown.len() {
        ", …"
    } else {
        ""
    };
    format!(" ({}{more})", shown.join(", "))
}

fn verb(end: End) -> &'static str {
    match end {
        End::Cancel => "task:cancel",
        End::Complete => "task:complete",
    }
}

/// The message of an end held for `problems`.
fn held_message(end: End, problems: &[String]) -> String {
    format!(
        "The task Instance was kept: its unsaved work could not be confirmed safe. {}. Save or push the work and repeat {}, or repeat it with force: true to remove the task Instance anyway.",
        problems.join("; "),
        verb(end)
    )
}

/// Holds the end: keeps the task instance and flags `unsaved_work` with `message`.
async fn hold(task: i64, message: String) -> Refusal {
    let flagged = tasks::transaction(async {
        store::flag(
            task,
            AttentionReason::UnsavedWork,
            Some(&message),
            Utc::now(),
        )
        .await?;
        workflow::changed(task).await
    })
    .await;
    if let Err(error) = flagged {
        return error;
    }
    tracing::warn!(
        task,
        "Kept the task instance: its unsaved work is not known to be safe"
    );
    Refusal::conflict(HELD, message)
}

/// Holds the end of a task whose safety wake failed or timed out. Called with the task lock.
pub(crate) async fn wake_failed(task: i64, end: End, error: &Refusal) -> Refusal {
    let problem = if error.code == TIMED_OUT {
        format!(
            "the task instance slept and did not wake within {} s to read its work, so its work is unknown",
            TEARDOWN_SAFETY_WAKE_TIMEOUT.as_secs()
        )
    } else {
        format!(
            "the task instance slept and could not be woken to read its work, so its work is unknown ({})",
            error.message.trim_end().trim_end_matches('.')
        )
    };
    hold(task, held_message(end, &[problem])).await
}

/// The refusal of a safety wake that did not end within [`TEARDOWN_SAFETY_WAKE_TIMEOUT`].
pub(crate) fn timed_out() -> Refusal {
    Refusal::new(
        504,
        TIMED_OUT,
        format!(
            "The task instance did not wake within {} s.",
            TEARDOWN_SAFETY_WAKE_TIMEOUT.as_secs()
        ),
    )
}

fn waking() -> Refusal {
    Refusal::conflict(
        WAKING,
        "The task instance is asleep and is being woken once to read its unsaved work; the end runs again once it is awake.",
    )
}

/// Core can remove a stopped Mac VM, but only Tasks may wake it to run Project teardown steps.
async fn parked_completion(task: &Row, facts: &InstanceFacts) -> HostResult<bool> {
    if task.merged_at.is_none() || facts.status != "active" || facts.busy || facts.power != "asleep"
    {
        return Ok(false);
    }
    Ok(facts.vm_template.is_none() || !store::has_teardown_steps(task.project_id).await?)
}

async fn request_wake(task: i64, end: End) -> HostResult<bool> {
    let requested = tasks::transaction(async {
        Ok(store::request_safety_wake(task, end.word(), Utc::now()).await?)
    })
    .await?;
    if requested {
        wake::start(task).await;
    }
    Ok(requested)
}

/// Under the task lock, let the safety wake own automatic completion until it can read work.
/// Keep the wake conditions in sync with [`guard`], which rechecks before removal.
pub(crate) async fn defer_completion(host: &dyn Host, task: &Row) -> HostResult<bool> {
    let Some(instance) = store::task_instance(task.id)
        .await?
        .and_then(|b| b.instance_id)
    else {
        return Ok(false);
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(false);
    };
    if facts.status != "active"
        || (facts.power == "awake" && !facts.busy)
        || (parked_completion(task, &facts).await? && wake::running(host, task.id).await?.is_none())
    {
        return Ok(false);
    }
    // Fence the start and stop its check before a wake can resume teardown. Both steps are
    // idempotent if request_wake returns false and close repeats them.
    tasks::transaction(async { Ok(store::invalidate_attempt(task.id).await?) }).await?;
    crate::check::cancel(host, task.id).await?;
    request_wake(task.id, End::Complete).await
}

/// A queued end can outlive a Hub restart. Check before either admitting its wake or deferring its merge.
pub(crate) async fn queued_parked_completion(host: &dyn Host, task: i64) -> HostResult<bool> {
    if store::teardown(task).await?.as_deref() != Some("complete")
        || wake::running(host, task).await?.is_some()
    {
        return Ok(false);
    }
    let Some(instance) = store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
    else {
        return Ok(false);
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(false);
    };
    parked_completion(&tasks::find(task).await?, &facts).await
}

/// Wake probes Conn, but a guest command can still fail. Retry only transport errors in this step.
/// The deadline covers the RPCs too. Every actual work report goes straight to the evaluator.
async fn read_work(
    host: &dyn Host,
    call: orbit_proto::rpc::TaskWork,
    check: Check,
) -> HostResult<Work> {
    if check != Check::AfterWake {
        return host.task_work(call).await;
    }
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut result = host.task_work(call).await;
        for offset in [1, 3, 7, 15, 23, 29] {
            if result.is_ok() {
                break;
            }
            let delay = if cfg!(test) {
                Duration::from_millis(offset)
            } else {
                Duration::from_secs(offset)
            };
            tokio::time::sleep_until(started + delay).await;
            result = host.task_work(call).await;
        }
        result
    })
    .await
    .unwrap_or_else(|_| {
        Err(Refusal::new(
            504,
            "conn.work_failed",
            "The work read timed out after the safety wake.",
        ))
    })
}

/// Whether task instance `instance` of `task` may be removed by `end`. Called with the task lock. `Ok` when its work is
/// known to be safe; otherwise the end is held (`tasks.unsaved_work`, flagged) or waits for its one safety wake
/// (`tasks.instance_waking`), which this starts without the task lock.
/// Keep the wake conditions in sync with [`defer_completion`].
pub(crate) async fn guard(
    host: &Arc<dyn Host>,
    task: &Row,
    binding: &TaskInstance,
    instance: i64,
    end: End,
    check: Check,
) -> HostResult<()> {
    let Some(facts) = host.instance(instance).await? else {
        // Nothing is left to lose.
        return Ok(());
    };
    // A copy still being made, one that failed to be made or one already being removed ran no agent work to keep.
    if facts.status != "active" {
        return Ok(());
    }
    if matches!(end, End::Complete)
        && parked_completion(task, &facts).await?
        && wake::finish_parked(host, task.id).await?
    {
        return Ok(());
    }
    if facts.power == "awake" && !facts.busy {
        let call = orbit_proto::rpc::TaskWork {
            instance_id: u64::try_from(instance)
                .map_err(|_| Refusal::new(500, "internal", "The task Instance ID is invalid."))?,
        };
        // Recorded only once the task branch was pushed and its pull request opened or updated.
        let saved = match crate::publish::pull_request(task.id).await? {
            // An update someone pushed on GitHub is not in the checkout, which still holds the delivery it updates.
            Some(pull) => Some(workflow::carry::delivered_head(task.id, pull.commit).await?),
            None => None,
        };
        let problems = match read_work(&**host, call, check).await {
            Ok(work) => problems(&work, &expected(binding), saved.as_ref()),
            Err(error) => vec![format!(
                "its unsaved work could not be read, so it is unknown ({})",
                orbit_redact::redact_credentials(error.message.trim_end().trim_end_matches('.'))
            )],
        };
        if problems.is_empty() {
            return Ok(());
        }
        return Err(hold(task.id, held_message(end, &problems)).await);
    }
    // A safety wake already runs for a teardown: its end runs the end again. A retry or a later merge meanwhile waits for
    // it and never counts it as spent.
    if store::teardown(task.id).await?.is_some() {
        return Err(waking());
    }
    if request_wake(task.id, end).await? {
        return Err(waking());
    }
    // The one safety wake for this end ran already: a retry or a later merge never wakes the task instance again.
    if let Some(attention) = &task.attention
        && attention.reason == AttentionReason::UnsavedWork
    {
        return Err(Refusal::conflict(
            HELD,
            attention.message.clone().unwrap_or_default(),
        ));
    }
    let problem = format!(
        "the task instance sleeps, and the one safety wake {} may use already ran, so its work is unknown. Wake it with task:wake first",
        verb(end)
    );
    Err(hold(task.id, held_message(end, &[problem])).await)
}
