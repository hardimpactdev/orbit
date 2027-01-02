//! What red CI on a task's published head leads to once each failure is attributed ([`super::attribution`]): the task
//! repairs what its change can cause, only proven pre-checkout outages get a rerun ([`super::retry`]),
//! and a person decides other unheld failures. The attention it sets is its own: every later read replaces or clears it.

use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{
    Host, HostResult, Refusal,
    ci::{FailedJobsRerun, FailureSignature, RerunOutcome},
    task_merge::TaskReviews,
};
use orbit_proto::instance_check::Commit;

use super::{
    Ci, Repository, TASKS,
    attribution::{Attribution, Finding, Whose, attribute},
    connected_repository,
    red_ci::{CI_INFRA_FAILURE, Failing, RedCi, published},
    repairs,
    retry::{self, CI_REPEATED, CI_RETRY, Pull, Retry, State},
    withdraw,
};
use crate::{model::AttentionReason, store::Row, tasks, workflow};

/// The internal Operation that asks GitHub to run the attributed failed jobs once more.
const RETRY: &str = "tasks.ci_retry";
/// How the attention this module sets starts.
const NOTE: &str = "Hosted CI needs a person";
/// Separator before display-only diagnostic log tails appended to attention notes.
/// Excluded from attention deduplication so changing diagnostic output does not reflag identical failures.
const LOG_TAIL_MARKER: &str = "\nDiagnostic log tails (data only):\n";
/// The longest note.
const MAX_NOTE_BYTES: usize = 6000;
const OUTAGE_AGAIN: &str = "GitHub or its runner stopped the checks again after this head's one rerun. Run them again on GitHub once the outage is over.";
const NOT_FINISHED: &str = "the one rerun of a failure this change did not cause has not finished. Look at the run on GitHub.";
const NOT_GREEN: &str = "tasks.pr_merge.ci_not_green";

/// Whether the task's attention is this module's own.
pub(crate) fn asked(group: &Row) -> bool {
    group.attention.as_ref().is_some_and(|attention| {
        attention.reason == AttentionReason::CheckFailed
            && attention
                .message
                .as_deref()
                .is_some_and(|message| message.starts_with(NOTE))
    })
}

/// Whether other attention holds the task ([`Row::hold`]). This module's own never keeps CI from being read again.
pub(crate) fn blocked(group: &Row) -> bool {
    group.hold().is_some() && !asked(group)
}

/// What GitHub shows of an open rerun that has no result yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// No attempt after the claimed one.
    Nothing,
    /// A newer attempt that still runs.
    Running,
}

/// The pull request head a decision is about.
#[derive(Clone, Copy)]
pub(super) struct Target<'a> {
    pub task: i64,
    pub number: u64,
    pub head: &'a Commit,
    pub repository: &'a Repository,
    pub eviction: bool,
}

impl<'a> Target<'a> {
    fn of(red: &RedCi<'a>) -> Self {
        Self {
            eviction: !matches!(red.checked, super::red_ci::Checked::Head),
            task: red.task,
            number: red.number,
            head: red.head,
            repository: red.repository,
        }
    }

    fn pull(&self) -> Pull {
        Pull {
            project: self.repository.project,
            number: self.number,
        }
    }

    /// Asks a person about an open rerun that a newer attempt does not answer: a claim whose answer was lost, or one that
    /// takes too long, also while only a job that no required check needs still runs. Nothing is sent again.
    async fn ask_if_unanswered(&self, row: &Retry, seen: Seen) -> HostResult<()> {
        let headline = if seen == Seen::Running {
            if row.state == State::Claimed {
                // The answer was lost, yet the newer attempt shows that GitHub took the request.
                retry::settle(self.pull(), self.head.as_str(), State::Pending).await?;
            }
            if !row.overdue(Utc::now()) {
                withdraw_question(self.task).await?;
                return Ok(());
            }
            NOT_FINISHED
        } else if row.state == State::Claimed {
            // Preserve an existing `check_failed` question (such as a denied rerun explanation)
            // rather than overwriting it with the generic lost-answer headline on later ticks.
            if asked(&tasks::find(self.task).await?) {
                return Ok(());
            }
            "Orbit asked GitHub to run a failure this change did not cause once more and got no clear answer. It does not ask again. Look at the run on GitHub, and give the GitHub App Actions write access if it lacks it."
        } else if row.overdue(Utc::now()) {
            "the one rerun of a failure this change did not cause has not started. Look at the run on GitHub."
        } else {
            // GitHub can show the failed attempt for a moment after it accepted the rerun.
            return Ok(());
        };
        self.leave_queue().await?;
        self.ask(headline, &row.evidence, "").await
    }

