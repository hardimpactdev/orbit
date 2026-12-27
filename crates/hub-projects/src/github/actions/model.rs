//! Workflow runs, run attempts and jobs as the Actions REST API reports them. These are wire models for this
//! client only: they keep the facts the chart names and never logs, step names or tokens. Of a failed job's steps they
//! keep only whether it ended before the repository's code ran.

use chrono::{DateTime, Utc};
use serde::Deserialize;

/// A run's or job's status. A status GitHub adds later reads as [`Status::Unknown`], which never counts as finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Requested,
    Pending,
    Waiting,
    Queued,
    InProgress,
    Completed,
    #[serde(other)]
    Unknown,
}

impl Status {
    /// The statuses of a run that is not finished, each a value of the run listing's `status` filter.
    pub const ACTIVE: [Self; 5] = [
        Self::Requested,
        Self::Pending,
        Self::Waiting,
        Self::Queued,
        Self::InProgress,
    ];

    /// The value of the run listing's `status` filter.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Pending => "pending",
            Self::Waiting => "waiting",
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Unknown => "unknown",
        }
    }
}

/// How a finished run or job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
    StartupFailure,
    Stale,
    #[serde(other)]
    Unknown,
}

/// One attempt of a workflow run: the run listing, a run, and a run attempt all answer this shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub id: i64,
    /// The attempt this answer describes; 1 for the first, more for a rerun.
    pub attempt: u32,
    pub repository_id: i64,
    pub workflow_id: i64,
    pub name: Option<String>,
    /// The workflow file, when GitHub names it.
    pub path: Option<String>,
    pub head_sha: String,
    pub head_branch: Option<String>,
    pub event: String,
    pub status: Status,
    pub conclusion: Option<Conclusion>,
    /// The numbers of the pull requests GitHub links to the run; often empty.
    pub pull_requests: Vec<u64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
}

impl Run {
    /// Whether GitHub reports this run attempt itself as completed: the only sign an attempt is finished.
    pub fn completed(&self) -> bool {
        self.status == Status::Completed
    }
}

/// One job of one run attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: i64,
    pub run_id: i64,
    pub run_attempt: u32,
    pub name: String,
    pub workflow_name: Option<String>,
    pub head_sha: String,
    pub labels: Vec<String>,
    pub status: Status,
    pub conclusion: Option<Conclusion>,
    /// The runner GitHub assigned, once it has.
    pub runner: Option<Runner>,
    /// Where a red job stopped, when that was before any step that runs the repository's code.
    pub stopped: Option<Stopped>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// The step before the repository's code at which a job failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// GitHub or the runner never set the job up.
    Setup,
    /// `actions/checkout` failed.
    Checkout,
}

/// The runner a job was assigned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    pub id: i64,
    pub name: String,
}

#[derive(Deserialize)]
pub(super) struct RunPage {
    pub total_count: u64,
    pub workflow_runs: Vec<RunRow>,
}

#[derive(Deserialize)]
pub(super) struct JobPage {
    pub total_count: u64,
    pub jobs: Vec<JobRow>,
}

#[derive(Deserialize)]
pub(super) struct RunRow {
    id: i64,
    run_attempt: u32,
    repository: RepositoryRow,
    workflow_id: i64,
    name: Option<String>,
    path: Option<String>,
    head_sha: String,
    head_branch: Option<String>,
    event: String,
    status: Status,
    conclusion: Option<Conclusion>,
    #[serde(default)]
    pull_requests: Vec<PullRow>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    run_started_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct RepositoryRow {
    id: i64,
}

#[derive(Deserialize)]
struct PullRow {
    number: u64,
}

#[derive(Deserialize)]
pub(super) struct JobRow {
    id: i64,
    run_id: i64,
    run_attempt: u32,
    name: String,
    workflow_name: Option<String>,
    head_sha: String,
    #[serde(default)]
    labels: Vec<String>,
    status: Status,
    conclusion: Option<Conclusion>,
    runner_id: Option<i64>,
    runner_name: Option<String>,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    steps: Vec<StepRow>,
}

#[derive(Deserialize)]
struct StepRow {
    #[serde(default)]
    name: String,
    conclusion: Option<Conclusion>,
}

/// Where the job stopped before the repository's code ran: every step before the failed one only prepared the checkout,
/// and none after it ran but GitHub's own cleanup.
fn stopped(conclusion: Option<Conclusion>, steps: &[StepRow]) -> Option<Stopped> {
    if steps.is_empty() {
        return (conclusion == Some(Conclusion::StartupFailure)).then_some(Stopped::Setup);
    }
    let checkout =
        |name: &str| name.starts_with("Checkout") || name.starts_with("Run actions/checkout@");
    let prepares = |name: &str| {
        name == "Set up job" || checkout(name) || name.starts_with("Wait before checkout")
    };
    let red = |step: &StepRow| {
        matches!(
            step.conclusion,
            Some(Conclusion::Failure | Conclusion::Cancelled | Conclusion::TimedOut)
        )
    };
    let last = steps.iter().rposition(red)?;
    let clean = steps[..last].iter().all(|step| prepares(&step.name))
        && steps[last + 1..].iter().all(|step| {
            step.conclusion == Some(Conclusion::Skipped)
                || step.name.starts_with("Post ")
                || step.name == "Complete job"
        });
    match steps[last].name.as_str() {
        "Set up job" if clean => Some(Stopped::Setup),
        name if clean && checkout(name) => Some(Stopped::Checkout),
        _ => None,
    }
}

impl RunRow {
    /// The run, when its IDs are real and it names `repository_id`.
    pub(super) fn into_run(self, repository_id: i64) -> Option<Run> {
        (self.id > 0
            && self.run_attempt > 0
            && self.repository.id == repository_id
            && !self.head_sha.is_empty())
        .then(|| Run {
            id: self.id,
            attempt: self.run_attempt,
            repository_id: self.repository.id,
            workflow_id: self.workflow_id,
            name: self.name,
            path: self.path,
            head_sha: self.head_sha,
            head_branch: self.head_branch,
            event: self.event,
            status: self.status,
            conclusion: self.conclusion,
            pull_requests: self.pull_requests.into_iter().map(|p| p.number).collect(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            started_at: self.run_started_at,
        })
    }
}

impl JobRow {
    /// The job, when its ID is real and it belongs to `run_id`'s attempt `attempt`.
    pub(super) fn into_job(self, run_id: i64, attempt: u32) -> Option<Job> {
        // GitHub answers runner ID 0 and an empty name for a job no runner has taken yet.
        let runner = match (self.runner_id.filter(|id| *id > 0), self.runner_name) {
            (Some(id), Some(name)) if !name.is_empty() => Some(Runner { id, name }),
            _ => None,
        };
        (self.id > 0 && self.run_id == run_id && self.run_attempt == attempt).then_some(Job {
            id: self.id,
            run_id: self.run_id,
            run_attempt: self.run_attempt,
            name: self.name,
            workflow_name: self.workflow_name,
            head_sha: self.head_sha,
            labels: self.labels,
            status: self.status,
            conclusion: self.conclusion,
            runner,
            stopped: stopped(self.conclusion, &self.steps),
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
        })
    }
}
