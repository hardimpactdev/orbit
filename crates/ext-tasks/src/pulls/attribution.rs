//! Whose failure red CI is, before anyone is woken for it. Each failure is compared with what the pull request's whole
//! diff can break and with the same failure in other work of the last 24 hours. The rules are fixed code: a missing or
//! contradicting fact leaves the failure to a person, and nothing here keeps a history.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::{TimeDelta, Utc};
use orbit_extension::{
    Host,
    ci::{
        CiScope, FailedAttempt, FailedCheckRun, FailureHistory, FailureHistoryQuery, FailurePeer,
        FailureSignature, JobFailure,
    },
};

use super::{
    Repository,
    red_ci::{Failing, RedCi},
};

/// How long the same failure in other work counts.
const WINDOW: TimeDelta = TimeDelta::hours(24);
/// A change here can change the planner that wrote the scope (`tools/ci-plan/surfaces.py`, `PLANNER_INPUTS`).
const PLANNER_INPUTS: [&str; 3] = [".github/", "tools/ci-plan/", "monorepo/"];
/// The most other pull requests checked for one failure.
const MAX_PEERS: usize = 3;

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
    /// Whether other work fails the same way.
    pub shared: bool,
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
            shared: false,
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
    pub findings: Vec<Finding>,
}

impl Attribution {
    pub(super) fn any(&self, whose: Whose) -> bool {
        self.findings.iter().any(|finding| finding.whose == whose)
    }

    /// The checks whose every failure is related, so their log shows nothing else.
    pub(super) fn only_related(&self, check: &Failing<'_>) -> bool {
        let mut findings = self
            .findings
            .iter()
            .filter(|finding| finding.job == check.job && finding.check == check.name)
            .peekable();
        findings.peek().is_some() && findings.all(|finding| finding.whose == Whose::Related)
    }

    /// The failures as evidence for a person: what failed, its job, and why it is whose. The logs were redacted before
    /// anything was read from them.
    pub(super) fn evidence(&self, repository: &Repository, whose: &[Whose]) -> String {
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
                let _ = writeln!(text, "  Job: {}{attempt}", job_url(repository, run, job));
            }
            let _ = writeln!(text, "  Change: {}", finding.scope);
            let _ = writeln!(text, "  Other work: {}", finding.history);
        }
        text
    }
}

fn job_url(repository: &Repository, run: u64, job: u64) -> String {
    format!(
        "https://github.com/{}/actions/runs/{run}/job/{job}",
        repository.name
    )
}

