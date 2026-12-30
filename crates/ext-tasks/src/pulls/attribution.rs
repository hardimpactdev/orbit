//! Whose failure red CI is, before anyone is woken for it. Each failure is compared with what the pull request's whole
//! diff can break and with the same failure in other work of the last 24 hours. The rules are fixed code: a missing or
//! contradicting fact leaves the failure to a person, and nothing here keeps a history.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::{TimeDelta, Utc};
use orbit_extension::{
    Host,
    ci::{
        CiScope, FailedAttempt, FailedCheckRun, FailedJob, FailureHistory, FailureHistoryQuery,
        FailurePeer, FailureSignature, HistoryGap, JobFailure,
    },
};

use super::{
    Repository,
    red_ci::{Failing, INFRA_CONCLUSIONS, RedCi},
};

/// How long the same failure in other work counts.
const WINDOW: TimeDelta = TimeDelta::hours(24);
/// A change here can change the planner that wrote the scope (`tools/ci-plan/surfaces.py`, `PLANNER_INPUTS`).
const PLANNER_INPUTS: [&str; 3] = [".github/", "tools/ci-plan/", "monorepo/"];
/// The most other pull requests whose changes are read for one failure.
const MAX_PEERS: usize = 5;

/// Whose a failure is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// The change can cause it and no other work shows it: the task repairs it.
    Related,
    /// The change cannot reach what failed.
    Unrelated,
    /// Other work that the change is not part of fails the same way.
    Shared,
    /// GitHub or its runner ended the job before the repository's code ran.
    Infrastructure,
    /// The evidence is missing or contradicts itself: a person decides.
    Uncertain,
}

impl Whose {
    pub(super) const ALL: [Self; 5] = [
        Self::Related,
        Self::Unrelated,
        Self::Shared,
        Self::Infrastructure,
        Self::Uncertain,
    ];
}

/// One failure, whose it is and why.
#[derive(Debug, Clone)]
pub(super) struct Finding {
    pub check: String,
    pub job: Option<u64>,
    pub run: Option<u64>,
    pub signature: Option<FailureSignature>,
    pub whose: Whose,
    /// How the change and the failure relate.
    pub scope: String,
    /// What other work showed.
    pub history: String,
    /// Bounded, redacted stderr tail when no concrete test or error was identified. Strictly
    /// diagnostic context; never used for attribution, matching, or retry deduplication.
    pub excerpt: Option<String>,
    /// The jobs of the base branch's recent pushes that failed the same way.
    pub base: BTreeSet<u64>,
}

impl Finding {
    fn unknown(check: &str, run: Option<u64>, job: Option<u64>, why: &str) -> Self {
        Self {
            check: check.to_owned(),
            job,
            run,
            signature: None,
            whose: Whose::Uncertain,
            scope: why.to_owned(),
            history: "not compared".to_owned(),
            excerpt: None,
            base: BTreeSet::new(),
        }
    }

    /// Red CI whose only failed checks summarize others.
    pub(super) fn summary_only() -> Self {
        Self::unknown(
            "Required checks",
            None,
            None,
            "only a summary check failed, and none of the jobs it summarizes did",
        )
    }

    /// What failed, in one line.
    pub(super) fn what(&self) -> String {
        match &self.signature {
            Some(signature) if signature.suite.is_empty() => signature.identity.clone(),
            Some(signature) => format!("{} {}", signature.suite, signature.identity),
            None => "no test or error identified".to_owned(),
        }
    }
}

/// The failures of one red read.
#[derive(Debug, Default)]
pub(super) struct Attribution {
    /// The run attempts read, by run.
    pub attempts: BTreeMap<u64, FailedAttempt>,
    /// The findings of required checks, and of those nothing shows to be optional.
    pub findings: Vec<Finding>,
    /// The checks a required context reports or is known to sum up, by name and job.
    pub required: BTreeSet<(String, Option<u64>)>,
    /// The jobs that also have a failure which was taken out of `findings`, so their log is not the task's alone.
    pub mixed: BTreeSet<Option<u64>>,
}