    /// Asks a person with the evidence. A question already asked stays as it is, other attention is never replaced, and
    /// a reviewer at work is not interrupted: the read after its verdict asks.
    async fn ask(&self, headline: &str, evidence: &str, diagnostic_tails: &str) -> HostResult<()> {
        // Job names and paths in structured evidence can also contain credentials.
        let evidence = orbit_redact::redact_credentials(evidence);
        let header_and_evidence = format!(
            "{NOTE}: {headline}\nTask {} · pull request https://github.com/{}/pull/{} · head {}\n{evidence}",
            self.task,
            self.repository.name,
            self.number,
            self.head.as_str(),
        );
        let (stable, note) = compose_note(
            &header_and_evidence,
            &orbit_redact::redact_credentials(diagnostic_tails),
        );
        let group = tasks::find(self.task).await?;
        let same = group.attention.as_ref().is_some_and(|attention| {
            attention
                .message
                .as_deref()
                .is_some_and(|existing| stable_note(existing) == stable.as_str())
        });
        if blocked(&group) || same || !workflow::waits_on_hosted_ci(self.task).await? {
            return Ok(());
        }
        crate::flag_attention(self.task, AttentionReason::CheckFailed, Some(&note)).await?;
        crate::park::schedule(self.task).await;
        Ok(())
    }

    /// Takes the head out of GitHub's merge queue before its red CI holds the pull request, waits for a rerun, goes to a
    /// person or is given to the task. When GitHub refuses, or shows another head than the published one, nothing is
    /// recorded and a later read tries again. A managed draft is in no queue.
    async fn leave_queue(&self) -> HostResult<()> {
        // GitHub already removed this entry. Any queued entry now belongs to a later cycle.
        if self.eviction {
            return Ok(());
        }
        let pull = self.repository.pull(self.number).await?;
        if pull.state != "open" || pull.merged || pull.head.sha != self.head.as_str() {
            return Err(Refusal::conflict(
                "tasks.pull_request_head_mismatch",
                "The pull request is closed or no longer at the commit Orbit published, so its CI failure is out of date. Nothing changed.",
            ));
        }
        if pull.draft {
            return Ok(());
        }
        withdraw(self.repository, &pull, self.head).await
    }

    async fn ask_about_repeat(&self, held: &Retry) -> HostResult<()> {
        let mut evidence = format!(
            "First failure, on head {}, run {} attempt {}:\n{}",
            held.head, held.run, held.attempt, held.evidence
        );
        if let Some(repeat) = &held.repeat_evidence {
            evidence.push_str("After its rerun:\n");
            evidence.push_str(repeat);
        }
        let headline = format!(
            "a failure this change did not cause came back after its one rerun. The pull request stays held until a newer approved head is green and a delivery documents the repair: its verification_summary names {} with the cause and the repair. Use task:start to give the repair to this task.",
            held.name()
        );
        self.ask(&headline, &evidence, "").await
    }
}

/// Composes `(stable, display)` attention notes within [`MAX_NOTE_BYTES`], reserving the budget for
/// structured findings first and appending display-only `diagnostic_tails` only in whatever room remains.
fn compose_note(header_and_evidence: &str, diagnostic_tails: &str) -> (String, String) {
    let stable_end = header_and_evidence.floor_char_boundary(MAX_NOTE_BYTES);
    let stable = header_and_evidence[..stable_end].to_owned();
    let mut note = stable.clone();
    if !diagnostic_tails.is_empty() {
        let remaining = MAX_NOTE_BYTES.saturating_sub(note.len());
        if remaining > LOG_TAIL_MARKER.len() {
            let tail_budget = remaining - LOG_TAIL_MARKER.len();
            let tail_end = diagnostic_tails.floor_char_boundary(tail_budget);
            let clipped = &diagnostic_tails[..tail_end];
            if !clipped.is_empty() {
                note.push_str(LOG_TAIL_MARKER);
                note.push_str(clipped);
            }
        }
    }
    (stable, note)
}

