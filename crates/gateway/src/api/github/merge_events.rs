use orbit_extension::task_merge::{MergeEvent, TaskMergeQueue};
use orbit_proto::instance_check::Commit;
use serde::Deserialize;

use super::ApiResult;
use crate::{db::projects, github::Repository};

pub(super) const EVENTS: [&str; 5] = [
    "check_suite",
    "check_run",
    "status",
    "pull_request",
    "merge_group",
];

#[derive(Deserialize)]
struct Delivery {
    repository: RepositoryName,
    action: Option<String>,
    check_suite: Option<Check>,
    check_run: Option<Check>,
    sha: Option<Commit>,
    state: Option<String>,
    #[serde(default)]
    branches: Vec<BranchName>,
    pull_request: Option<Pull>,
    merge_group: Option<MergeGroup>,
}

#[derive(Deserialize)]
struct RepositoryName {
    full_name: String,
}

#[derive(Deserialize)]
struct Check {
    head_sha: Commit,
    head_branch: Option<String>,
    conclusion: Option<String>,
    #[serde(default)]
    pull_requests: Vec<PullNumber>,
}

#[derive(Deserialize)]
struct PullNumber {
    number: u64,
}

#[derive(Deserialize)]
struct BranchName {
    name: String,
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    head: Head,
    #[serde(default)]
    merged: bool,
}

#[derive(Deserialize)]
struct Head {
    sha: Commit,
}

#[derive(Deserialize)]
struct MergeGroup {
    head_ref: String,
    base_ref: String,
}

impl MergeGroup {
    fn pull_number(&self) -> Option<u64> {
        // The group head is synthetic. Use the queue ref to find its PR, then read the live PR head.
        let base = self.base_ref.strip_prefix("refs/heads/")?;
        let queue_ref = self
            .head_ref
            .strip_prefix("refs/heads/gh-readonly-queue/")?;
        let (branch, entry) = queue_ref.rsplit_once("/pr-")?;
        let (number, _) = entry.split_once('-')?;
        (branch == base).then_some(())?;
        number.parse().ok()
    }
}

fn signal(kind: &str, delivery: Delivery) -> Option<MergeEvent> {
    match (kind, delivery.action.as_deref()) {
        ("check_suite" | "check_run", Some("completed")) => {
            let check = if kind == "check_suite" {
                delivery.check_suite?
            } else {
                delivery.check_run?
            };
            if !matches!(
                check.conclusion.as_deref(),
                Some("success" | "neutral" | "skipped")
            ) {
                return None;
            }
            Some(MergeEvent::Checks {
                head: check.head_sha,
                pulls: check
                    .pull_requests
                    .into_iter()
                    .map(|pr| pr.number)
                    .collect(),
                branches: check.head_branch.into_iter().collect(),
            })
        }
        ("status", _) if delivery.state.as_deref() == Some("success") => Some(MergeEvent::Checks {
            head: delivery.sha?,
            pulls: Vec::new(),
            branches: delivery
                .branches
                .into_iter()
                .map(|branch| branch.name)
                .collect(),
        }),
        ("pull_request", Some("opened" | "reopened" | "ready_for_review" | "synchronize")) => {
            let pull = delivery.pull_request?;
            Some(MergeEvent::PullRequest {
                number: pull.number,
                head: pull.head.sha,
            })
        }
        ("pull_request", Some("closed")) => {
            let pull = delivery.pull_request?;
            pull.merged.then_some(MergeEvent::Merged {
                number: pull.number,
                head: pull.head.sha,
            })
        }
        ("merge_group", Some("checks_requested")) => Some(MergeEvent::MergeGroup {
            number: delivery.merge_group?.pull_number()?,
        }),
        _ => None,
    }
}

pub(super) async fn handle(kind: &str, body: &[u8]) -> ApiResult<usize> {
    if !EVENTS.contains(&kind) {
        return Ok(0);
    }
    let Ok(delivery) = serde_json::from_slice::<Delivery>(body) else {
        return Ok(0);
    };
    let Ok(repository) = Repository::parse(&delivery.repository.full_name) else {
        return Ok(0);
    };
    let Some(event) = signal(kind, delivery) else {
        return Ok(0);
    };
    let identity = format!("github.com/{}/{}", repository.owner, repository.name);
    let projects = projects::github_app_projects(&identity).await?;
    if projects.is_empty() {
        return Ok(0);
    }
    let queue = laravel::resolve::<dyn TaskMergeQueue>().await?;
    let mut started = 0;
    for project in projects {
        started += queue.github_event(project, event.clone()).await?;
    }
    Ok(started)
}
