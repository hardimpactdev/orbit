use chrono::{DateTime, Utc};
use orbit_extension::{
    task_merge::{FeedbackSource, GitHubFeedback, MergeEvent, TaskMergeQueue},
    task_pull_requests::TaskPullRequests,
};
use orbit_proto::instance_check::Commit;
use serde::Deserialize;

use super::ApiResult;
use crate::{db::projects, github::Repository};

pub(super) const EVENTS: [&str; 8] = [
    "check_suite",
    "check_run",
    "status",
    "pull_request",
    "merge_group",
    "pull_request_review",
    "pull_request_review_comment",
    "issue_comment",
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
    review: Option<FeedbackRecord>,
    comment: Option<FeedbackRecord>,
    issue: Option<Issue>,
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
    merged_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    pull_request: Option<PullLink>,
}

#[derive(Deserialize)]
struct PullLink {}

#[derive(Deserialize)]
struct FeedbackUser {
    id: u64,
}

#[derive(Deserialize)]
struct FeedbackRecord {
    id: u64,
    user: FeedbackUser,
    html_url: String,
    body: Option<String>,
    state: Option<String>,
    commit_id: Option<Commit>,
    path: Option<String>,
    line: Option<u64>,
}

impl FeedbackRecord {
    fn into_event(
        self,
        number: u64,
        source: FeedbackSource,
        repository: String,
    ) -> Option<MergeEvent> {
        if number == 0 || self.id == 0 || self.user.id == 0 {
            return None;
        }
        let body = self.body.as_deref()?.trim();
        let body = match source {
            FeedbackSource::Review(_) => {
                if self.state.as_deref() != Some("changes_requested") || self.commit_id.is_none() {
                    return None;
                }
                body
            }
            // Conversation and diff comments need an explicit request to start work.
            _ => {
                let (command, request) = body.split_once(char::is_whitespace)?;
                if command != "/fix" {
                    return None;
                }
                request.trim()
            }
        };
        if body.is_empty() {
            return None;
        }
        Some(MergeEvent::Feedback {
            number,
            feedback: GitHubFeedback {
                repository,
                source,
                reviewer: self.user.id,
                url: self.html_url,
                body: body.to_owned(),
                location: self.path.map(|path| (path, self.line)),
                commit: self.commit_id,
            },
        })
    }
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
                merged_at: pull.merged_at,
            })
        }
        ("merge_group", Some("checks_requested")) => Some(MergeEvent::MergeGroup {
            number: delivery.merge_group?.pull_number()?,
        }),
        ("pull_request_review", Some("submitted")) => {
            let review = delivery.review?;
            let source = FeedbackSource::Review(review.id);
            review.into_event(
                delivery.pull_request?.number,
                source,
                delivery.repository.full_name,
            )
        }
        ("pull_request_review_comment", Some("created")) => {
            let comment = delivery.comment?;
            let source = FeedbackSource::ReviewComment(comment.id);
            comment.into_event(
                delivery.pull_request?.number,
                source,
                delivery.repository.full_name,
            )
        }
        ("issue_comment", Some("created")) => {
            let issue = delivery.issue?;
            issue.pull_request?;
            let comment = delivery.comment?;
            let source = FeedbackSource::ConversationComment(comment.id);
            comment.into_event(issue.number, source, delivery.repository.full_name)
        }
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
    // Tasks ends the task whose pull request merged, with or without Factory (`task/publish-and-merge`). Its failure
    // does not stop the Factory's handling of the same delivery; the delivery still answers with it afterwards.
    let mut tasks_failed = None;
    if let MergeEvent::Merged {
        number, merged_at, ..
    } = &event
        && let Ok(tasks) = laravel::resolve::<dyn TaskPullRequests>().await
    {
        let base = serde_json::from_slice::<MergedBase>(body)
            .ok()
            .map(|delivery| delivery.pull_request.base.name);
        for &project in &projects {
            if let Err(error) = tasks
                .merged(
                    project,
                    *number,
                    base.clone(),
                    merged_at.unwrap_or_else(Utc::now),
                )
                .await
            {
                tracing::warn!(
                    project,
                    code = error.code,
                    "Tasks could not record the merge"
                );
                tasks_failed.get_or_insert(error);
            }
        }
    }
    let queue = laravel::resolve::<dyn TaskMergeQueue>().await?;
    let mut started = 0;
    for project in projects {
        started += queue.github_event(project, event.clone()).await?;
    }
    match tasks_failed {
        Some(error) => Err(error.into()),
        None => Ok(started),
    }
}

/// The base branch of a merged pull request's delivery.
#[derive(Deserialize)]
struct MergedBase {
    pull_request: MergedBaseRef,
}

#[derive(Deserialize)]
struct MergedBaseRef {
    base: BaseRef,
}

#[derive(Deserialize)]
struct BaseRef {
    #[serde(rename = "ref")]
    name: String,
}