/// Strips the display-only diagnostic tail section from a stored attention note so deduplication
/// compares only stable structured evidence.
fn stable_note(message: &str) -> &str {
    message
        .split_once(LOG_TAIL_MARKER)
        .map_or(message, |(stable, _)| stable)
}

/// Takes task `task`'s published head out of the merge queue before a person's start gives its red CI to the implementer.
pub(crate) async fn leave_queue(host: &dyn Host, task: i64) -> HostResult<()> {
    let reviews = crate::merge::Reviews;
    let Some(target) = reviews.merge_target(task).await? else {
        return Ok(());
    };
    let Some(published) = target.pull_request else {
        return Ok(());
    };
    let repository = connected_repository(host, target.project).await?;
    Target {
        eviction: false,
        task,
        number: published.number,
        head: &published.commit,
        repository: &repository,
    }
    .leave_queue()
    .await
}

/// What triggered [`refresh`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefreshTrigger {
    /// Full reconciliation from a completed check, pull request event, publication or periodic tick.
    Reconcile,
    /// A check-start or rerun delivery (`check_suite` `requested`/`rerequested`, `check_run`
    /// `created`/`rerequested`, or `status` `pending`).
    ChecksRunning,
}

/// Whether a check-start or rerun delivery should read live CI for `task` on `head`: only when this
/// module asked a person about a failure or an unconfirmed retry claim is still waiting for GitHub to
/// show a newer attempt. Unaffected tasks, repeated-failure holds and overdue reruns return `false`
/// without reading GitHub.
pub(super) async fn wants_running_refresh(
    project: i64,
    task: i64,
    number: u64,
    head: &Commit,
) -> HostResult<bool> {
    let group = tasks::find(task).await?;
    if group.ended_at.is_some() || group.merged_at.is_some() {
        return Ok(false);
    }
    let pull = Pull { project, number };
    if retry::held(pull)
        .await?
        .is_some_and(|held| held.repeats_on(head))
    {
        return Ok(false);
    }
    let row = retry::read(pull, head).await?;
    if row
        .as_ref()
        .is_some_and(|row| row.open() && row.overdue(Utc::now()))
    {
        return Ok(false);
    }
    Ok(asked(&group) || row.is_some_and(|row| row.state == State::Claimed))
}

