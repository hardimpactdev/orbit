//! What red CI on a task's published head leads to once each failure is attributed ([`super::attribution`]): the task
//! repairs what its change can cause, GitHub runs the rest once more ([`super::retry`]), and a person gets what the
//! evidence cannot decide or what came back. The attention it sets is its own: every later read replaces or clears it.

use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{
    Host, HostResult,
    ci::{FailedJobsRerun, FailureSignature, RerunOutcome},
    task_merge::TaskReviews,
};
use orbit_proto::instance_check::Commit;

use super::{
    Ci, Repository, TASKS,
    attribution::{Attribution, Finding, Whose, attribute},
    red_ci::{CI_INFRA_FAILURE, Failing, INFRA_CONCLUSIONS, RedCi, published},
    repairs,
    retry::{self, CI_REPEATED, CI_RETRY, Pull, Retry, State},
};
use crate::{model::AttentionReason, store::Row, tasks, workflow};

/// The internal Operation that asks GitHub to run the attributed failed jobs once more.
const RETRY: &str = "tasks.ci_retry";
/// How the attention this module sets starts.
const NOTE: &str = "Hosted CI needs a person";
/// The longest note.
const MAX_NOTE_BYTES: usize = 6000;
const OUTAGE_AGAIN: &str = "GitHub or its runner stopped the checks again after this head's one rerun. Run them again on GitHub once the outage is over.";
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

/// Whether other attention holds the task. This module's own never keeps CI from being read again.
pub(crate) fn blocked(group: &Row) -> bool {
    group.attention.is_some() && !asked(group)
}

/// The pull request head a decision is about.
#[derive(Clone, Copy)]
pub(super) struct Target<'a> {
    pub task: i64,
    pub number: u64,
    pub head: &'a Commit,
    pub repository: &'a Repository,
}

