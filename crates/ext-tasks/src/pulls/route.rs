//! What red CI on a task's published head leads to once each failure is attributed ([`super::attribution`]): the task
//! repairs what its change can cause, GitHub runs the rest once more ([`super::retry`]), and a person gets what the
//! evidence cannot decide or what came back. The attention it sets is its own: every later read replaces or clears it.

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
    ownership::{self, Held},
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
/// How it starts while Orbit ends the wait by itself.
const WAITS: &str = "Hosted CI waits for a repair";
/// What the attention about a repeated failure says first. Nothing decides by this text: the hold does.
const REPEATED: &str = "a failure this change did not cause came back after its one rerun. The pull request stays held until the repair is on the default branch and in this pull request, whatever its checks show.";
/// The longest note.
const MAX_NOTE_BYTES: usize = 6000;
const OUTAGE_AGAIN: &str = "GitHub or its runner stopped the checks again after this head's one rerun. Run them again on GitHub once the outage is over.";
const SERVICE_DOWN: &str = "an external service failed these tests again after this head's one rerun, as their own errors show. Orbit opens no repair for it. Check that service, and run the checks again on GitHub once it answers.";
const SERVICE_BESIDE: &str = "an external service failed some of these tests, as their own errors show. Orbit opens no repair for that, only for the checks that the base branch fails too. Check that service. These tests run again with the next update of the pull request.";
const UNDECIDED: &str = "Orbit cannot tell whether this change caused a failed check. Run it again on GitHub, or use task:start to give the failure to this task.";
const SPENT: &str = "this head already used its one automatic rerun, and other checks fail now. Run them again on GitHub, or use task:start to give the failure to this task.";
const NOT_FINISHED: &str = "the one rerun of a failure this change did not cause has not finished. Look at the run on GitHub.";
const NOT_GREEN: &str = "tasks.pr_merge.ci_not_green";

/// Whether the task's attention is this module's own.
pub(crate) fn asked(group: &Row) -> bool {
    group.attention.as_ref().is_some_and(|attention| {
        attention.reason == AttentionReason::CheckFailed
            && attention
                .message
                .as_deref()
                .is_some_and(|message| message.starts_with(NOTE) || message.starts_with(WAITS))
    })
}

/// Whether the task's attention only says that its pull request waits for another task's repair.
pub(crate) fn waits_for_repair(group: &Row) -> bool {
    asked(group) && says(group, WAITS)
}

/// Whether the task's attention offers another failure to its implementer. Any other wording, also of an earlier version,
/// leaves a held pull request to the repair of its failure.
pub(super) fn offers_failure(group: &Row) -> bool {
    asked(group) && (says(group, UNDECIDED) || says(group, SPENT))
}

fn says(group: &Row, text: &str) -> bool {
    group
        .attention
        .as_ref()
        .and_then(|attention| attention.message.as_deref())
        .is_some_and(|message| message.contains(text))
}