impl Attribution {
    pub(super) fn any(&self, whose: Whose) -> bool {
        self.findings.iter().any(|finding| finding.whose == whose)
    }

    /// The failures of check `name`.
    fn of(&self, name: &str) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(move |finding| finding.check == name)
    }

    /// Whether each failure of check `name` is also in `jobs`, the jobs that fail that check on the base branch now.
    /// An earlier attempt or push that failed this way has other jobs: that is history, not what is red there.
    pub(super) fn fails_in(&self, name: &str, jobs: &BTreeSet<u64>) -> bool {
        self.of(name).next().is_some()
            && self.of(name).all(|finding| !finding.base.is_disjoint(jobs))
    }

    /// What fails in check `name`.
    pub(super) fn signatures(&self, name: &str) -> Vec<FailureSignature> {
        self.of(name)
            .filter_map(|finding| finding.signature.clone())
            .collect()
    }

    /// A retry must cover only verified outages, including when a job has multiple findings.
    pub(super) fn outage_jobs(&self) -> Option<BTreeSet<u64>> {
        if self.findings.is_empty() || !self.mixed.is_empty() {
            return None;
        }
        self.findings
            .iter()
            .map(|finding| {
                finding
                    .job
                    .filter(|_| finding.whose == Whose::Infrastructure)
            })
            .collect()
    }

    /// The checks whose every failure is related, so their log shows nothing else.
    pub(super) fn only_related(&self, check: &Failing<'_>) -> bool {
        let mut findings = self
            .findings
            .iter()
            .filter(|finding| finding.job == check.job && finding.check == check.name)
            .peekable();
        !self.mixed.contains(&check.job)
            && findings.peek().is_some()
            && findings.all(|finding| finding.whose == Whose::Related)
    }

    /// The failures as stable structured evidence for a person: what failed, its job, and why it is
    /// whose. Diagnostic log tails are rendered separately by [`Self::diagnostic_tails`] so they
    /// never participate in attention deduplication or crowd out structured findings.
    pub(super) fn evidence(&self, repository: &Repository, whose: &[Whose]) -> String {
        self.evidence_for(&repository.name, whose)
    }

    fn evidence_for(&self, repository_name: &str, whose: &[Whose]) -> String {
        let mut text = String::new();
        for finding in self
            .findings
            .iter()
            .filter(|finding| whose.contains(&finding.whose))
        {
            let _ = writeln!(text, "- {}: {}", finding.check, finding.what());
            if let (Some(run), Some(job)) = (finding.run, finding.job) {
                let attempt = self
                    .attempts
                    .get(&run)
                    .map_or_else(String::new, |read| format!(" (attempt {})", read.attempt));
                let _ = writeln!(
                    text,
                    "  Job: {}{attempt}",
                    job_url_for(repository_name, run, job)
                );
            }
            let _ = writeln!(text, "  Change: {}", finding.scope);
            let _ = writeln!(text, "  Other work: {}", finding.history);
        }
        text
    }

    /// Display-only redacted log tails for unidentified failures (`signature.is_none()`). Appended
    /// after stable structured evidence within the remaining message budget; never used for
    /// deduplication, attribution, or retry matching.
    pub(super) fn diagnostic_tails(&self, whose: &[Whose]) -> String {
        let mut text = String::new();
        for finding in self
            .findings
            .iter()
            .filter(|finding| whose.contains(&finding.whose))
        {
            if finding.signature.is_none()
                && let Some(excerpt) = finding.excerpt.as_deref().filter(|tail| !tail.is_empty())
            {
                let _ = writeln!(text, "- {}:", finding.check);
                for line in excerpt.lines() {
                    let _ = writeln!(text, "  | {}", line.replace('<', "&lt;"));
                }
            }
        }
        text
    }
}

fn job_url(repository: &Repository, run: u64, job: u64) -> String {
    job_url_for(&repository.name, run, job)
}

fn job_url_for(repository_name: &str, run: u64, job: u64) -> String {
    format!("https://github.com/{repository_name}/actions/runs/{run}/job/{job}")
}

/// What the pull request changes, as GitHub lists it now, and the scope that covers it.
struct Change {
    paths: BTreeSet<String>,
    scope: Result<CiScope, Missing>,
    planner: bool,
}