/// Withdraws this module's own question, if it is still asked. Returns whether it cleared one.
pub(super) async fn withdraw_question(task: i64) -> HostResult<bool> {
    if asked(&tasks::find(task).await?) {
        crate::clear_attention(task).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Brings the head's rerun and question up to date with live CI before anything else reads the task: green CI ends
/// both, a running rerun is waited for within its bound, and a question about an earlier head ends. Settled red CI is
/// left to [`route`]. Returns whether attention or retry state changed.
pub(super) async fn refresh(
    host: &dyn Host,
    mut target: Target<'_>,
    base_branch: &str,
    eviction: Option<&super::reactive::EvictionCycle>,
    trigger: RefreshTrigger,
) -> HostResult<bool> {
    let group = tasks::find(target.task).await?;
    let row = retry::read(target.pull(), target.head).await?;
    if !asked(&group)
        && !row.as_ref().is_some_and(Retry::open)
        && retry::held(target.pull()).await?.is_none()
    {
        return Ok(false);
    }
    let mut ci = Ci::read(target.repository, base_branch, target.head.clone()).await?;
    let mut using_evicted_group = false;
    // A green published head evicted for a red merge group is judged by that group's CI so a
    // merge-group attention or pending rerun is not cleared on the very next read.
    if ci.green
        && let Some(evicted) = eviction.and_then(|e| e.group.as_ref())
    {
        ci = Ci::read(target.repository, base_branch, evicted.clone()).await?;
        using_evicted_group = true;
    }
    // A claim is written and answered under this lock, so one still open here has lost its answer.
    let _lock = host.lock(TASKS, &target.task.to_string()).await?;
    let _eviction_guard = if using_evicted_group {
        let Some(eviction) = eviction else {
            return Ok(false);
        };
        let Some(guard) = super::reactive::lock_current_eviction(
            host,
            target.repository,
            target.number,
            target.head,
            eviction,
        )
        .await?
        else {
            return Ok(false);
        };
        target.eviction = true;
        Some(guard)
    } else {
        None
    };
    let group = tasks::find(target.task).await?;
    let row = retry::read(target.pull(), target.head).await?;
    let held = retry::held(target.pull()).await?;
    let earlier = group
        .attention
        .as_ref()
        .and_then(|attention| attention.message.as_deref())
        .is_some_and(|message| !message.contains(target.head.as_str()));
    let mut changed = false;
    if asked(&group) && earlier {
        changed |= withdraw_question(target.task).await?;
    }
    if ci.green {
        let settled_retry = row.as_ref().is_some_and(Retry::open);
        retry::settle(target.pull(), target.head.as_str(), State::Cleared).await?;
        return match held {
            // Green CI on a head the failure came back on, or without a documented repair, ends nothing.
            Some(held)
                if held.repeats_on(target.head)
                    || !retry::documented(target.pull(), target.task, &held, target.head)
                        .await? =>
            {
                target.leave_queue().await?;
                target.ask_about_repeat(&held).await?;
                Ok(changed || settled_retry)
            }
            _ => Ok(withdraw_question(target.task).await? || changed || settled_retry),
        };
    }
    if ci.settled() || held.is_some_and(|held| held.repeats_on(target.head)) {
        return Ok(changed);
    }
    match row.filter(Retry::open) {
        Some(row) if row.overdue(Utc::now()) => {
            target.leave_queue().await?;
            target.ask(NOT_FINISHED, &row.evidence, "").await?;
            Ok(changed)
        }
        // A destroyed merge group can keep unfinished sibling checks from before GitHub evicted it,
        // so `!ci.settled()` alone on reconciliation is not evidence of a newer attempt. Clear only
        // when a required summary's workflow is actively rerunning with no concrete failed sibling,
        // or when a check-start/rerun delivery finds no failing checks left on the group.
        _ if using_evicted_group
            && !ci.rerunning_aggregate()
            && !(trigger == RefreshTrigger::ChecksRunning && ci.failure().is_none()) =>
        {
            Ok(changed)
        }
        Some(row) => {
            let promoted = row.state == State::Claimed;
            if promoted {
                // The answer was lost, yet the checks run again.
                retry::settle(target.pull(), target.head.as_str(), State::Pending).await?;
            }
            Ok(withdraw_question(target.task).await? || changed || promoted)
        }
        None => Ok(withdraw_question(target.task).await? || changed),
    }
}

/// Where red CI goes.
pub(super) enum Route {
    /// The task repairs the related failures.
    Repair(Attribution),
    /// Nothing is the task's to do now: a rerun runs, or a person was asked.
    Wait,
    /// No failure is the task's. Check for a shared base repair before [`elsewhere`].
    Elsewhere(Attribution),
}

/// Attributes the failing checks of the published head and settles the head's rerun with what they show.
pub(super) async fn route(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
) -> HostResult<Route> {
    let target = Target::of(red);
    let mut attribution = Box::pin(attribute(host, red, &concrete(failing))).await;
    if attribution.findings.is_empty() {
        attribution.findings.push(Finding::summary_only());
    }
    if let Some(opened_for) = repairs::repairing(red.task).await? {
        // The failures it was opened for are this repair task's work whoever shares them, and nothing else is.
        for finding in &mut attribution.findings {
            if finding
                .signature
                .as_ref()
                .is_some_and(|signature| opened_for.contains(signature))
            {
                finding.whose = Whose::Related;
            }
        }
    }
    let _lock = host.lock(TASKS, &red.task.to_string()).await?;
    let Some(_eviction_guard) = published(host, reviews, red).await? else {
        return Ok(Route::Wait);
    };
    if let Some(row) = retry::read(target.pull(), red.head)
        .await?
        .filter(Retry::open)
        && !settle(&target, reviews, &row, &attribution).await?
    {
        return Ok(Route::Wait);
    }
    let held = retry::held(target.pull()).await?;
    let repeats = |finding: &Finding| {
        held.as_ref().is_some_and(|held| {
            finding
                .signature
                .as_ref()
                .is_some_and(|signature| held.signatures.contains(signature))
        })
    };
    let (repeated, rest): (Vec<_>, Vec<_>) =
        attribution.findings.into_iter().partition(|f| repeats(f));
    attribution.findings = rest;
    attribution
        .mixed
        .extend(repeated.iter().map(|finding| finding.job));
    let held = held.filter(|_| !repeated.is_empty());
    if let Some(held) = &held {
        // Recorded whatever else failed: a repair of something else must not leave an explanation standing that this
        // head disproved.
        target.leave_queue().await?;
        if !held.repeats_on(red.head) {
            let again = Attribution {
                attempts: attribution.attempts.clone(),
                findings: repeated,
                ..Attribution::default()
            };
            let evidence = again.evidence(red.repository, &Whose::ALL);
            retry::repeat_again(target.pull(), held, red.head, &evidence).await?;
        }
    }
    if attribution.any(Whose::Related) {
        withdraw_question(red.task).await?;
        return Ok(Route::Repair(attribution));
    }
    if let Some(held) = held {
        reviews
            .set_admission_refusal(red.task, Some(CI_REPEATED.to_owned()))
            .await?;
        target.ask_about_repeat(&held).await?;
        return Ok(Route::Wait);
    }
    Ok(Route::Elsewhere(attribution))
}

/// The failed checks that are jobs of their own.
fn concrete<'a>(failing: &[Failing<'a>]) -> Vec<Failing<'a>> {
    failing
        .iter()
        .filter(|check| check.concrete())
        .cloned()
        .collect()
}

