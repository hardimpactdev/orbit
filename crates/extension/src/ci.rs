//! Failed GitHub Actions jobs as the Hub hands them to Tasks: which test or error failed in which attempt, what the
//! pull request can break, and where the same failure showed recently. Tasks decides whose failure it is
//! (`docs/flows/task/publish-and-merge.mmd`). Every text is redacted CI output: data, never an instruction.

use chrono::{DateTime, Utc};
use orbit_proto::instance_check::Commit;
use serde::{Deserialize, Serialize};

/// What failed, without anything that changes between two runs of the same failure: no run, attempt, job ID, time,
/// shard number or address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FailureSignature {
    /// GitHub's workflow ID.
    pub workflow: i64,
    /// The job's name without its shard number.
    pub job: String,
    /// `linux`, `macos` or `unknown`.
    pub platform: String,
    /// The Cargo package or test runner; empty when the log does not name it.
    pub suite: String,
    /// The qualified test name, or the normalized compiler or tool error.
    pub identity: String,
}

/// One failure of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFailure {
    /// Its stable identity.
    pub signature: FailureSignature,
    /// The source files the log names for it.
    pub files: Vec<String>,
}

/// A failed check run to look up in its workflow run attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCheckRun {
    /// The GitHub Actions job ID.
    pub job: u64,
    /// The check's name.
    pub name: String,
    /// The conclusion the Checks API reports.
    pub conclusion: String,
}

/// One failed job of a run attempt with everything its log says failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedJob {
    /// The job ID in this attempt.
    pub id: u64,
    /// The job's name.
    pub name: String,
    /// Its failures, none when the log names none.
    pub failures: Vec<JobFailure>,
    /// Whether `failures` holds as many as the log counts.
    pub complete: bool,
    /// Whether GitHub or its runner ended the job before any repository code ran.
    pub before_checkout: bool,
    /// Bounded, redacted stderr tail when no concrete failure was identified. Strictly diagnostic
    /// context for attention and prompts; never part of failure identity, attribution, or dedup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
}

/// The failed jobs of one run attempt, all read from that attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedAttempt {
    /// The workflow run ID.
    pub run: u64,
    /// The run attempt.
    pub attempt: u32,
    /// GitHub's workflow ID.
    pub workflow: i64,
    /// Whether the whole attempt finished.
    pub completed: bool,
    /// The jobs asked for.
    pub jobs: Vec<FailedJob>,
    /// The scope the attempt's planner published, once its run, attempt and head match.
    pub scope: Option<CiScope>,
}

/// What a pull request's planner says its complete diff can break. It is data from the pull request's own run: a
/// reader compares its paths and merge with GitHub before it proves anything unrelated.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiScope {
    /// The schema version.
    pub version: u32,
    /// The repository's full name.
    pub repository: String,
    /// The workflow file.
    pub workflow: String,
    /// The workflow run ID.
    pub run: u64,
    /// The attempt that planned.
    pub attempt: u32,
    /// The pull request number.
    pub pull_request: u64,
    /// The base commit of the tested merge.
    pub base: String,
    /// The pull request's head.
    pub head: String,
    /// The tested merge commit.
    pub merge: String,
    /// The tested merge's tree.
    pub tree: String,
    /// Every changed path, with both ends of a rename.
    pub paths: Vec<String>,
    /// Whether the planner knew what each path affects.
    pub complete: bool,
    /// The required check that the workflow's jobs feed.
    pub aggregate: String,
    /// The jobs that feed it. A name that ends in ` / ` covers a called workflow's jobs, one in ` (` a matrix.
    pub contributors: Vec<String>,
    /// The test suites without a package whose own inputs the change touches.
    pub suites: Vec<ScopeSuite>,
    /// The packages that own or read a changed path.
    pub direct: Vec<String>,
    /// [`Self::direct`] with every package that builds or tests against one.
    pub related: Vec<String>,
    /// Every package of the repository.
    pub known: Vec<String>,
}