/// How a failure relates to the change.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Relation {
    /// The log names a file the change touches.
    File(String),
    /// What failed owns, reads or builds against a changed path.
    Reaches(String),
    /// The whole change cannot reach what failed.
    Disjoint(String),
    Unknown(&'static str),
}

/// Reads the jobs behind `failing`, concrete checks of the published head, and says whose each failure is. An optional
/// check is left out, and one that nothing ties to a required check is a person's to judge.
pub(super) async fn attribute(
    host: &dyn Host,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
) -> Attribution {
    let mut result = Attribution::default();
    let mut runs = BTreeMap::<u64, Vec<FailedCheckRun>>::new();
    for check in failing {
        if red.ci.requires(check) {
            result.required.insert((check.name.to_owned(), check.job));
        }
        match (check.run, check.job, red.repository_id) {
            (Some(run), Some(job), Some(_)) => runs.entry(run).or_default().push(FailedCheckRun {
                job,
                name: check.name.to_owned(),
                conclusion: check.conclusion.to_owned(),
            }),
            _ => result.findings.push(Finding::unknown(
                check.name,
                check.run,
                check.job,
                "no GitHub Actions job reports this check, so nothing says what failed",
            )),
        }
    }
    let Some(repository_id) = red.repository_id else {
        return result;
    };
    for (run, checks) in runs {
        let attempt = host
            .github_failed_attempt(
                red.repository.project,
                repository_id,
                red.ci.head.clone(),
                run,
                checks.clone(),
            )
            .await;
        match attempt {
            Ok(attempt) if attempt.run == run => {
                compare(host, red, repository_id, &attempt, &checks, &mut result).await;
                result.attempts.insert(run, attempt);
            }
            _ => result.findings.extend(checks.iter().map(|check| {
                Finding::unknown(
                    &check.name,
                    Some(run),
                    Some(check.job),
                    "GitHub did not give this attempt's jobs in full",
                )
            })),
        }
    }
    result
}

