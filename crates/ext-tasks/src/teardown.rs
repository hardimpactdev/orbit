//! A merged, parked task can finish without a safety wake or work read unless its Mac VM needs Project teardown steps or
//! the commit it stopped at is not the published one, as after a fixup on a published pull request that failed or was not
//! published yet, or other local work, such as a stash, was there when that commit was handed off.
//! Otherwise, before completing or cancelling a task, Hub reads Conn Server's unsaved-work
//! snapshot (`GET /api/orbit/work`, the Orbit Agent's `task.work`) and removes it only when every checkout Hub expects is
//! there and explicitly clean, and no other checkout holds work.
//!
//! Conn Server's own `state` is not taken as proof: a checkout that is not a repository (`work: null`) and an empty list
//! both read `clean` there. Anything else holds the end: dirty, untracked, unpushed or stashed work, a row Conn Server could
//! not read, an unknown state, a truncated list, a missing task checkout, or a read that failed. A held end keeps the
//! task instance and flags `unsaved_work` with what was found. Nothing is committed, pushed or discarded.
//!
//! A cancel loses commits that were never published, and the agents cannot push them. When commits on the checked-out task
//! branch are all there is to lose, the Hub keeps them as a verified bundle ([`crate::recovery`]) and the cancel goes on.
//! Any other work holds it.
//!
//! Orbit pushes a task branch from Hub, so the guest has no remote-tracking ref for it and Conn Server counts its
//! published commits as unpushed. In a task checkout they count as saved only when HEAD, on its checked-out branch, is
//! the commit Orbit recorded as published and every unpushed commit on any local branch is one of HEAD's.
//!
//! A sleeping task instance is woken for this check at most once per completion, and once per explicit `task:cancel`
//! (doc 331, Option A; [`store::open_cancel_attempt`]): the end records its
//! pending teardown and the spent safety wake, releases the task lock and lets the wake ([`crate::wake`]) run without it,
//! within [`TEARDOWN_SAFETY_WAKE_TIMEOUT`]. The wake's end takes the task lock again and runs the end once more. A wake
//! that fails or times out holds the end as unknown work; nothing that runs by itself wakes the task instance again for
//! that end. Reads never wake a task instance.
//!
//! An automated implementer's settled handoff reads the same snapshot ([`handoff`]) and is taken only from a clean task
//! branch at the delivered commit. That decides the handoff alone: [`guard`] still reads the work again before any removal.
//!
//! `force: true` on `task:cancel` or `task:complete` skips the check: it is recorded in the Operation's input and its
//! result warns that unsaved work was not checked. It never skips the caller's authorization.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use orbit_extension::{Host, HostResult, InstanceFacts, Refusal};
use orbit_proto::{
    INSTANCE_WORKSPACE,
    conn::{CheckoutState, CheckoutWork, Work, WorkCheckout, WorkSummary},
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

/// How often a cancel keeps the task branch and reads the checkout again before it gives up on one that keeps changing.
const PRESERVE_ATTEMPTS: usize = 3;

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

/// What `work` leaves out: checkouts Conn Server did not read, and expected checkouts it did not report.
fn unread(work: &Work, expected: &[Vec<&str>]) -> Vec<String> {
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
    out
}

fn unreadable(row: &WorkCheckout) -> String {
    format!(
        "{} could not be read ({})",
        shown(&row.path),
        shown(row.reason.as_deref().unwrap_or("no work reported"))
    )
}

/// Why `work` does not prove that removing the task instance loses nothing: one line per problem, empty when every
/// expected checkout (each given as the paths it may have) is there and clean and no other checkout holds work.
/// `saved` is the commit Orbit published for the task, if any (see [`unpushed_saved`]).
pub(crate) fn problems(work: &Work, expected: &[Vec<&str>], saved: Option<&Commit>) -> Vec<String> {
    let mut out = unread(work, expected);
    let mut rows_dirty = false;
    // Conn Server reads a checkout with unpushed commits as dirty, also when they are all saved.
    let mut explained_dirty = false;
    for row in &work.checkouts {
        let path = &row.path;
        let Some(checkout) = &row.work else {
            rows_dirty = true;
            out.push(unreadable(row));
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
            CheckoutState::Conflicted => found.push("unresolved merge conflicts".to_owned()),
            CheckoutState::Unknown => found.push("an unknown work state".to_owned()),
        }
        if found.is_empty() {
            found.push("unsaved work".to_owned());
        }
        rows_dirty = true;
        out.push(format!("{} holds {}", shown(path), found.join(", ")));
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

/// Why the commits of the task checkout are not all on the task branch `branch`: another branch or none is checked out,
/// or another local branch holds commits too.
fn astray(work: &Work, expected: &[Vec<&str>], branch: &str) -> Vec<String> {
    let mut out = Vec::new();
    for row in &work.checkouts {
        if !expected
            .iter()
            .any(|paths| paths.contains(&row.path.as_str()))
        {
            continue;
        }
        let Some(checkout) = &row.work else { continue };
        if checkout.unpushed.count == 0 {
            continue;
        }
        if let Some(problem) = off_branch(checkout, branch) {
            out.push(problem);
        } else if checkout.unpushed.count != checkout.unpushed.head {
            out.push(format!(
                "the task checkout holds commits that are not on the task branch {branch}"
            ));
        }
    }
    out
}

/// What the task checkout has checked out instead of the task branch `branch`.
fn off_branch(checkout: &CheckoutWork, branch: &str) -> Option<String> {
    if checkout.branch.as_deref() == Some(branch) {
        return None;
    }
    let found = checkout.branch.as_deref().map_or_else(
        || "no branch (detached HEAD)".to_owned(),
        |name| {
            quoted(name).map_or_else(
                || "another branch".to_owned(),
                |name| format!("branch {name}"),
            )
        },
    );
    Some(format!(
        "the task checkout is on {found}, not on the task branch {branch}"
    ))
}

/// What stands for a name that looks like a credential in a message.
const WITHHELD: &str = "a name that looks like a credential";

/// A checkout path or reason for a message: as it is when it is plain, else [`quoted`], and never a credential.
fn shown(text: &str) -> String {
    match quoted(text) {
        Some(quoted) if quoted.trim_matches('"') == text => text.to_owned(),
        Some(quoted) => quoted,
        None => WITHHELD.to_owned(),
    }
}

/// At most five of `paths`, each [`quoted`], for the message.
fn listed(paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = paths
        .iter()
        .take(5)
        .map(|path| quoted(path).unwrap_or_else(|| WITHHELD.to_owned()))
        .collect();
    let more = if paths.len() > shown.len() {
        ", …"
    } else {
        ""
    };
    format!(" ({}{more})", shown.join(", "))
}

/// The most bytes of quoted path names one correction lists. More pending work than that is for a person.
const MAX_PENDING_BYTES: usize = 16 * 1024;

/// The task checkout an automated implementer's settled handoff is reconciled with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Handoff {
    /// The task branch is checked out at `head`. `pending` names every path not committed, staged, unstaged, deleted,
    /// renamed and untracked ones alike, each quoted ([`quoted`]); one of another checkout is absolute. Unpushed commits
    /// are how a delivery looks before Orbit publishes it, and stashes stay with [`guard`]: neither is pending here.
    /// `only_head` says that [`problems`] would find nothing at risk once `head` is published: no stash, and no commit on
    /// another branch or in another checkout.
    Read {
        head: Commit,
        pending: Vec<String>,
        only_head: bool,
    },
    /// The work was read, but no correction can safely settle it: another branch, an unresolved merge, or paths that
    /// cannot all be named or that Conn Server does not vouch for.
    Held(String),
    /// The work could not be read, so it is unknown.
    Unknown(String),
}

impl Handoff {
    /// Whether the checkout is exactly the delivered `commit`, with nothing left to commit.
    pub(crate) fn is(&self, commit: &Commit) -> bool {
        matches!(self, Self::Read { head, pending, .. } if head == commit && pending.is_empty())
    }

    /// Whether publishing HEAD saves all the work there is.
    pub(crate) fn only_head(&self) -> bool {
        matches!(
            self,
            Self::Read {
                only_head: true,
                ..
            }
        )
    }
}

/// `text` from the task instance as one quoted, printable word: quotes, line breaks, control and invisible characters are
/// escaped, so a name can neither end its line nor read as an instruction. A name that looks like a credential is
/// `None`: it is never repeated.
fn quoted(text: &str) -> Option<String> {
    (orbit_redact::redact_credentials(text) == text).then(|| format!("{text:?}"))
}

/// At most five of the [`quoted`] `pending` paths, for an attention message.
pub(crate) fn pending_list(pending: &[String]) -> String {
    let shown = pending.iter().take(5).cloned().collect::<Vec<_>>();
    match pending.len() - shown.len() {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// Reads `work` as the handoff of the task branch `branch`. Every checkout counts, as it does for [`problems`].
pub(crate) fn reconcile_handoff(work: &Work, expected: &[Vec<&str>], branch: &str) -> Handoff {
    let mut unknown = unread(work, expected);
    let mut unsafe_work = Vec::new();
    let mut pending = Vec::new();
    let mut head = None;
    let mut explained = false;
    for row in &work.checkouts {
        let Some(checkout) = &row.work else {
            unknown.push(unreadable(row));
            continue;
        };
        let changed = &checkout.uncommitted;
        let work_listed = changed.files > 0 || checkout.unpushed.count > 0 || checkout.stashes > 0;
        explained |= work_listed;
        if checkout.state == CheckoutState::Unknown
            || (checkout.state == CheckoutState::Dirty && !work_listed)
        {
            unknown.push(format!("{} has an unknown work state", shown(&row.path)));
        }
        // To commit a conflicted path is to say that its conflict is resolved, which nobody knows here.
        if checkout.state == CheckoutState::Conflicted {
            unsafe_work.push(format!(
                "{} holds unresolved merge conflicts",
                shown(&row.path)
            ));
        }
        let task_checkout = expected
            .iter()
            .any(|paths| paths.contains(&row.path.as_str()));
        if task_checkout {
            unsafe_work.extend(off_branch(checkout, branch));
            head = checkout.head_commit.as_deref().and_then(Commit::parse);
            if head.is_none() {
                unknown.push("the task checkout has no readable HEAD".to_owned());
            }
        }
        // An older Conn Server lists an unmerged file like any other, and a name it could not read as another one.
        if changed.files > 0 && !changed.exact {
            unsafe_work.push(format!(
                "{} holds {} uncommitted or untracked path(s), and its Conn Server does not say whether they have unresolved merge conflicts",
                shown(&row.path),
                changed.files
            ));
            continue;
        }
        if changed.truncated || u64::try_from(changed.paths.len()) != Ok(changed.files) {
            unsafe_work.push(format!(
                "{} holds {} uncommitted or untracked path(s), more than Conn Server names",
                shown(&row.path),
                changed.files
            ));
            continue;
        }
        for path in &changed.paths {
            let name = if task_checkout {
                quoted(path)
            } else {
                quoted(&format!("{}/{path}", row.path))
            };
            match name {
                // A folder is another repository inside this one, such as a submodule: no commit here can hold its work.
                Some(name) if path.ends_with('/') => unsafe_work.push(format!(
                    "{} holds work in {name}, another repository whose files cannot be committed here",
                    shown(&row.path)
                )),
                Some(name) => pending.push(name),
                None => unsafe_work.push(format!(
                    "{} holds an uncommitted path whose name looks like a credential",
                    shown(&row.path)
                )),
            }
        }
    }
    if work.state == WorkSummary::Unknown || (work.state == WorkSummary::Dirty && !explained) {
        unknown.push("Conn Server reported work it did not describe".to_owned());
    }
    if pending.iter().map(String::len).sum::<usize>() > MAX_PENDING_BYTES {
        unsafe_work.push(format!(
            "{} uncommitted or untracked paths are too many to name in one correction",
            pending.len()
        ));
    }
    match head {
        _ if !unknown.is_empty() => {
            unknown.append(&mut unsafe_work);
            Handoff::Unknown(unknown.join("; "))
        }
        Some(head) if unsafe_work.is_empty() => Handoff::Read {
            only_head: problems(work, expected, Some(&head)).is_empty(),
            head,
            pending,
        },
        _ => Handoff::Held(unsafe_work.join("; ")),
    }
}

/// Reads the settled handoff of `task`'s implementer from Conn Server. A checkout is read again for a moment while it is
/// unknown, as another Git command can hold its index, within 30 s in all. It never wakes the task instance.
pub(crate) async fn handoff(host: &dyn Host, task: i64, instance: u64) -> HostResult<Handoff> {
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(Handoff::Unknown(
            "the task has no active Instance".to_owned(),
        ));
    };
    let call = orbit_proto::rpc::TaskWork {
        instance_id: instance,
    };
    let read = async || match host.task_work(call).await {
        Ok(work) => reconcile_handoff(&work, &expected(&binding), &binding.name),
        Err(error) => Handoff::Unknown(format!(
            "the task checkout could not be read ({})",
            orbit_redact::redact_credentials(error.message.trim_end().trim_end_matches('.'))
        )),
    };
    let reread = async {
        let mut found = read().await;
        for wait in [1, 2, 4] {
            if !matches!(found, Handoff::Unknown(_)) {
                break;
            }
            tokio::time::sleep(if cfg!(test) {
                Duration::from_millis(wait)
            } else {
                Duration::from_secs(wait)
            })
            .await;
            found = read().await;
        }
        found
    };
    Ok(tokio::time::timeout(Duration::from_secs(30), reread)
        .await
        .unwrap_or_else(|_| Handoff::Unknown("reading the task checkout timed out".to_owned())))
}

fn verb(end: End) -> &'static str {
    match end {
        End::Cancel => "task:cancel",
        End::Complete => "task:complete",
    }
}

/// The message of an end held for `problems`, with `next`: how to go on without losing anything.
fn held_message(end: End, problems: &[String], next: &str) -> String {
    format!(
        "The task Instance was kept: its unsaved work could not be confirmed safe. {}. {next} To discard what is left in it, use {} with force: true.",
        problems.join("; "),
        verb(end)
    )
}

/// How to go on from work that was read. The agents cannot push, so nobody is told to.
fn save_first(end: End, branch: &str) -> String {
    match end {
        End::Cancel => format!(
            "To keep the work, commit all of it on the task branch {branch} in the task Instance, leave no stash and no commit on another branch, and repeat task:cancel: Orbit then keeps those commits as a recovery bundle."
        ),
        End::Complete => "Copy what you still need out of the task Instance and remove it there, then repeat task:complete.".to_owned(),
    }
}

/// How to go on from a task instance that sleeps and was not read.
fn wake_first(end: End) -> &'static str {
    match end {
        End::Cancel => "Repeat task:cancel to wake it and look again.",
        End::Complete => "Wake it with task:wake, then repeat task:complete.",
    }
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
    hold(task, held_message(end, &[problem], wake_first(end))).await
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
    // Work that is not known to be published may exist nowhere else: it is read before anything is removed.
    if !workflow::parked_work_published(task.id).await? {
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

/// Whether an end keeps this task flagged now, as [`hold`] left it: nothing that runs by itself tries that end again. The
/// `unsaved_work` of an implementer's handoff is not one: no end looked at that work yet.
pub(crate) async fn holds(task: &Row) -> HostResult<bool> {
    Ok(task
        .attention
        .as_ref()
        .is_some_and(|attention| attention.reason == AttentionReason::UnsavedWork)
        && !workflow::handoff_holds_work(task.id).await?)
}

/// Clears the flag of an end that held `task` ([`holds`]), now that its work is known to be safe.
pub(crate) async fn release_hold(task: i64) -> HostResult<()> {
    if !holds(&tasks::find(task).await?).await? {
        return Ok(());
    }
    tasks::transaction(async {
        store::clear(task, Utc::now()).await?;
        workflow::changed(task).await
    })
    .await
}

/// Reads the awake task instance's work, and for a cancel keeps the commits that would be lost with it. `Ok` only when the
/// last read found nothing that is not published or kept: what an agent commits during an export is read, and kept, too.
async fn work_is_safe(
    host: &dyn Host,
    task: i64,
    binding: &TaskInstance,
    instance: i64,
    end: End,
    check: Check,
) -> HostResult<()> {
    let call = orbit_proto::rpc::TaskWork {
        instance_id: u64::try_from(instance)
            .map_err(|_| Refusal::new(500, "internal", "The task Instance ID is invalid."))?,
    };
    let (expected, branch) = (expected(binding), binding.name.as_str());
    // Recorded only once the task branch was pushed and its pull request opened or updated.
    let saved = match crate::publish::pull_request(task).await? {
        // An update someone pushed on GitHub is not in the checkout, which still holds the delivery it updates.
        Some(pull) => Some(workflow::carry::delivered_head(task, pull.commit).await?),
        None => None,
    };
    let refuse = async |problems: Vec<String>| {
        hold(task, held_message(end, &problems, &save_first(end, branch))).await
    };
    let reason = |error: &Refusal| {
        orbit_redact::redact_credentials(error.message.trim_end().trim_end_matches('.'))
    };
    for _ in 0..PRESERVE_ATTEMPTS {
        let work = match read_work(host, call, check).await {
            Ok(work) => work,
            Err(error) => {
                return Err(refuse(vec![format!(
                    "its unsaved work could not be read, so it is unknown ({})",
                    reason(&error)
                )])
                .await);
            }
        };
        let mut problems = problems(&work, &expected, saved.as_ref());
        if problems.is_empty() {
            return Ok(());
        }
        let head = match reconcile_handoff(&work, &expected, branch) {
            Handoff::Read {
                head,
                pending,
                only_head: true,
            } if matches!(end, End::Cancel) && pending.is_empty() => head,
            _ => {
                problems.extend(astray(&work, &expected, branch));
                return Err(refuse(problems).await);
            }
        };
        let kept = match crate::recovery::kept(task, &head).await {
            Ok(true) => return Ok(()),
            Ok(false) => crate::recovery::preserve(host, task, instance, &head).await,
            Err(error) => Err(error),
        };
        if let Err(error) = kept {
            let damaged = error.code == crate::recovery::DAMAGED;
            problems.push(format!(
                "Orbit could not keep these commits as a recovery bundle ({})",
                reason(&error)
            ));
            let next = if damaged {
                "Copy the commits out of the task Instance: repeating task:cancel finds the same damaged bundle."
            } else {
                "Repeat task:cancel to try again, or copy the commits out of the task Instance."
            };
            let refused = hold(task, held_message(end, &problems, next)).await;
            // Held as any other work, under the code that names what is wrong with the Hub's own copy.
            return Err(if damaged && refused.code == HELD {
                Refusal::new(error.status, error.code, refused.message)
            } else {
                refused
            });
        }
    }
    Err(refuse(vec![
        "its work kept changing while Orbit saved it".to_owned(),
    ])
    .await)
}

/// Whether task instance `instance` of `task` may be removed by `end`. Called with the task lock. `Ok` when its work is
/// known to be safe, or now kept ([`work_is_safe`]); otherwise the end is held (`tasks.unsaved_work`, flagged) or waits
/// for its one safety wake (`tasks.instance_waking`), which this starts without the task lock.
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
        return work_is_safe(&**host, task.id, binding, instance, end, check).await;
    }
    // A safety wake already runs for a teardown: its end runs the end again. A retry or a later merge meanwhile waits for
    // it and never counts it as spent.
    if store::teardown(task.id).await?.is_some() {
        return Err(waking());
    }
    if request_wake(task.id, end).await? {
        return Err(waking());
    }
    // The safety wake ran already, for this cancellation or for any completion: only a new `task:cancel` gets another.
    if let Some(attention) = &task.attention
        && attention.reason == AttentionReason::UnsavedWork
    {
        return Err(Refusal::conflict(
            HELD,
            attention.message.clone().unwrap_or_default(),
        ));
    }
    let problem = format!(
        "the task instance sleeps, and the one safety wake {} may use already ran, so its work is unknown",
        verb(end)
    );
    Err(hold(task.id, held_message(end, &[problem], wake_first(end))).await)
}
