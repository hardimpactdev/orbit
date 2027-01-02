use chrono::{DateTime, Utc};
use orbit_extension::{
    task_merge::{FailedCheck, FeedbackSource, GitHubFeedback, MergeEvent, TaskMergeQueue},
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

/// Events read only for a conflict on a task pull request. `push` is in the App's events already, for deployments.
const CONFLICT_EVENTS: [&str; 1] = ["push"];

#[derive(Deserialize)]
struct Delivery {
    repository: RepositoryName,
    action: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    before: Option<String>,
    after: Option<String>,
    #[serde(default)]
    deleted: bool,
    changes: Option<Changes>,
    check_suite: Option<Check>,
    check_run: Option<Check>,
    sha: Option<Commit>,
    state: Option<String>,
    /// A commit status's context.
    context: Option<String>,
    target_url: Option<String>,
    /// Why GitHub dequeued a pull request or destroyed a merge group.
    reason: Option<String>,
    #[serde(default)]
    branches: Vec<BranchName>,
    pull_request: Option<Pull>,
    merge_group: Option<MergeGroup>,
    review: Option<FeedbackRecord>,
    comment: Option<FeedbackRecord>,
    issue: Option<Issue>,
    /// Who acted; a synthetic delivery may name no one.
    sender: Option<Sender>,
}

#[derive(Deserialize)]
struct Sender {
    /// `User`, `Bot` or `Organization`.
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Changes {
    base: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct RepositoryName {
    full_name: String,
    default_branch: Option<String>,
    /// A number in a `push` delivery, and a date in any other.
    #[serde(default)]
    pushed_at: serde_json::Value,
}

#[derive(Deserialize)]
struct Check {
    head_sha: Commit,
    head_branch: Option<String>,
    conclusion: Option<String>,
    #[serde(default)]
    pull_requests: Vec<PullNumber>,
    /// A check run's ID; a check suite's is not kept.
    #[serde(default)]
    id: Option<u64>,
    /// A check run's name.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
}

/// The workflow run ID in a GitHub Actions URL such as `.../actions/runs/{run_id}/job/{job_id}`.
fn workflow_run(url: &str) -> Option<u64> {
    let (_, rest) = url.split_once("/actions/runs/")?;
    rest.split(['/', '?', '#'])
        .next()?
        .parse()
        .ok()
        .filter(|id| *id != 0)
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
    /// The commit GitHub's merge created on the base branch; GitHub also fills it with a test merge while open.
    #[serde(default)]
    merge_commit_sha: Option<String>,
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
                eviction: None,
            },
        })
    }
}

#[derive(Deserialize)]
struct Head {
    sha: Commit,
}

#[derive(Deserialize)]
struct MergeGroupCommit {
    #[serde(default)]
    timestamp: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct MergeGroup {
    head_ref: String,
    base_ref: String,
    /// The synthetic merge group commit.
    #[serde(default)]
    head_sha: Option<Commit>,
    /// Metadata of the synthetic merge group commit, carrying GitHub's creation timestamp.
    #[serde(default)]
    head_commit: Option<MergeGroupCommit>,
}

impl MergeGroup {
    fn pull_number(&self) -> Option<u64> {
        queued_pull(&self.head_ref, &self.base_ref)
    }
}

/// The pull request of the merge group at `head_ref`. The group head is synthetic: use the queue ref to find its PR, then
/// read the live PR head.
pub(super) fn queued_pull(head_ref: &str, base_ref: &str) -> Option<u64> {
    let base = base_ref.strip_prefix("refs/heads/")?;
    let queue_ref = head_ref.strip_prefix("refs/heads/gh-readonly-queue/")?;
    let (branch, entry) = queue_ref.rsplit_once("/pr-")?;
    let (number, _) = entry.split_once('-')?;
    (branch == base).then_some(())?;
    number.parse().ok()
}

/// The pull request a person, not a bot, changed by hand on GitHub: converted to a draft, marked ready for review,
/// added to the merge queue, reopened, or removed from the queue (`MANUAL`). Orbit acts through its App, a bot, so its
/// own changes never count; a delivery that names no sender counts as none.
fn touch(kind: &str, delivery: &Delivery) -> Option<u64> {
    let person = delivery
        .sender
        .as_ref()
        .and_then(|sender| sender.kind.as_deref())
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("Bot"));
    let touched = match delivery.action.as_deref() {
        Some("converted_to_draft" | "ready_for_review" | "enqueued" | "reopened") => true,
        Some("dequeued") => delivery.reason.as_deref() == Some("MANUAL"),
        _ => false,
    };
    (kind == "pull_request" && person && touched)
        .then(|| delivery.pull_request.as_ref().map(|pull| pull.number))
        .flatten()
}