/// What the pull request changes, as GitHub lists it now, and the scope that covers it.
struct Change {
    paths: BTreeSet<String>,
    scope: Result<CiScope, &'static str>,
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

/// Reads the jobs behind `failing`, concrete checks of the required workflow, and says whose each failure is.
pub(super) async fn attribute(
    host: &dyn Host,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
) -> Attribution {
    let mut result = Attribution::default();
    let mut runs = BTreeMap::<u64, Vec<FailedCheckRun>>::new();
    for check in failing {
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
                red.head.clone(),
                run,
                checks.clone(),
            )
            .await;
        match attempt {
            Ok(attempt) if attempt.run == run => {
                compare(host, red, repository_id, &attempt, &mut result.findings).await;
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
    findings: &mut Vec<Finding>,
) {
    let signatures: BTreeSet<_> = attempt
        .jobs
        .iter()
        .filter(|job| !job.before_checkout)
        .flat_map(|job| &job.failures)
        .map(|failure| failure.signature.clone())
        .collect();
    let (change, history) = if signatures.is_empty() {
        (Err("no failure to compare"), None)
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
    for job in &attempt.jobs {
        if job.before_checkout {
            findings.push(Finding {
                check: job.name.clone(),
                job: Some(job.id),
                run: Some(attempt.run),
                signature: None,
                whose: Whose::Infrastructure,
                scope: "the job ended before it ran repository code".to_owned(),
                history: "not compared".to_owned(),
                shared: false,
            });
            continue;
        }
        for failure in &job.failures {
            let relation = match &change {
                Ok(change) => relate(change, &job.name, failure),
                Err(missing) => Relation::Unknown(missing),
            };
            let shared = shared(red.repository, history.as_ref(), &failure.signature).await;
            let complete = history.as_ref().is_some_and(|history| history.complete);
            let (whose, note) = decide(&relation, shared.is_some(), complete);
            findings.push(Finding {
                check: job.name.clone(),
                job: Some(job.id),
                run: Some(attempt.run),
                signature: Some(failure.signature.clone()),
                whose,
                scope: format!("{}{note}", relation.reason()),
                shared: shared.is_some(),
                history: shared.unwrap_or_else(|| {
                    if complete {
                        "no unrelated run of the last 24 hours fails this way".to_owned()
                    } else {
                        "no match, but the last 24 hours could not be read in full".to_owned()
                    }
                }),
            });
        }
        if !job.complete {
            findings.push(Finding::unknown(
                &job.name,
                Some(attempt.run),
                Some(job.id),
                "the log names fewer failures than the job had",
            ));
        }
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "each is one recorded fact of the comparison"
)]
/// The one decision both facts lead to, and what to add to the scope's reason.
fn decide(relation: &Relation, shared: bool, complete: bool) -> (Whose, &'static str) {
    match (relation, shared) {
        (Relation::File(_), true) => (
            Whose::Uncertain,
            ", yet unrelated work fails the same way, so the evidence conflicts",
        ),
        (Relation::File(_), false) => (Whose::Related, ""),
        (Relation::Reaches(_) | Relation::Unknown(_), true) => (Whose::Shared, ""),
        (Relation::Reaches(_), false) if complete => (Whose::Related, ""),
        (Relation::Disjoint(_), _) => (Whose::Unrelated, ""),
        (Relation::Reaches(_) | Relation::Unknown(_), false) => (Whose::Uncertain, ""),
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

/// Reads the pull request's complete file list and checks the published scope against it and against the tested merge
/// commit. Any difference leaves the change without a scope, never with a smaller one.
async fn change(
    repository: &Repository,
    number: u64,
    head: &str,
    scope: Option<&CiScope>,
) -> Result<Change, &'static str> {
    const UNREAD: &str = "GitHub did not give the pull request's complete file list";
    let files = repository
        .github
        .pull_files(number)
        .await
        .map_err(|_| UNREAD)?;
    // Read after the files, so a push meanwhile shows.
    let pull = repository.pull_any(number).await.map_err(|_| UNREAD)?;
    if pull.head.sha != head {
        return Err("the pull request has a newer head than the failed run");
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
        None => Err("the run published no scope of what the change can break"),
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
) -> Result<CiScope, &'static str> {
    if scope.pull_request != number || scope.head != head {
        return Err("the published scope is another pull request's");
    }
    let planned: BTreeSet<&String> = scope.paths.iter().collect();
    if !paths.iter().all(|path| planned.contains(path)) {
        return Err("the published scope misses a changed path");
    }
    let merge = repository
        .github
        .commit_object(&scope.merge)
        .await
        .map_err(|_| "GitHub did not give the tested merge commit")?;
    let parents: Vec<&str> = merge.parents.iter().map(|id| id.sha.as_str()).collect();
    if parents != [scope.base.as_str(), head] || merge.tree.sha != scope.tree {
        return Err("the published scope does not match the tested merge");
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
        Err(missing) => return Relation::Unknown(missing),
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
    let checks_change = scope
        .jobs
        .iter()
        .any(|name| name == job || (name.ends_with(" / ") && job.starts_with(name.as_str())));
    if checks_change {
        Relation::Reaches(format!("{job}, which checks a changed path"))
    } else {
        Relation::Unknown("the scope does not say what this job's failure belongs to")
    }
}

/// The first match that independent work confirms: a push to the base branch, or another pull request that provably
/// cannot cause the failure either.
async fn shared(
    repository: &Repository,
    history: Option<&FailureHistory>,
    signature: &FailureSignature,
) -> Option<String> {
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
    if let Some(peer) = peers().find(|peer| peer.pull_request.is_none()) {
        return Some(seen(peer, "the base branch"));
    }
    for peer in peers().take(MAX_PEERS) {
        let Some(number) = peer.pull_request else {
            continue;
        };
        let Ok(change) = change(repository, number, &peer.head, peer.scope.as_ref()).await else {
            continue;
        };
        let failure = JobFailure {
            signature: peer.signature.clone(),
            files: peer.files.clone(),
        };
        if matches!(
            relate(&change, &peer.job_name, &failure),
            Relation::Disjoint(_)
        ) {
            return Some(seen(peer, &format!("unrelated pull request #{number}")));
        }
    }
    None
}