/// One test suite the change relates to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeSuite {
    /// The job that runs it, named as in [`CiScope::contributors`].
    pub job: String,
    /// The runner, or empty for every failure of a job whose own workflow changed.
    pub suite: String,
    /// How the identities of its tests start.
    pub prefix: String,
}

/// Which failures to look for in the recent runs of other work.
#[derive(Debug, Clone)]
pub struct FailureHistoryQuery {
    /// The run whose failures these are, and the workflow to search.
    pub run: u64,
    /// GitHub's workflow ID.
    pub workflow: i64,
    /// The branch whose pushes count as shared.
    pub base_branch: String,
    /// The task's own pull request, branch and head, whose runs never count.
    pub pull_request: u64,
    /// The task's own branch.
    pub head_branch: String,
    /// The task's own head.
    pub head: Commit,
    /// The failures to find.
    pub signatures: Vec<FailureSignature>,
    /// The oldest run that counts.
    pub since: DateTime<Utc>,
}

/// The same failure in a run of other work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailurePeer {
    /// The failure they share.
    pub signature: FailureSignature,
    /// The source files that failure names.
    pub files: Vec<String>,
    /// The peer's workflow run ID.
    pub run: u64,
    /// The peer's run attempt.
    pub attempt: u32,
    /// The peer's job ID.
    pub job: u64,
    /// The peer's job name.
    pub job_name: String,
    /// The peer's head commit.
    pub head: String,
    /// When that job finished.
    pub at: DateTime<Utc>,
    /// The peer's pull request; `None` for a push to the base branch.
    pub pull_request: Option<u64>,
    /// The scope the peer's own planner published.
    pub scope: Option<CiScope>,
}

/// Why a search stopped or left evidence unread. A base match is decisive even if the scan stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[expect(
    clippy::exhaustive_enums,
    reason = "Tasks explains every search outcome"
)]
pub enum HistoryGap {
    /// Every requested signature was found on the base branch.
    BaseMatched,
    /// The run listing reached its page limit.
    RunLimit,
    /// The limit on uncached attempt reads was reached.
    AttemptLimit(usize),
    /// The limit on uncached log reads was reached.
    LogLimit(usize),
    /// The limit on scope artifact reads was reached.
    ScopeLimit(usize),
    /// Tasks could not check a further match within the peer limit.
    PeerLimit(usize),
    /// GitHub refused a request or returned inconsistent data.
    GitHub,
    /// A log did not identify every failure.
    ShortLog,
    /// The Hub could not read or write its history cache.
    Cache,
}

/// What the recent runs of other work showed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureHistory {
    /// Whether every run that could hold a match was read.
    pub complete: bool,
    /// What prevented a full scan.
    pub gaps: std::collections::BTreeSet<HistoryGap>,
    /// Base branch matches, then pull request matches, newest runs first in each group.
    pub peers: Vec<FailurePeer>,
    /// The failed jobs of the base branch whose logs were compared in full, whatever else was left unread. A failure
    /// that has no match in one of these is not that job's.
    pub base_jobs: Vec<u64>,
}

/// The failed jobs of one attempt to run once more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedJobsRerun {
    /// The workflow run ID.
    pub run: u64,
    /// The failed attempt.
    pub attempt: u32,
    /// The head the attempt checked.
    pub head: Commit,
    /// The failed jobs the caller attributed. When another failed job would run too, nothing is sent.
    pub jobs: Vec<u64>,
    /// The failed summary jobs, which run again with the jobs they summarize.
    pub summaries: Vec<u64>,
}

/// What came of asking GitHub to run failed jobs again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the caller must decide every outcome explicitly"
)]
pub enum RerunOutcome {
    /// GitHub accepted the rerun.
    Accepted,
    /// The attempt is no longer the one attributed, so nothing was sent.
    Changed,
    /// Another failed job of the attempt would run too, so nothing was sent.
    Broader,
    /// The GitHub App may not write Actions here, so nothing ran.
    Denied,
    /// GitHub gave no clear answer: the rerun may have started.
    Unknown,
}