async fn compare(
    host: &dyn Host,
    red: &RedCi<'_>,
    repository_id: u64,
    attempt: &FailedAttempt,
    checks: &[FailedCheckRun],
    result: &mut Attribution,
) {
    // The jobs whose own output says what failed.
    let mut judged = Vec::new();
    for job in &attempt.jobs {
        let excerpt = || {
            job.failures
                .is_empty()
                .then(|| job.excerpt.clone())
                .flatten()
        };
        let mut unknown = |why: String, excerpt: Option<String>| {
            let mut finding = Finding::unknown(&job.name, Some(attempt.run), Some(job.id), &why);
            finding.excerpt = excerpt;
            result.findings.push(finding);
        };
        let check = (job.name.clone(), Some(job.id));
        if !result.required.contains(&check) {
            match red.ci.feeds(attempt, &job.name) {
                Some(true) => _ = result.required.insert(check),
                Some(false) => continue,
                // Merge-group runs often skip uploading the PR planner scope artifact, yet GitHub already evicted the
                // merge group for the failed required summary in this workflow run.
                None if matches!(red.checked, super::red_ci::Checked::Group(_))
                    && attempt.scope.is_none()
                    && red.ci.required_runs.contains(&attempt.run) =>
                {
                    _ = result.required.insert(check);
                }
                None => {
                    unknown(
                        "nothing shows that a required check needs this job".to_owned(),
                        None,
                    );
                    continue;
                }
            }
        }
        let cut_off = checks.iter().any(|check| {
            check.job == job.id && INFRA_CONCLUSIONS.contains(&check.conclusion.as_str())
        });
        if job.before_checkout {
            result.findings.push(Finding {
                whose: Whose::Infrastructure,
                excerpt: excerpt(),
                ..Finding::unknown(
                    &job.name,
                    Some(attempt.run),
                    Some(job.id),
                    "an outage ended the job before it ran repository code",
                )
            });
        } else if cut_off {
            unknown(
                "the job was cut off, and nothing shows that no repository code ran".to_owned(),
                excerpt(),
            );
        } else if !job.complete {
            // What it shows is for a person only: the failures it leaves out decide as much.
            unknown(short(job), excerpt());
        } else {
            judged.push(job);
        }
    }
    let signatures: BTreeSet<_> = judged
        .iter()
        .flat_map(|job| &job.failures)
        .map(|failure| failure.signature.clone())
        .collect();
    let (change, history) = if signatures.is_empty() {
        (Err(Missing::Unfit("no failure to compare")), None)
    } else {
        let query = FailureHistoryQuery {
            run: attempt.run,
            workflow: attempt.workflow,
            base_branch: red.base_branch.to_owned(),
            pull_request: red.number,
            head_branch: red.head_branch.to_owned(),
            head: red.head.clone(),
            signatures: signatures.into_iter().collect(),
            since: Utc::now() - WINDOW,
        };
        futures::join!(
            change(
                red.repository,
                red.number,
                red.head.as_str(),
                attempt.scope.as_ref()
            ),
            async {
                host.github_failure_history(red.repository.project, repository_id, query)
                    .await
                    .ok()
            }
        )
    };
    let listed = if history.as_ref().is_some_and(|history| history.complete) {
        Compared::InFull
    } else {
        Compared::InPart
    };
    for job in judged {
        for failure in &job.failures {
            let relation = match &change {
                Ok(change) => relate(change, &job.name, failure),
                Err(missing) => Relation::Unknown(missing.why()),
            };
            let mut gaps = history.as_ref().map_or_else(
                || BTreeSet::from([HistoryGap::GitHub]),
                |history| history.gaps.clone(),
            );
            let shared = shared(
                red.repository,
                history.as_ref(),
                &failure.signature,
                &mut gaps,
            )
            .await;
            let compared = if gaps.is_empty() {
                listed
            } else {
                Compared::InPart
            };
            let (whose, note) = decide(&relation, shared.as_ref(), compared);
            let (history, base) = match shared {
                Some(shared) => (shared.what, shared.base),
                None if compared == Compared::InFull => (
                    "no unrelated run of the last 24 hours fails this way".to_owned(),
                    BTreeSet::new(),
                ),
                None => (incomplete(&gaps), BTreeSet::new()),
            };
            result.findings.push(Finding {
                check: job.name.clone(),
                job: Some(job.id),
                run: Some(attempt.run),
                signature: Some(failure.signature.clone()),
                whose,
                scope: format!("{}{note}", relation.reason()),
                history,
                excerpt: None,
                base,
            });
        }
    }
}

/// Keep the reason in the finding, without including response bodies or log text.
fn incomplete(gaps: &BTreeSet<HistoryGap>) -> String {
    let mut why = "no match, but the last 24 hours could not be read in full".to_owned();
    for gap in gaps {
        let detail = match gap {
            HistoryGap::BaseMatched => "all failures matched the base branch".to_owned(),
            HistoryGap::RunLimit => "run listing limit reached".to_owned(),
            HistoryGap::AttemptLimit(n) => format!("limit of {n} attempt reads reached"),
            HistoryGap::LogLimit(n) => format!("limit of {n} log reads reached"),
            HistoryGap::ScopeLimit(n) => format!("limit of {n} scope reads reached"),
            HistoryGap::PeerLimit(n) => {
                format!("more matches remain after {n} inconclusive pull requests")
            }
            HistoryGap::GitHub => "GitHub API read failed or returned incomplete data".to_owned(),
            HistoryGap::ShortLog => "a log did not identify every failure".to_owned(),
            HistoryGap::Cache => "the Hub could not access its failure history cache".to_owned(),
        };
        let _ = write!(why, " ({detail})");
    }
    why
}

/// Why a job whose log does not name every failure is not judged, with what the log shows.
fn short(job: &FailedJob) -> String {
    const SHOWN: usize = 5;
    let mut why = "the log names fewer failures than the job had".to_owned();
    for (index, failure) in job.failures.iter().take(SHOWN).enumerate() {
        let signature = &failure.signature;
        let _ = write!(
            why,
            "{} {} {}",
            if index == 0 { "; it shows" } else { "," },
            signature.suite,
            signature.identity
        );
    }
    why
}