/// Settles the open rerun `row` with a newer completed attempt. `false` while there is none or it cannot be told what
/// came of it.
async fn settle(
    target: &Target<'_>,
    reviews: &dyn TaskReviews,
    row: &Retry,
    attribution: &Attribution,
) -> HostResult<bool> {
    reviews
        .set_admission_refusal(target.task, Some(CI_RETRY.to_owned()))
        .await?;
    let newer = attribution
        .attempts
        .values()
        .find(|read| row.precedes(read.run, read.attempt));
    let Some(newer) = newer else {
        target.ask_if_unanswered(row, Seen::Nothing).await?;
        return Ok(false);
    };
    if !newer.completed {
        // Its required checks can be settled while another job of the run still waits for a runner.
        target.ask_if_unanswered(row, Seen::Running).await?;
        return Ok(false);
    }
    let repeated: Vec<FailureSignature> = attribution
        .findings
        .iter()
        .filter_map(|finding| finding.signature.clone())
        .filter(|signature| row.signatures.contains(signature))
        .collect();
    if !repeated.is_empty() {
        let mut again = Attribution {
            attempts: attribution.attempts.clone(),
            findings: attribution.findings.clone(),
            ..Attribution::default()
        };
        again.findings.retain(|finding| {
            finding
                .signature
                .as_ref()
                .is_some_and(|signature| repeated.contains(signature))
        });
        let evidence = again.evidence(target.repository, &Whose::ALL);
        target.leave_queue().await?;
        retry::repeat(
            target.pull(),
            target.head,
            (newer.run, newer.attempt),
            &repeated,
            &evidence,
        )
        .await?;
        tracing::warn!(
            task = target.task,
            pr = target.number,
            head = target.head.as_str(),
            run = newer.run,
            attempt = newer.attempt,
            "An unrelated CI failure came back after its one rerun; holding the pull request"
        );
        return Ok(true);
    }
    let unread = attribution
        .findings
        .iter()
        .any(|finding| finding.signature.is_none() && finding.whose == Whose::Uncertain);
    if unread && !row.signatures.is_empty() {
        target.leave_queue().await?;
        target
            .ask(
                "the one rerun failed too, and its log does not say whether the same failure came back.",
                &format!(
                    "Before the rerun:\n{}After it:\n{}",
                    row.evidence,
                    attribution.evidence(target.repository, &Whose::ALL)
                ),
                &attribution.diagnostic_tails(&Whose::ALL),
            )
            .await?;
        return Ok(false);
    }
    retry::settle(target.pull(), target.head.as_str(), State::Cleared).await?;
    Ok(true)
}