/// The pull request a `pull_request` `closed` delivery closed without merging.
fn closed_unmerged(kind: &str, delivery: &Delivery) -> Option<u64> {
    let pull = delivery.pull_request.as_ref()?;
    (kind == "pull_request" && delivery.action.as_deref() == Some("closed") && !pull.merged)
        .then_some(pull.number)
}

fn signal(kind: &str, delivery: Delivery) -> Option<MergeEvent> {
    match (kind, delivery.action.as_deref()) {
        ("check_suite" | "check_run", Some("completed")) => {
            let check = if kind == "check_suite" {
                delivery.check_suite?
            } else {
                delivery.check_run?
            };
            // A red check is a reason to read the pull request for a conflict and red CI, never for the queue.
            let green = matches!(
                check.conclusion.as_deref(),
                Some("success" | "neutral" | "skipped")
            );
            // A CI run completes dozens of jobs per push. Their suite's `check_suite` delivery, once per suite, reads
            // a green head; a green job alone would read every pull request at that head again for nothing.
            if kind == "check_run" && green {
                return None;
            }
            // A red check run is named, so its first failure is kept even if a rerun turns it green before the read.
            let failed = (kind == "check_run"
                && matches!(
                    check.conclusion.as_deref(),
                    Some(
                        "failure"
                            | "timed_out"
                            | "cancelled"
                            | "action_required"
                            | "startup_failure"
                            | "stale"
                    )
                ))
            .then(|| {
                check.name.clone().map(|name| FailedCheck {
                    name,
                    id: check.id,
                    run: check.details_url.as_deref().and_then(workflow_run),
                })
            })
            .flatten();
            Some(MergeEvent::Checks {
                failed,
                head: check.head_sha,
                pulls: check
                    .pull_requests
                    .into_iter()
                    .map(|pr| pr.number)
                    .collect(),
                branches: check.head_branch.into_iter().collect(),
                green,
            })
        }
        ("check_suite", Some("requested" | "rerequested")) => {
            let check = delivery.check_suite?;
            Some(MergeEvent::ChecksRunning {
                head: check.head_sha,
                pulls: check
                    .pull_requests
                    .into_iter()
                    .map(|pr| pr.number)
                    .collect(),
            })
        }
        ("check_run", Some("created" | "rerequested")) => {
            let check = delivery.check_run?;
            Some(MergeEvent::ChecksRunning {
                head: check.head_sha,
                pulls: check
                    .pull_requests
                    .into_iter()
                    .map(|pr| pr.number)
                    .collect(),
            })
        }
        ("status", _)
            if matches!(
                delivery.state.as_deref(),
                Some("success" | "failure" | "error")
            ) =>
        {
            let green = delivery.state.as_deref() == Some("success");
            Some(MergeEvent::Checks {
                green,
                failed: delivery.context.filter(|_| !green).map(|name| FailedCheck {
                    name,
                    id: None,
                    run: delivery.target_url.as_deref().and_then(workflow_run),
                }),
                head: delivery.sha?,
                pulls: Vec::new(),
                branches: delivery
                    .branches
                    .into_iter()
                    .map(|branch| branch.name)
                    .collect(),
            })
        }
        ("status", _) if delivery.state.as_deref() == Some("pending") => {
            Some(MergeEvent::ChecksRunning {
                head: delivery.sha?,
                pulls: Vec::new(),
            })
        }
        ("push", _) if !delivery.deleted => Some(MergeEvent::Push {
            branch: delivery
                .reference?
                .strip_prefix("refs/heads/")
                .filter(|branch| !branch.is_empty())?
                .to_owned(),
            default_branch: delivery.repository.default_branch,
            // All zeros for a new branch, which left no commit behind.
            before: delivery
                .before
                .filter(|commit| commit.bytes().any(|digit| digit != b'0'))
                .and_then(|commit| Commit::parse(&commit)),
            head: Commit::parse(&delivery.after?)?,
            pushed_at: delivery.repository.pushed_at.as_i64(),
        }),
        ("pull_request", Some("edited")) if delivery.changes.is_some_and(|c| c.base.is_some()) => {
            let pull = delivery.pull_request?;
            Some(MergeEvent::PullRequest {
                number: pull.number,
                head: pull.head.sha,
                reopened: false,
            })
        }
        (
            "pull_request",
            Some(action @ ("opened" | "reopened" | "ready_for_review" | "synchronize")),
        ) => {
            let pull = delivery.pull_request?;
            Some(MergeEvent::PullRequest {
                number: pull.number,
                head: pull.head.sha,
                reopened: action == "reopened",
            })
        }
        ("pull_request", Some("enqueued")) => {
            let pull = delivery.pull_request?;
            Some(MergeEvent::Enqueued {
                number: pull.number,
            })
        }
        ("pull_request", Some("dequeued")) => {
            let pull = delivery.pull_request?;
            Some(MergeEvent::Dequeued {
                number: pull.number,
                head: pull.head.sha,
                reason: delivery.reason,
            })
        }
        ("merge_group", Some("destroyed")) => {
            let group = delivery.merge_group?;
            Some(MergeEvent::MergeGroupDestroyed {
                number: group.pull_number()?,
                group: group.head_sha,
                group_at: group.head_commit.and_then(|commit| commit.timestamp),
                reason: delivery.reason,
            })
        }
        ("pull_request", Some("closed")) => {
            let pull = delivery.pull_request?;
            pull.merged.then_some(MergeEvent::Merged {
                number: pull.number,
                head: pull.head.sha,
                merged_at: pull.merged_at,
                merge_commit_sha: pull.merge_commit_sha,
            })
        }
        ("merge_group", Some("checks_requested")) => {
            let group = delivery.merge_group?;
            Some(MergeEvent::MergeGroup {
                number: group.pull_number()?,
                group: group.head_sha,
                group_at: group.head_commit.and_then(|commit| commit.timestamp),
            })
        }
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
    if !EVENTS.contains(&kind) && !CONFLICT_EVENTS.contains(&kind) {
        return Ok(0);
    }
    let Ok(delivery) = serde_json::from_slice::<Delivery>(body) else {
        return Ok(0);
    };
    let Ok(repository) = Repository::parse(&delivery.repository.full_name) else {
        return Ok(0);
    };
    let touched = touch(kind, &delivery);
    let closed = closed_unmerged(kind, &delivery);
    let event = signal(kind, delivery);
    if event.is_none() && touched.is_none() && closed.is_none() {
        return Ok(0);
    }
    let identity = format!("github.com/{}/{}", repository.owner, repository.name);
    let projects = projects::github_app_projects(&identity).await?;
    if projects.is_empty() {
        return Ok(0);
    }
    // Tasks ends the task whose pull request merged, with or without Tasks (`task/publish-and-merge`), and records a
    // person's touch on its pull request. Its failure does not stop the merge queue's reaction to the same delivery;
    // the delivery still answers with it afterwards.
    let mut tasks_failed = None;
    if let Some(number) = touched
        && let Ok(tasks) = laravel::resolve::<dyn TaskPullRequests>().await
    {
        for &project in &projects {
            if let Err(error) = tasks.touched(project, number).await {
                tracing::warn!(
                    project,
                    code = error.code,
                    "Tasks could not record a touch on its pull request"
                );
                tasks_failed.get_or_insert(error);
            }
        }
    }
    // Tasks cancels the task whose pull request closed without merging, with or without Tasks; a standalone pull
    // request matches no task.
    let mut cancelled = 0;
    if let Some(number) = closed
        && let Ok(tasks) = laravel::resolve::<dyn TaskPullRequests>().await
    {
        for &project in &projects {
            match tasks.closed_unmerged(project, number).await {
                Ok(matched) => cancelled += matched,
                Err(error) => {
                    tracing::warn!(
                        project,
                        code = error.code,
                        "Tasks could not react to its pull request closed unmerged"
                    );
                    tasks_failed.get_or_insert(error);
                }
            }
        }
    }
    let Some(event) = event else {
        return match tasks_failed {
            Some(error) => Err(error.into()),
            None => Ok(cancelled),
        };
    };
    if let MergeEvent::Merged {
        number,
        head,
        merged_at,
        merge_commit_sha,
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
                    Some(head.clone()),
                    merge_commit_sha.clone(),
                    *merged_at,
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
    // Tasks registers the only `TaskMergeQueue`, so each delivery reaches one consumer, with or without Tasks.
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

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn parse(kind: &str, mut body: Value) -> Option<MergeEvent> {
        body["repository"] = json!({"full_name": "acme/shop"});
        signal(kind, serde_json::from_value(body).unwrap())
    }

    #[test]
    fn a_merged_pull_request_carries_its_merge_commit() {
        let merge = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let closed = |pull: Value| {
            parse(
                "pull_request",
                json!({"action": "closed", "pull_request": pull}),
            )
        };
        let merged = closed(json!({
            "number": 7, "head": {"sha": SHA}, "merged": true, "merged_at": "2026-12-18T10:00:00Z",
            "merge_commit_sha": merge,
        }));
        assert!(
            matches!(&merged, Some(MergeEvent::Merged { number: 7, head, merge_commit_sha: Some(commit), .. })
                if head.as_str() == SHA && commit == merge),
            "{merged:?}"
        );
        // GitHub may leave it out; the merge still counts, without it.
        let without =
            closed(json!({"number": 7, "head": {"sha": SHA}, "merged": true, "merged_at": null}));
        assert!(
            matches!(
                &without,
                Some(MergeEvent::Merged {
                    merge_commit_sha: None,
                    ..
                })
            ),
            "{without:?}"
        );
        // Closed unmerged: no merge, whatever test merge commit GitHub kept.
        assert!(
            closed(json!({"number": 7, "head": {"sha": SHA}, "merge_commit_sha": merge})).is_none()
        );
    }

    #[test]
    fn only_a_pull_request_closed_without_a_merge_is_closed_unmerged() {
        let closed = |kind: &str, action: &str, merged: bool| {
            let body = json!({
                "repository": {"full_name": "acme/shop"}, "action": action,
                "pull_request": {"number": 7, "head": {"sha": SHA}, "merged": merged},
            });
            closed_unmerged(kind, &serde_json::from_value(body).unwrap())
        };
        assert_eq!(closed("pull_request", "closed", false), Some(7));
        assert_eq!(closed("pull_request", "closed", true), None);
        assert_eq!(closed("pull_request", "reopened", false), None);
        assert_eq!(closed("pull_request_review", "closed", false), None);
    }

    #[test]
    fn pushes_and_red_checks_are_read_for_conflicts_but_never_as_green() {
        let push = parse("push", json!({"ref": "refs/heads/main", "after": SHA}));
        assert!(
            matches!(&push, Some(MergeEvent::Push { branch, default_branch: None, before: None, head, pushed_at: None }) if branch == "main" && head.as_str() == SHA),
            "{push:?}"
        );
        // The commit it left, and GitHub's time of it. A new branch left none.
        let before = "c".repeat(40);
        for (left, known) in [(before.clone(), Some(before)), ("0".repeat(40), None)] {
            let body = json!({"ref": "refs/heads/main", "before": left, "after": SHA,
                "repository": {"full_name": "acme/shop", "default_branch": "trunk", "pushed_at": 1_800_000_000}});
            let push = signal("push", serde_json::from_value(body).unwrap());
            let Some(MergeEvent::Push {
                before,
                default_branch,
                pushed_at,
                ..
            }) = push
            else {
                panic!("{push:?}")
            };
            assert_eq!(before.map(|before| before.as_str().to_owned()), known);
            assert_eq!(pushed_at, Some(1_800_000_000));
            assert_eq!(default_branch.as_deref(), Some("trunk"));
        }
        for ignored in [
            json!({"ref": "refs/heads/main", "after": SHA, "deleted": true}),
            json!({"ref": "refs/tags/v1", "after": SHA}),
            json!({"ref": "refs/heads/main", "after": "not-a-sha"}),
        ] {
            assert!(parse("push", ignored.clone()).is_none(), "{ignored}");
        }

        let check = |conclusion: &str| {
            parse(
                "check_run",
                json!({"action": "completed", "check_run": {"head_sha": SHA, "conclusion": conclusion}}),
            )
        };
        assert!(matches!(
            check("failure"),
            Some(MergeEvent::Checks { green: false, .. })
        ));
        // A green job is left to its suite's single delivery; a red one is read at once.
        for green in ["success", "neutral", "skipped"] {
            assert!(check(green).is_none(), "{green}");
        }
        let suite = |conclusion: &str| {
            parse(
                "check_suite",
                json!({"action": "completed", "check_suite": {"head_sha": SHA, "conclusion": conclusion}}),
            )
        };
        assert!(matches!(
            suite("success"),
            Some(MergeEvent::Checks { green: true, .. })
        ));
        assert!(matches!(
            suite("failure"),
            Some(MergeEvent::Checks { green: false, .. })
        ));
        assert!(matches!(
            parse(
                "check_run",
                json!({"action": "completed", "check_run": {"head_sha": SHA}})
            ),
            Some(MergeEvent::Checks { green: false, .. })
        ));
        let status = |state: &str| parse("status", json!({"state": state, "sha": SHA}));
        assert!(matches!(
            status("error"),
            Some(MergeEvent::Checks { green: false, .. })
        ));
        assert!(matches!(
            status("success"),
            Some(MergeEvent::Checks { green: true, .. })
        ));
        assert!(matches!(
            status("pending"),
            Some(MergeEvent::ChecksRunning { head, pulls }) if head.as_str() == SHA && pulls.is_empty()
        ));
        for action in ["requested", "rerequested"] {
            let suite = parse(
                "check_suite",
                json!({
                    "action": action,
                    "check_suite": {"head_sha": SHA, "pull_requests": [{"number": 7}]}
                }),
            );
            assert!(
                matches!(suite, Some(MergeEvent::ChecksRunning { head, pulls })
                    if head.as_str() == SHA && pulls == vec![7]),
                "check_suite {action}"
            );
        }
        for action in ["created", "rerequested"] {
            let run = parse(
                "check_run",
                json!({"action": action, "check_run": {"head_sha": SHA}}),
            );
            assert!(
                matches!(run, Some(MergeEvent::ChecksRunning { head, pulls })
                    if head.as_str() == SHA && pulls.is_empty()),
                "check_run {action}"
            );
        }
        assert!(
            parse(
                "check_run",
                json!({"action": "in_progress", "check_run": {"head_sha": SHA}})
            )
            .is_none()
        );

        let pull = json!({"number": 7, "head": {"sha": SHA}});
        let retargeted = parse(
            "pull_request",
            json!({"action": "edited", "pull_request": pull, "changes": {"base": {"ref": {"from": "dev"}}}}),
        );
        assert!(matches!(
            retargeted,
            Some(MergeEvent::PullRequest { number: 7, .. })
        ));
        let named = parse(
            "check_run",
            json!({"action": "completed", "check_run": {
                "head_sha": SHA, "conclusion": "timed_out", "id": 11, "name": "Required checks",
                "details_url": "https://github.com/acme/shop/actions/runs/123/job/456"
            }}),
        );
        assert!(
            matches!(&named, Some(MergeEvent::Checks { failed: Some(failed), .. })
                if failed.name == "Required checks" && failed.id == Some(11) && failed.run == Some(123)),
            "{named:?}"
        );
        assert!(matches!(
            check("failure"),
            Some(MergeEvent::Checks { failed: None, .. })
        ));

        let dequeued = parse(
            "pull_request",
            json!({"action": "dequeued", "pull_request": pull, "reason": "MANUAL"}),
        );
        assert!(
            matches!(&dequeued, Some(MergeEvent::Dequeued { number: 7, head, reason: Some(reason) })
                if head.as_str() == SHA && reason == "MANUAL"),
            "{dequeued:?}"
        );
        let destroyed = parse(
            "merge_group",
            json!({"action": "destroyed", "reason": "invalidated", "merge_group": {
                "head_ref": "refs/heads/gh-readonly-queue/main/pr-7-0123", "base_ref": "refs/heads/main",
                "head_sha": SHA, "head_commit": {"timestamp": "2026-12-31T18:00:00Z"}
            }}),
        );
        assert!(
            matches!(&destroyed, Some(MergeEvent::MergeGroupDestroyed { number: 7, group: Some(group), group_at: Some(_), reason: Some(reason) })
                if group.as_str() == SHA && reason == "invalidated"),
            "{destroyed:?}"
        );
        let requested = parse(
            "merge_group",
            json!({"action": "checks_requested", "merge_group": {
                "head_ref": "refs/heads/gh-readonly-queue/main/pr-7-0123", "base_ref": "refs/heads/main",
                "head_sha": SHA, "head_commit": {"timestamp": "2026-12-31T18:01:00Z"}
            }}),
        );
        assert!(
            matches!(&requested, Some(MergeEvent::MergeGroup { number: 7, group: Some(group), group_at: Some(_) })
                if group.as_str() == SHA),
            "{requested:?}"
        );

        let reopened = parse(
            "pull_request",
            json!({"action": "reopened", "pull_request": pull}),
        );
        assert!(matches!(
            reopened,
            Some(MergeEvent::PullRequest {
                number: 7,
                reopened: true,
                ..
            })
        ));
        let retitled = parse(
            "pull_request",
            json!({"action": "edited", "pull_request": pull, "changes": {"title": {"from": "x"}}}),
        );
        assert!(retitled.is_none());
    }

    fn touched(sender: Option<&str>, action: &str, reason: Option<&str>) -> Option<u64> {
        let mut body = json!({
            "repository": {"full_name": "acme/shop"},
            "action": action,
            "pull_request": {"number": 7, "head": {"sha": SHA}},
            "reason": reason,
        });
        if let Some(kind) = sender {
            body["sender"] = json!({"login": "someone", "type": kind});
        }
        touch("pull_request", &serde_json::from_value(body).unwrap())
    }

    #[test]
    fn a_person_who_changes_a_pull_request_by_hand_touches_it() {
        for action in [
            "converted_to_draft",
            "ready_for_review",
            "enqueued",
            "reopened",
        ] {
            assert_eq!(touched(Some("User"), action, None), Some(7), "{action}");
            assert_eq!(touched(Some("Bot"), action, None), None, "{action}");
            assert_eq!(touched(Some("bot"), action, None), None, "{action}");
            // A synthetic delivery names no sender.
            assert_eq!(touched(None, action, None), None, "{action}");
        }
        assert_eq!(touched(Some("User"), "dequeued", Some("MANUAL")), Some(7));
        assert_eq!(touched(Some("Bot"), "dequeued", Some("MANUAL")), None);
        // GitHub's own dequeue, and changes that are no hand-off of the merge, are no touch.
        assert_eq!(touched(Some("User"), "dequeued", Some("CI_FAILURE")), None);
        for action in ["synchronize", "opened", "closed", "edited", "labeled"] {
            assert_eq!(touched(Some("User"), action, None), None, "{action}");
        }
        let check = json!({
            "repository": {"full_name": "acme/shop"}, "action": "reopened",
            "sender": {"type": "User"}, "pull_request": {"number": 7, "head": {"sha": SHA}},
        });
        assert_eq!(
            touch("issues", &serde_json::from_value(check).unwrap()),
            None
        );
        // The merge queue's reading of the same deliveries is unchanged.
        let pull = json!({"number": 7, "head": {"sha": SHA}});
        let enqueued =
            json!({"action": "enqueued", "pull_request": pull, "sender": {"type": "User"}});
        assert!(matches!(
            parse("pull_request", enqueued),
            Some(MergeEvent::Enqueued { number: 7 })
        ));
        let draft = json!({"action": "converted_to_draft", "pull_request": pull, "sender": {"type": "User"}});
        assert!(parse("pull_request", draft).is_none());
        let ready = parse(
            "pull_request",
            json!({"action": "ready_for_review", "pull_request": pull, "sender": {"type": "User"}}),
        );
        assert!(matches!(
            ready,
            Some(MergeEvent::PullRequest {
                number: 7,
                reopened: false,
                ..
            })
        ));
        let dequeued = parse(
            "pull_request",
            json!({"action": "dequeued", "pull_request": pull, "reason": "MANUAL", "sender": {"type": "User"}}),
        );
        assert!(matches!(
            dequeued,
            Some(MergeEvent::Dequeued { number: 7, .. })
        ));
    }
}