/// Whether the recent runs of other work were read in full. A read that failed or was cut proves no absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compared {
    InFull,
    InPart,
}

/// The same failure in other work.
struct Match {
    what: String,
    /// The jobs of the base branch's pushes that failed this way.
    base: BTreeSet<u64>,
}

/// The one decision both facts lead to, and what to add to the scope's reason.
fn decide(
    relation: &Relation,
    shared: Option<&Match>,
    compared: Compared,
) -> (Whose, &'static str) {
    match (relation, shared) {
        (Relation::File(_), Some(_)) => (
            Whose::Uncertain,
            ", yet unrelated work fails the same way, so the evidence conflicts",
        ),
        (Relation::Reaches(_) | Relation::Unknown(_), Some(_)) => (Whose::Shared, ""),
        (Relation::Disjoint(_), _) => (Whose::Unrelated, ""),
        (Relation::File(_) | Relation::Reaches(_), None) if compared == Compared::InFull => {
            (Whose::Related, "")
        }
        (Relation::File(_) | Relation::Reaches(_) | Relation::Unknown(_), None) => {
            (Whose::Uncertain, "")
        }
    }
}

impl Relation {
    fn reason(&self) -> String {
        match self {
            Self::File(path) => {
                format!("the failure is in {path}, which this pull request changes")
            }
            Self::Reaches(what) => format!("this pull request can affect {what}"),
            Self::Disjoint(what) => format!("no changed path reaches {what}"),
            Self::Unknown(why) => (*why).to_owned(),
        }
    }
}

/// Why a pull request's change is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// GitHub did not answer in full. Another read may.
    Unread(&'static str),
    /// It cannot say what the failed run tested.
    Unfit(&'static str),
}

impl Missing {
    fn why(self) -> &'static str {
        match self {
            Self::Unread(why) | Self::Unfit(why) => why,
        }
    }
}

/// Reads the pull request's complete file list and checks the published scope against it and against the tested merge
/// commit. Any difference leaves the change without a scope, never with a smaller one.
async fn change(
    repository: &Repository,
    number: u64,
    head: &str,
    scope: Option<&CiScope>,
) -> Result<Change, Missing> {
    const UNREAD: Missing =
        Missing::Unread("GitHub did not give the pull request's complete file list");
    let files = repository
        .github
        .pull_files(number)
        .await
        .map_err(|_| UNREAD)?;
    // Read after the files, so a push meanwhile shows.
    let pull = repository.pull_any(number).await.map_err(|_| UNREAD)?;
    if pull.head.sha != head {
        return Err(Missing::Unfit(
            "the pull request has a newer head than the failed run",
        ));
    }
    if files.is_empty() || pull.changed_files != Some(files.len()) {
        return Err(UNREAD);
    }
    let paths: BTreeSet<String> = files
        .into_iter()
        .flat_map(|file| [Some(file.filename), file.previous_filename])
        .flatten()
        .collect();
    let planner = paths
        .iter()
        .any(|path| PLANNER_INPUTS.iter().any(|input| path.starts_with(input)));
    let scope = match scope {
        None => Err(Missing::Unfit(
            "the run published no scope of what the change can break",
        )),
        Some(scope) => verified(repository, number, head, &paths, scope).await,
    };
    Ok(Change {
        paths,
        scope,
        planner,
    })
}

async fn verified(
    repository: &Repository,
    number: u64,
    head: &str,
    paths: &BTreeSet<String>,
    scope: &CiScope,
) -> Result<CiScope, Missing> {
    if scope.pull_request != number || scope.head != head {
        return Err(Missing::Unfit(
            "the published scope is another pull request's",
        ));
    }
    let planned: BTreeSet<&String> = scope.paths.iter().collect();
    if !paths.iter().all(|path| planned.contains(path)) {
        return Err(Missing::Unfit("the published scope misses a changed path"));
    }
    let merge = repository
        .github
        .commit_object(&scope.merge)
        .await
        .map_err(|_| Missing::Unread("GitHub did not give the tested merge commit"))?;
    let parents: Vec<&str> = merge.parents.iter().map(|id| id.sha.as_str()).collect();
    if parents != [scope.base.as_str(), head] || merge.tree.sha != scope.tree {
        return Err(Missing::Unfit(
            "the published scope does not match the tested merge",
        ));
    }
    Ok(scope.clone())
}