/// Red CI that is only infrastructure: the head's one rerun goes to jobs that provably ended before the checkout.
/// Whether it took over from the ordinary wait for another run.
pub(super) async fn infrastructure(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
) -> HostResult<bool> {
    let target = Target::of(red);
    let checks = concrete(failing);
    let row = retry::read(target.pull(), red.head).await?;
    if row.is_none() && (checks.is_empty() || checks.iter().any(|check| check.job.is_none())) {
        return Ok(false);
    }
    let attribution = Box::pin(attribute(&**host, red, &checks)).await;
    if let Some(row) = row {
        let newer = attribution
            .attempts
            .values()
            .find(|read| row.precedes(read.run, read.attempt))
            .map(|read| read.completed);
        // A claim is written and answered under this lock, so one still open here has lost its answer.
        let _lock = host.lock(TASKS, &red.task.to_string()).await?;
        let Some(_eviction_guard) = published(&**host, &**reviews, red).await? else {
            return Ok(false);
        };
        let Some(row) = retry::read(target.pull(), red.head).await? else {
            return Ok(false);
        };
        if row.open() && newer != Some(true) {
            reviews
                .set_admission_refusal(red.task, Some(CI_RETRY.to_owned()))
                .await?;
            let seen = match newer {
                Some(_) => Seen::Running,
                None => Seen::Nothing,
            };
            target.ask_if_unanswered(&row, seen).await?;
            return Ok(true);
        }
        if row.state == State::Held {
            return Ok(false);
        }
        target.leave_queue().await?;
        retry::settle(target.pull(), red.head.as_str(), State::Cleared).await?;
        reviews
            .set_admission_refusal(red.task, Some(CI_INFRA_FAILURE.to_owned()))
            .await?;
        target
            .ask(
                OUTAGE_AGAIN,
                &attribution.evidence(red.repository, &Whose::ALL),
                &attribution.diagnostic_tails(&Whose::ALL),
            )
            .await?;
        return Ok(true);
    }
    if attribution.outage_jobs().is_none() {
        return Ok(false);
    }
    elsewhere(host, reviews, red, failing, attribution).await?;
    Ok(true)
}

/// Ask about failures outside the task. Only a proven outage can claim a rerun.
pub(super) async fn elsewhere(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
    attribution: Attribution,
) -> HostResult<()> {
    let target = Target::of(red);
    let evidence = attribution.evidence(red.repository, &Whose::ALL);
    let diagnostic_tails = attribution.diagnostic_tails(&Whose::ALL);
    let lock = host.lock(TASKS, &red.task.to_string()).await?;
    let Some(eviction_guard) = published(&**host, &**reviews, red).await? else {
        return Ok(());
    };
    if blocked(&tasks::find(red.task).await?) {
        return Ok(());
    }
    let row = retry::read(target.pull(), red.head).await?;
    if row.as_ref().is_some_and(Retry::open) {
        // Another read claimed the rerun while this one attributed the same failures.
        return Ok(());
    }
    target.leave_queue().await?;
    reviews
        .set_admission_refusal(red.task, Some(NOT_GREEN.to_owned()))
        .await?;
    let ask = |headline| target.ask(headline, &evidence, &diagnostic_tails);
    let Some(jobs) = attribution.outage_jobs() else {
        let headline = if attribution.any(Whose::Uncertain) {
            "Orbit cannot tell whether this change caused a failed check. Run it again on GitHub, or use task:start to give the failure to this task."
        } else if row.is_some() {
            "this head already used its one automatic rerun, and other checks fail now. Run them again on GitHub, or use task:start to give the failure to this task."
        } else {
            "the failed checks appear unrelated to this change or shared with other work. Review the evidence or use task:start to give the failure to this task."
        };
        return ask(headline).await;
    };
    if row.is_some() {
        return ask(OUTAGE_AGAIN).await;
    }
    let attempts: Vec<_> = attribution.attempts.values().collect();
    let [attempt] = attempts.as_slice() else {
        return ask("Orbit could not verify a single workflow run for the outage. Check the failed jobs on GitHub.").await;
    };
    // GitHub refuses to run jobs of a run that still works. Its end is read again.
    if !attempt.completed || !still_published(red).await? {
        return Ok(());
    }
    // Only attributed jobs are ever asked for. The summaries run again because they need those.
    let request = FailedJobsRerun {
        run: attempt.run,
        attempt: attempt.attempt,
        head: red.ci.head.clone(),
        jobs: jobs.into_iter().collect(),
        summaries: failing
            .iter()
            .filter(|check| check.run == Some(attempt.run) && !check.concrete())
            .filter_map(|check| check.job)
            .collect(),
    };
    let signatures: Vec<_> = attribution
        .findings
        .iter()
        .filter_map(|finding| finding.signature.clone())
        .collect();
    let Some(repository_id) = red.repository_id else {
        return Ok(());
    };
    if !retry::claim(
        target.pull(),
        red.task,
        red.head,
        (attempt.run, attempt.attempt),
        &signatures,
        &evidence,
    )
    .await?
    {
        return Ok(());
    }
    withdraw_question(red.task).await?;
    reviews
        .set_admission_refusal(red.task, Some(CI_RETRY.to_owned()))
        .await?;
    drop(eviction_guard);
    // A webhook request may end before GitHub answers: the claim's own Operation outlives it and keeps the lock.
    let worker = Arc::clone(host);
    let (task, number) = (red.task, red.number);
    let (head, repository) = (red.head.clone(), red.repository.clone());
    let eviction = red.eviction.clone();
    host.start_internal_operation(
        RETRY,
        lock,
        Box::pin(async move {
            let target = Target {
                eviction: eviction.is_some(),
                task,
                number,
                head: &head,
                repository: &repository,
            };
            let outcome = worker
                .github_rerun_failed_jobs(repository.project, repository_id, request)
                .await;
            // The rerun request can outlive its queue cycle too. Its answer must
            // never reopen attention or leave a pending retry on the new entry.
            let _eviction_guard = if let Some(eviction) = &eviction {
                let Some(guard) = super::reactive::lock_current_eviction(
                    &*worker,
                    &repository,
                    number,
                    &head,
                    eviction,
                )
                .await?
                else {
                    return retry::settle(target.pull(), head.as_str(), State::Cleared).await;
                };
                Some(guard)
            } else {
                None
            };
            let headline = match outcome {
                Ok(RerunOutcome::Accepted) => {
                    return retry::settle(target.pull(), head.as_str(), State::Pending).await;
                }
                // Someone else ran it again: that attempt is this head's rerun, and the next read judges it.
                Ok(RerunOutcome::Changed) => return Ok(()),
                Ok(RerunOutcome::Broader) => {
                    "GitHub would run other failed jobs of this attempt too, so Orbit ran none. Run the failed jobs again on GitHub."
                }
                Ok(RerunOutcome::Denied) => {
                    "GitHub refused to run a failure this change did not cause once more. Give the GitHub App Actions write access and approve it for this installation, then run the failed jobs again on GitHub."
                }
                Ok(RerunOutcome::Unknown) | Err(_) => {
                    "Orbit asked GitHub to run a failure this change did not cause once more and got no clear answer. It does not ask again. Look at the run on GitHub."
                }
            };
            target.ask(headline, &evidence, &diagnostic_tails).await
        }),
    )
    .await?;
    Ok(())
}