impl<'a> Target<'a> {
    fn of(red: &RedCi<'a>) -> Self {
        Self {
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

    /// Asks a person with the evidence. A question already asked stays as it is, other attention is never replaced, and
    /// a reviewer at work is not interrupted: the read after its verdict asks.
    async fn ask(&self, headline: &str, evidence: &str) -> HostResult<()> {
        let mut note = format!(
            "{NOTE}: {headline}\nTask {} · pull request https://github.com/{}/pull/{} · head {}\n{evidence}",
            self.task,
            self.repository.name,
            self.number,
            self.head.as_str(),
        );
        note.truncate(note.floor_char_boundary(MAX_NOTE_BYTES));
        let group = tasks::find(self.task).await?;
        let same = group
            .attention
            .as_ref()
            .is_some_and(|attention| attention.message.as_deref() == Some(note.as_str()));
        if blocked(&group) || same || !workflow::waits_on_hosted_ci(self.task).await? {
            return Ok(());
        }
        crate::flag_attention(self.task, AttentionReason::CheckFailed, Some(&note)).await?;
        crate::park::schedule(self.task).await;
        Ok(())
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
        self.ask(
            "a failure this change did not cause came back after its one rerun. The pull request stays held until a newer approved head with the documented repair is green. Use task:start to give the repair to this task.",
            &evidence,
        )
        .await
    }
}

/// Withdraws this module's own question, if it is still asked.
async fn withdraw_question(task: i64) -> HostResult<()> {
    if asked(&tasks::find(task).await?) {
        crate::clear_attention(task).await?;
    }
    Ok(())
}

/// Brings the head's rerun and question up to date with live CI before anything else reads the task: green CI ends
/// both, a running rerun is waited for within its bound, and a question about an earlier head ends. Settled red CI is
/// left to [`route`].
pub(super) async fn refresh(
    host: &dyn Host,
    target: Target<'_>,
    base_branch: &str,
) -> HostResult<()> {
    let group = tasks::find(target.task).await?;
    let row = retry::read(target.pull(), target.head).await?;
    if !asked(&group) && !row.as_ref().is_some_and(Retry::open) {
        return Ok(());
    }
    let ci = Ci::read(target.repository, base_branch, target.head.clone()).await?;
    // A claim is written and answered under this lock, so one still open here has lost its answer.
    let _lock = host.lock(TASKS, &target.task.to_string()).await?;
    let group = tasks::find(target.task).await?;
    let row = retry::read(target.pull(), target.head).await?;
    let held = row.as_ref().filter(|row| row.state == State::Held);
    let earlier = group
        .attention
        .as_ref()
        .and_then(|attention| attention.message.as_deref())
        .is_some_and(|message| !message.contains(target.head.as_str()));
    if asked(&group) && earlier {
        withdraw_question(target.task).await?;
    }
    if ci.green {
        retry::settle(target.pull(), target.head.as_str(), State::Cleared).await?;
        return match held {
            Some(held) => target.ask_about_repeat(held).await,
            None => withdraw_question(target.task).await,
        };
    }
    if ci.settled() || held.is_some() {
        return Ok(());
    }
    match row.filter(Retry::open) {
        Some(row) if row.overdue(Utc::now()) => {
            target
                .ask(
                    "the one rerun of a failure this change did not cause has not finished. Look at the run on GitHub.",
                    &row.evidence,
                )
                .await
        }
        row => {
            if row.is_some_and(|row| row.state == State::Claimed) {
                // The answer was lost, yet the checks run again.
                retry::settle(target.pull(), target.head.as_str(), State::Pending).await?;
            }
            withdraw_question(target.task).await
        }
    }
}

/// Where red CI goes.
pub(super) enum Route {
    /// The task repairs the related failures.
    Repair(Attribution),
    /// Nothing is the task's to do now: a rerun runs, or a person was asked.
    Wait,
    /// No failure is the task's. The base branch's own repair comes before [`rerun`].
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
    let mut attribution = attribute(host, red, &concrete(failing)).await;
    if attribution.findings.is_empty() {
        attribution.findings.push(Finding::summary_only());
    }
    if repairs::repairing(red.task).await? {
        // What the base branch shares is this task's work.
        for finding in &mut attribution.findings {
            if finding.shared {
                finding.whose = Whose::Related;
            }
        }
    }
    let _lock = host.lock(TASKS, &red.task.to_string()).await?;
    if !published(host, reviews, red).await? {
        return Ok(Route::Wait);
    }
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
    if attribution.any(Whose::Related) {
        withdraw_question(red.task).await?;
        return Ok(Route::Repair(attribution));
    }
    if let Some(held) = held.filter(|_| !repeated.is_empty()) {
        reviews
            .set_admission_refusal(red.task, Some(CI_REPEATED.to_owned()))
            .await?;
        target.ask_about_repeat(&held).await?;
        return Ok(Route::Wait);
    }
    Ok(Route::Elsewhere(attribution))
}

/// The checks that failed by themselves. A job cancelled beside a real failure, as in a fail-fast matrix, did not.
fn concrete<'a>(failing: &[Failing<'a>]) -> Vec<Failing<'a>> {
    let concrete = || failing.iter().filter(|check| check.concrete());
    let code = |check: &&Failing<'_>| !INFRA_CONCLUSIONS.contains(&check.conclusion);
    let any = concrete().any(|check| code(&check));
    concrete()
        .filter(|check| !any || code(check))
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
        // GitHub can show the failed attempt for a moment after it accepted the rerun.
        if row.state == State::Claimed {
            target
                .ask(
                    "Orbit asked GitHub to run a failure this change did not cause once more and got no clear answer. It does not ask again. Look at the run on GitHub, and give the GitHub App Actions write access if it lacks it.",
                    &row.evidence,
                )
                .await?;
        } else if row.overdue(Utc::now()) {
            target
                .ask(
                    "the one rerun of a failure this change did not cause has not started. Look at the run on GitHub.",
                    &row.evidence,
                )
                .await?;
        }
        return Ok(false);
    };
    if !newer.completed {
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
        };
        again.findings.retain(|finding| {
            finding
                .signature
                .as_ref()
                .is_some_and(|signature| repeated.contains(signature))
        });
        let evidence = again.evidence(target.repository, &Whose::ALL);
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
        target
            .ask(
                "the one rerun failed too, and its log does not say whether the same failure came back.",
                &format!(
                    "Before the rerun:\n{}After it:\n{}",
                    row.evidence,
                    attribution.evidence(target.repository, &Whose::ALL)
                ),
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
    if checks.is_empty() || checks.iter().any(|check| check.job.is_none()) {
        return Ok(false);
    }
    let attribution = attribute(&**host, red, &checks).await;
    if let Some(row) = row {
        let newer = attribution
            .attempts
            .values()
            .any(|read| row.precedes(read.run, read.attempt));
        if row.open() && !newer {
            return Ok(false);
        }
        let _lock = host.lock(TASKS, &red.task.to_string()).await?;
        retry::settle(target.pull(), red.head.as_str(), State::Cleared).await?;
        reviews
            .set_admission_refusal(red.task, Some(CI_INFRA_FAILURE.to_owned()))
            .await?;
        target
            .ask(
                OUTAGE_AGAIN,
                &attribution.evidence(red.repository, &Whose::ALL),
            )
            .await?;
        return Ok(true);
    }
    if attribution
        .findings
        .iter()
        .any(|finding| finding.whose != Whose::Infrastructure)
    {
        return Ok(false);
    }
    rerun(host, reviews, red, failing, attribution).await?;
    Ok(true)
}