fn relate(change: &Change, job: &str, failure: &JobFailure) -> Relation {
    let changed = |file: &String| {
        change.paths.iter().find(|path| {
            *path == file || (file.contains('/') && path.ends_with(&format!("/{file}")))
        })
    };
    if let Some(path) = failure.files.iter().find_map(changed) {
        return Relation::File(path.clone());
    }
    let scope = match &change.scope {
        Ok(scope) => scope,
        Err(missing) => return Relation::Unknown(missing.why()),
    };
    let suite = &failure.signature.suite;
    if scope.direct.contains(suite) {
        return Relation::Reaches(format!("{suite}, which owns or reads a changed path"));
    }
    if scope.related.contains(suite) {
        return Relation::Reaches(format!(
            "{suite}, which builds or tests against a changed package"
        ));
    }
    // The change edits the workflow that runs this job, so it can break whatever runs there, a known package too.
    if scope
        .suites
        .iter()
        .any(|entry| entry.suite.is_empty() && names(&entry.job, job))
    {
        return Relation::Reaches(format!("{job}, whose workflow it edits"));
    }
    if scope.known.contains(suite) {
        // A planner cannot vouch for the change that edits it.
        return if change.planner {
            Relation::Unknown(
                "the change edits the planner or a workflow, so its scope proves nothing unrelated",
            )
        } else if scope.complete {
            Relation::Disjoint(suite.clone())
        } else {
            Relation::Unknown("the planner could not tell what the change affects")
        };
    }
    // A job can run several suites, so its name never relates a failure to the change.
    let tests_change = scope.suites.iter().any(|entry| {
        names(&entry.job, job)
            && entry.suite == *suite
            && failure.signature.identity.starts_with(&entry.prefix)
    });
    if tests_change {
        Relation::Reaches(format!("what {suite} tests in {job}"))
    } else {
        Relation::Unknown("the scope does not say what this failure belongs to")
    }
}

/// Whether the scope's job `name` is or covers `job`.
pub(super) fn names(name: &str, job: &str) -> bool {
    name == job || ((name.ends_with(" / ") || name.ends_with(" (")) && job.starts_with(name))
}