/// Whether GitHub still shows the published pull request open at the attributed head and base, with no conflict.
async fn still_published(red: &RedCi<'_>) -> HostResult<bool> {
    let live = red.repository.pull(red.number).await?;
    Ok(live.state == "open"
        && !live.merged
        && live.head.sha == red.head.as_str()
        && live.head.name == red.head_branch
        && live.base.name == red.base_branch
        && live.mergeable != Some(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_note_reserves_budget_for_structured_findings_and_stable_note_ignores_tails() {
        let header = "Hosted CI needs a person: Orbit cannot tell\nTask 1 · head abc\n";
        let findings = format!(
            "{header}{}- last-check: structured finding preserved\n",
            "- check: structured finding line\n".repeat(160)
        );
        assert!(findings.len() > 5000 && findings.len() < MAX_NOTE_BYTES);
        let huge_tail = format!("- lint:\n  | {}\n", "stderr-noise ".repeat(400));

        let (stable_a, note_a) = compose_note(&findings, &huge_tail);
        let (stable_b, note_b) =
            compose_note(&findings, "- lint:\n  | completely different tail\n");

        // Structured findings are never truncated by a large diagnostic tail.
        assert_eq!(stable_a, findings);
        assert_eq!(stable_b, findings);
        assert!(note_a.contains("- last-check: structured finding preserved"));
        assert!(note_a.len() <= MAX_NOTE_BYTES);
        assert!(note_a.contains(LOG_TAIL_MARKER));

        // Deduplication compares only stable findings and ignores changing diagnostic tails.
        assert_eq!(stable_note(&note_a), stable_a);
        assert_eq!(stable_note(&note_b), stable_b);
        assert_eq!(stable_note(&note_a), stable_note(&note_b));

        // When structured findings already fill MAX_NOTE_BYTES, diagnostic tails are omitted cleanly.
        let full = "x".repeat(MAX_NOTE_BYTES + 200);
        let (stable_full, note_full) = compose_note(&full, "- lint:\n  | tail\n");
        assert_eq!(stable_full.len(), MAX_NOTE_BYTES);
        assert_eq!(note_full, stable_full);
        assert!(!note_full.contains(LOG_TAIL_MARKER));
    }
}