/// Runs failures that are not the task's once more, or asks a person when the evidence, the head's spent rerun or
/// several workflow runs forbid it.
pub(super) async fn rerun(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
    attribution: Attribution,
) -> HostResult<()> {
    let target = Target::of(red);
    let evidence = attribution.evidence(red.repository, &Whose::ALL);
    let lock = host.lock(TASKS, &red.task.to_string()).await?;
    if !published(&**host, &**reviews, red).await? || blocked(&tasks::find(red.task).await?) {
        return Ok(());
    }
    let row = retry::read(target.pull(), red.head).await?;
    if row.as_ref().is_some_and(Retry::open) {
        // Another read claimed the rerun while this one attributed the same failures.
        return Ok(());
    }
    let spent = row.is_some();
    let attempts: Vec<_> = attribution.attempts.values().collect();
    let refused = if attribution.any(Whose::Uncertain) {
        Some(
            "Orbit cannot tell whether this change caused a failed check. Run it again on GitHub, or use task:start to give the failure to this task.",
        )
    } else if spent
        && attribution
            .findings
            .iter()
            .all(|finding| finding.whose == Whose::Infrastructure)
    {
        Some(OUTAGE_AGAIN)
    } else if spent {
        Some(
            "this head already used its one automatic rerun, and other checks fail now. Run them again on GitHub, or use task:start to give the failure to this task.",
        )
    } else if attempts.len() != 1 {
        Some(
            "failures this change did not cause are in several workflow runs. Run them again on GitHub.",
        )
    } else {
        None
    };
    reviews
        .set_admission_refusal(red.task, Some(NOT_GREEN.to_owned()))
        .await?;
    if let Some(headline) = refused {
        return target.ask(headline, &evidence).await;
    }
    let attempt = attempts[0];
    // GitHub refuses to run jobs of a run that still works. Its end is read again.
    if !attempt.completed || !still_published(red).await? {
        return Ok(());
    }
    let of_run = || {
        failing
            .iter()
            .filter(|check| check.run == Some(attempt.run))
    };
    let ids = |concrete: bool| {
        of_run()
            .filter(|check| check.concrete() == concrete)
            .filter_map(|check| check.job)
            .collect::<Vec<_>>()
    };
    let request = FailedJobsRerun {
        run: attempt.run,
        attempt: attempt.attempt,
        head: red.head.clone(),
        jobs: ids(true),
        summaries: ids(false),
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
    // A webhook request may end before GitHub answers: the claim's own Operation outlives it and keeps the lock.
    let worker = Arc::clone(host);
    let (task, number) = (red.task, red.number);
    let (head, repository) = (red.head.clone(), red.repository.clone());
    host.start_internal_operation(
        RETRY,
        lock,
        Box::pin(async move {
            let target = Target {
                task,
                number,
                head: &head,
                repository: &repository,
            };
            let outcome = worker
                .github_rerun_failed_jobs(repository.project, repository_id, request)
                .await;
            let headline = match outcome {
                Ok(RerunOutcome::Accepted) => {
                    return retry::settle(target.pull(), head.as_str(), State::Pending).await;
                }
                // Someone else ran it again: that attempt is this head's rerun, and the next read judges it.
                Ok(RerunOutcome::Changed) => return Ok(()),
                Ok(RerunOutcome::Denied) => {
                    "GitHub refused to run a failure this change did not cause once more. Give the GitHub App Actions write access and approve it for this installation, then run the failed jobs again on GitHub."
                }
                Ok(RerunOutcome::Unknown) | Err(_) => {
                    "Orbit asked GitHub to run a failure this change did not cause once more and got no clear answer. It does not ask again. Look at the run on GitHub."
                }
            };
            target.ask(headline, &evidence).await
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