/// Whether other attention holds the task. This module's own never keeps CI from being read again.
pub(crate) fn blocked(group: &Row) -> bool {
    group.attention.is_some() && !asked(group)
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

    pub(super) fn pull(&self) -> Pull {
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
                return Ok(());
            }
            NOT_FINISHED
        } else if row.state == State::Claimed {
            "Orbit asked GitHub to run a failure this change did not cause once more and got no clear answer. It does not ask again. Look at the run on GitHub, and give the GitHub App Actions write access if it lacks it."
        } else if row.overdue(Utc::now()) {
            "the one rerun of a failure this change did not cause has not started. Look at the run on GitHub."
        } else {
            // GitHub can show the failed attempt for a moment after it accepted the rerun.
            return Ok(());
        };
        self.leave_queue().await?;
        self.ask(headline, &row.evidence).await
    }

    /// Asks a person with the evidence. A question already asked stays as it is, other attention is never replaced, and
    /// a reviewer at work is not interrupted: the read after its verdict asks.
    async fn ask(&self, headline: &str, evidence: &str) -> HostResult<()> {
        self.say(NOTE, headline, evidence).await
    }

    async fn say(&self, start: &str, headline: &str, evidence: &str) -> HostResult<()> {
        let mut note = format!(
            "{start}: {headline}\nTask {} · pull request https://github.com/{}/pull/{} · head {}\n{evidence}",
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

    /// Takes the head out of GitHub's merge queue before its red CI holds the pull request, waits for a rerun, goes to a
    /// person or is given to the task. When GitHub refuses, or shows another head than the published one, nothing is
    /// recorded and a later read tries again. A managed draft is in no queue.
    pub(super) async fn leave_queue(&self) -> HostResult<()> {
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

    /// Shows whose the repeated failures are now, with a link to each repair and the evidence.
    /// `services` is what an external service failed beside them.
    pub(super) async fn ask_about_repeat(&self, held: &Held, services: &str) -> HostResult<()> {
        let start = if held.in_hand() { WAITS } else { NOTE };
        self.say(
            start,
            REPEATED,
            &format!(
                "{}{}{}",
                held.owners(),
                if services.is_empty() {
                    String::new()
                } else {
                    format!("An external service failed these beside them. Check that service:\n{services}")
                },
                held.evidence()
            ),
        )
        .await
    }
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
        task,
        number: published.number,
        head: &published.commit,
        repository: &repository,
    }
    .leave_queue()
    .await
}

/// Withdraws this module's own question, if it is still asked.
async fn withdraw_question(task: i64) -> HostResult<()> {
    if asked(&tasks::find(task).await?) {
        crate::clear_attention(task).await?;
    }
    Ok(())
}

/// Brings the head's rerun, its hold and question up to date with live CI before anything else reads the task: green CI
/// ends a rerun and a question, a running rerun is waited for within its bound, and a question about an earlier head
/// ends. Only a landed repair ends a hold. Settled red CI is left to [`route`].
pub(super) async fn refresh(
    host: &dyn Host,
    target: Target<'_>,
    base_branch: &str,
) -> HostResult<()> {
    let group = tasks::find(target.task).await?;
    let row = retry::read(target.pull(), target.head).await?;
    if !asked(&group)
        && !row.as_ref().is_some_and(Retry::open)
        && retry::held(target.pull()).await?.is_empty()
    {
        return Ok(());
    }
    let ci = Ci::read(target.repository, base_branch, target.head.clone()).await?;
    // A claim is written and answered under this lock, so one still open here has lost its answer.
    let _lock = host.lock(TASKS, &target.task.to_string()).await?;
    let held = ownership::secure(host, &target).await?;
    if held.moved {
        return Ok(());
    }
    let group = tasks::find(target.task).await?;
    let row = retry::read(target.pull(), target.head).await?;
    let earlier = group
        .attention
        .as_ref()
        .and_then(|attention| attention.message.as_deref())
        .is_some_and(|message| !message.contains(target.head.as_str()));
    if ci.green {
        retry::settle(target.pull(), target.head.as_str(), State::Cleared).await?;
    } else if ci.settled() && held.published {
        if asked(&group) && (earlier || (held.is_empty() && waits_for_repair(&group))) {
            withdraw_question(target.task).await?;
        }
        return Ok(());
    } else if let Some(row) = row.filter(Retry::open) {
        if row.overdue(Utc::now()) {
            target.leave_queue().await?;
            return target.ask(NOT_FINISHED, &row.evidence).await;
        }
        if row.state == State::Claimed {
            // The answer was lost, yet the checks run again.
            retry::settle(target.pull(), target.head.as_str(), State::Pending).await?;
        }
    }
    if held.is_empty() {
        return withdraw_question(target.task).await;
    }
    target.leave_queue().await?;
    crate::merge::Reviews
        .set_admission_refusal(target.task, Some(CI_REPEATED.to_owned()))
        .await?;
    target.ask_about_repeat(&held, "").await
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
    let held = ownership::secure(host, &target).await?;
    if held.moved {
        return Ok(Route::Wait);
    }
    let (repeated, rest): (Vec<_>, Vec<_>) = attribution
        .findings
        .into_iter()
        .partition(|finding| finding.signature.as_ref().is_some_and(|s| held.holds(s)));
    attribution.findings = rest;
    attribution
        .mixed
        .extend(repeated.iter().map(|finding| finding.job));
    if !repeated.is_empty() {
        target.leave_queue().await?;
    }
    if attribution.any(Whose::Related) {
        withdraw_question(red.task).await?;
        return Ok(Route::Repair(attribution));
    }
    if !repeated.is_empty() {
        reviews
            .set_admission_refusal(red.task, Some(CI_REPEATED.to_owned()))
            .await?;
        target
            .ask_about_repeat(&held, &attribution.services(red.repository))
            .await?;
        return Ok(Route::Wait);
    }
    Ok(Route::Elsewhere(attribution))
}

/// Asks a person about the failures of external services beside checks that wait for a repair of the base branch, and
/// withdraws that question once there are none.
pub(super) async fn ask_about_services(
    host: &dyn Host,
    red: &RedCi<'_>,
    attribution: &Attribution,
) -> HostResult<()> {
    let services = attribution.services(red.repository);
    let _lock = host.lock(TASKS, &red.task.to_string()).await?;
    if services.is_empty() {
        let group = tasks::find(red.task).await?;
        if asked(&group) && says(&group, SERVICE_BESIDE) {
            crate::clear_attention(red.task).await?;
        }
        return Ok(());
    }
    Target::of(red).ask(SERVICE_BESIDE, &services).await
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
    // What the same test's own output blames on an external service in both attempts is no failure of the repository. One
    // attempt alone does not say that the other failed for the same reason.
    let repeated: Vec<FailureSignature> = attribution
        .findings
        .iter()
        .filter_map(|finding| Some((finding.signature.clone()?, finding.outage.is_some())))
        .filter(|(signature, outage)| {
            row.signatures.contains(signature) && !(*outage && row.outages.contains(signature))
        })
        .map(|(signature, _)| signature)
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
    rerun(host, reviews, red, failing, attribution, "").await?;
    Ok(true)
}

/// Runs failures that are not the task's once more, or asks a person when the evidence, the head's spent rerun or
/// several workflow runs forbid it. `released` is what a wait for the base branch found, for the evidence.
pub(super) async fn rerun(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
    attribution: Attribution,
    released: &str,
) -> HostResult<()> {
    let target = Target::of(red);
    let evidence = format!(
        "{released}{}",
        attribution.evidence(red.repository, &Whose::ALL)
    );
    let lock = host.lock(TASKS, &red.task.to_string()).await?;
    if !published(&**host, &**reviews, red).await? || blocked(&tasks::find(red.task).await?) {
        return Ok(());
    }
    let row = retry::read(target.pull(), red.head).await?;
    if row.as_ref().is_some_and(Retry::open) {
        // Another read claimed the rerun while this one attributed the same failures.
        return Ok(());
    }
    target.leave_queue().await?;
    let spent = row.is_some();
    let attempts: Vec<_> = attribution.attempts.values().collect();
    let refused = if attribution.any(Whose::Uncertain) {
        Some(UNDECIDED)
    } else if spent
        && attribution
            .findings
            .iter()
            .all(|finding| finding.whose == Whose::Infrastructure)
    {
        Some(OUTAGE_AGAIN)
    } else if spent && attribution.only_outages() {
        Some(SERVICE_DOWN)
    } else if spent {
        Some(SPENT)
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
        // The question replaces the one about an earlier repeat, which still holds the pull request.
        let held = ownership::held(target.pull(), red.task).await?;
        return target
            .ask(headline, &format!("{evidence}{}", held.owners()))
            .await;
    }
    let attempt = attempts[0];
    // GitHub refuses to run jobs of a run that still works. Its end is read again.
    if !attempt.completed || !still_published(red).await? {
        return Ok(());
    }
    // Only attributed jobs are ever asked for. The summaries run again because they need those.
    let request = FailedJobsRerun {
        run: attempt.run,
        attempt: attempt.attempt,
        head: red.head.clone(),
        jobs: attribution.elsewhere().into_iter().collect(),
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
    let outages: Vec<_> = attribution
        .findings
        .iter()
        .filter(|finding| finding.outage.is_some())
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
        (&signatures, &outages),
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