/// The first match that independent work confirms: a push to the base branch, or another pull request that provably
/// cannot cause the failure either. Also whether every candidate was judged: one whose change could not be read, or
/// that the bound left out, may be a match.
async fn shared(
    repository: &Repository,
    history: Option<&FailureHistory>,
    signature: &FailureSignature,
    gaps: &mut BTreeSet<HistoryGap>,
) -> Option<Match> {
    let peers = || {
        history
            .into_iter()
            .flat_map(|history| &history.peers)
            .filter(|peer| peer.signature == *signature)
    };
    let seen = |peer: &FailurePeer, what: &str| {
        format!(
            "{what} failed the same way at {}: {} (attempt {})",
            peer.at.format("%F %H:%M UTC"),
            job_url(repository, peer.run, peer.job),
            peer.attempt
        )
    };
    let base = || peers().filter(|peer| peer.pull_request.is_none());
    if let Some(newest) = base().next() {
        let found = Match {
            what: seen(newest, "the base branch"),
            base: base().map(|peer| peer.job).collect(),
        };
        return Some(found);
    }
    let mut judged = 0;
    for peer in peers() {
        // Without a scope a run can prove nothing about its own change.
        let (Some(number), Some(_)) = (peer.pull_request, &peer.scope) else {
            continue;
        };
        if judged == MAX_PEERS {
            gaps.insert(HistoryGap::PeerLimit(MAX_PEERS));
            return None;
        }
        judged += 1;
        let change = match change(repository, number, &peer.head, peer.scope.as_ref()).await {
            Ok(change) => change,
            Err(Missing::Unfit(_)) => continue,
            Err(Missing::Unread(_)) => {
                gaps.insert(HistoryGap::GitHub);
                continue;
            }
        };
        if matches!(change.scope, Err(Missing::Unread(_))) {
            gaps.insert(HistoryGap::GitHub);
            continue;
        }
        let failure = JobFailure {
            signature: peer.signature.clone(),
            files: peer.files.clone(),
        };
        if matches!(
            relate(&change, &peer.job_name, &failure),
            Relation::Disjoint(_)
        ) {
            let found = Match {
                what: seen(peer, &format!("unrelated pull request #{number}")),
                base: BTreeSet::new(),
            };
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_nonempty_set_of_verified_outages_can_rerun() {
        let mut attribution = Attribution::default();
        assert_eq!(attribution.outage_jobs(), None);
        let mut outage = Finding::unknown("lint", Some(7), Some(10), "checkout failed");
        outage.whose = Whose::Infrastructure;
        attribution.findings.push(outage.clone());
        assert_eq!(attribution.outage_jobs(), Some(BTreeSet::from([10])));
        for whose in [
            Whose::Unrelated,
            Whose::Shared,
            Whose::Uncertain,
            Whose::Related,
        ] {
            attribution.findings.push(Finding {
                whose,
                ..outage.clone()
            });
            assert_eq!(attribution.outage_jobs(), None);
            attribution.findings.pop();
        }
        attribution.findings[0].job = None;
        assert_eq!(attribution.outage_jobs(), None);
    }

    #[test]
    fn excerpt_renders_only_for_unidentified_findings_and_never_affects_attribution() {
        let sig = FailureSignature {
            workflow: 7,
            job: "lint".into(),
            platform: "linux".into(),
            suite: "orbit-hub".into(),
            identity: "api::health".into(),
        };
        let identified_a = Finding {
            check: "lint".into(),
            job: Some(10),
            run: Some(42),
            signature: Some(sig),
            whose: Whose::Shared,
            scope: "this pull request can affect orbit-hub".into(),
            history: "the base branch failed the same way".into(),
            excerpt: None,
            base: BTreeSet::from([99]),
        };
        let identified_b = Finding {
            excerpt: Some("diagnostic tail should be ignored".into()),
            ..identified_a.clone()
        };
        let attr_a = Attribution {
            findings: vec![identified_a],
            ..Attribution::default()
        };
        let attr_b = Attribution {
            findings: vec![identified_b],
            ..Attribution::default()
        };
        let base_jobs = BTreeSet::from([99]);
        assert_eq!(attr_a.signatures("lint"), attr_b.signatures("lint"));
        assert_eq!(
            attr_a.fails_in("lint", &base_jobs),
            attr_b.fails_in("lint", &base_jobs)
        );
        assert_eq!(attr_a.outage_jobs(), attr_b.outage_jobs());
        assert_eq!(attr_a.outage_jobs(), None);
        // Identified findings never render a diagnostic tail even if an excerpt were attached.
        assert_eq!(attr_b.diagnostic_tails(&Whose::ALL), "");
        assert_eq!(
            attr_a.evidence_for("hardimpactdev/orbit", &Whose::ALL),
            attr_b.evidence_for("hardimpactdev/orbit", &Whose::ALL)
        );

        let mut unidentified = Finding::unknown(
            "Docs",
            Some(42),
            Some(11),
            "the log names fewer failures than the job had",
        );
        unidentified.excerpt = Some("line one\nerror: <missing> token=[REDACTED]".into());
        let attr_unidentified = Attribution {
            findings: vec![unidentified],
            ..Attribution::default()
        };
        assert_eq!(attr_unidentified.signatures("Docs"), Vec::new());
        let evidence = attr_unidentified.evidence_for("hardimpactdev/orbit", &Whose::ALL);
        assert!(
            evidence.contains("- Docs: no test or error identified\n"),
            "{evidence}"
        );
        assert!(
            !evidence.contains("line one"),
            "stable evidence must exclude excerpts:\n{evidence}"
        );
        let tails = attr_unidentified.diagnostic_tails(&Whose::ALL);
        assert!(
            tails.contains("- Docs:\n  | line one\n  | error: &lt;missing> token=[REDACTED]\n"),
            "{tails}"
        );
    }
}
