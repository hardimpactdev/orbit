//! Viewer-free GitHub pull request reads through the installed GitHub App (`ReadCache`),
//! normalizing all responses via `orbit-github-pr`.

mod cache;
pub mod observe;
pub mod writes;

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::{Method, StatusCode};
use orbit_github_api::ApiError;
use orbit_github_pr::{
    diff::{contains_file, files_patch, is_sha, parse_diff_page_cursor},
    graphql::{GraphQlOperation, installation},
    normalize::{
        self, MergeQueue, array, cursor, encode_component, labels, nodes, reactions, state,
        summary, text, trimmed,
    },
    wire::{PullRequestActor, PullRequestLabel, PullRequestState},
};
use serde_json::{Value, json};

pub use cache::DetailCache;
use cache::View;

use super::read_cache::{Permission, ReadCache};
use super::{
    Answer, BODY_LIMIT, GitHubError, Repository, TokenError, request_with_accept, send_bounded,
    send_checked,
};
use crate::db::pull_requests::UpsertPullRequest;

/// Raw unified diff response cap (8 MiB, matching Conn's `GitHubRest`).
const DIFF_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Single file expansion cap (1 MiB, matching Conn's `diff_file_contents`).
const FILE_BODY_LIMIT: usize = 1024 * 1024;
/// Maximum number of GraphQL error messages joined into a surfaced error summary.
const MAX_GRAPHQL_ERROR_MESSAGES: usize = 3;
/// Maximum character length of a surfaced GraphQL error summary.
const MAX_GRAPHQL_ERROR_SUMMARY_CHARS: usize = 240;

/// Failure classification for Hub PR reads. Never carries a token or raw GitHub error dump.
#[derive(Debug, Clone)]
pub enum PrReadError {
    /// GitHub App is not installed or refused access to this repository.
    NotAuthorized(&'static str),
    /// The pull request or file was not found.
    NotFound(String),
    /// Invalid request parameter (cursor, SHA, file path, binary file, size cap).
    Invalid(String),
    /// GitHub rate limit reached; optional retry timestamp.
    RateLimited(Option<DateTime<Utc>>),
    /// Upstream GitHub error or timeout.
    Unavailable(String),
    /// GitHub answered, but not whether the pull request is in a merge queue or where. Never read as an exit.
    MergeQueue(String),
}

/// Why nothing is known about the merge queue without the grant.
const QUEUE_REFUSED: &str = "The GitHub App's installation does not grant `merge_queues: read`. Approve that permission on GitHub.";

/// A token for a pull request read. GitHub refuses to mint a grant the installation did not accept, which looks the same
/// as a repository it does not cover. The next narrower grant tells them apart: the pull requests stay readable, and
/// what the token cannot see arrives as missing, never as "no checks" or "not queued". Returns the grant it got.
async fn read_token(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    permission: Permission,
) -> Result<(String, i64, Permission), PrReadError> {
    let mut permission = permission;
    loop {
        let narrower = match read_cache
            .token_with_installation(api, repository, permission)
            .await
        {
            Ok((token, installation_id)) => return Ok((token, installation_id, permission)),
            Err(TokenError::Failed(GitHubError::NotInstalled)) => match permission {
                Permission::PullRequestDetail => Permission::PullRequests,
                Permission::PullRequests => Permission::PullRequestsQueued,
                Permission::PullRequestsQueued => Permission::PullRequestsUnqueued,
                Permission::PullRequestsUnqueued | Permission::PullRequestContents => {
                    Permission::PullRequestsMinimal
                }
                _ => return Err(map_token_error(GitHubError::NotInstalled.into())),
            },
            Err(err) => return Err(map_token_error(err)),
        };
        tracing::warn!(
            owner = %repository.owner,
            repo = %repository.name,
            refused = ?permission,
            next = ?narrower,
            "GitHub refused a pull request read grant; the App's installation may lack a permission"
        );
        permission = narrower;
    }
}

fn map_token_error(error: TokenError) -> PrReadError {
    let error = match error {
        TokenError::RateLimited(retry_at) => return PrReadError::RateLimited(Some(retry_at)),
        TokenError::Refused => GitHubError::Unavailable,
        TokenError::Failed(error) => error,
    };
    match error {
        GitHubError::Missing | GitHubError::Key => {
            PrReadError::NotAuthorized("GitHub App is not configured.")
        }
        GitHubError::NotInstalled => {
            PrReadError::NotAuthorized("GitHub App is not installed or lacks permission.")
        }
        GitHubError::Invalid(msg) => PrReadError::Invalid(msg.to_owned()),
        GitHubError::Unavailable => PrReadError::Unavailable("GitHub API is unavailable.".into()),
    }
}

fn parse_rate_limit(
    headers: &laravel::http::client::reqwest::header::HeaderMap,
) -> Option<DateTime<Utc>> {
    if let Some(secs) = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
    {
        return Some(Utc::now() + chrono::TimeDelta::seconds(secs));
    }
    if headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        == Some("0")
        && let Some(reset) = headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .and_then(|ts| DateTime::from_timestamp(ts, 0))
    {
        return Some(reset);
    }
    None
}

/// The rate limit an answer carries, from the shared client or from its own status and headers.
fn rate_limited(answer: &Answer) -> Option<PrReadError> {
    if let Some(limit) = answer.rate_limit() {
        return Some(PrReadError::RateLimited(Some(limit.retry_at)));
    }
    let retry_at = parse_rate_limit(answer.headers());
    let status = answer.status();
    (status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN && retry_at.is_some()))
    .then_some(PrReadError::RateLimited(retry_at))
}

/// Whether GitHub answered a GraphQL operation with a rate limit in its `errors`.
fn graphql_rate_limited(errors: &[Value]) -> bool {
    errors
        .iter()
        .any(|e| matches!(text(e, "type"), "RATE_LIMITED" | "MAX_NODE_LIMIT_EXCEEDED"))
}

/// Maps a request GitHub did not answer; `message` describes any failure but a rate limit.
fn unanswered(error: &ApiError, message: &str) -> PrReadError {
    match error {
        ApiError::RateLimited(limit) => PrReadError::RateLimited(Some(limit.retry_at)),
        _ => PrReadError::Unavailable(message.to_owned()),
    }
}

/// Redacts credentials, collapses whitespace to a single line, and caps character length.
///
/// Always redacts *before* truncation so a cut can never split a secret below its pattern threshold.
pub(crate) fn sanitize_diagnostic_text(raw: &str, max_chars: usize) -> String {
    let redacted = orbit_redact::redact_credentials(raw);
    let collapsed: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let truncated: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect();
    format!("{truncated}...")
}

/// Formats a safe, redacted, single-line, length-bounded summary of GitHub GraphQL
/// `errors[*].message`.
pub(crate) fn summarize_graphql_errors(errors: &[Value]) -> String {
    let mut unique = Vec::with_capacity(MAX_GRAPHQL_ERROR_MESSAGES);
    for err in errors {
        let redacted = orbit_redact::redact_credentials(text(err, "message"));
        let collapsed: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() || unique.contains(&collapsed) {
            continue;
        }
        unique.push(collapsed);
        if unique.len() >= MAX_GRAPHQL_ERROR_MESSAGES {
            break;
        }
    }
    let joined = unique.join("; ");
    if joined.chars().count() <= MAX_GRAPHQL_ERROR_SUMMARY_CHARS {
        return joined;
    }
    let truncated: String = joined
        .chars()
        .take(MAX_GRAPHQL_ERROR_SUMMARY_CHARS.saturating_sub(3))
        .collect();
    format!("{truncated}...")
}

/// What one GraphQL answer could not tell about the merge queue.
#[derive(Default)]
struct Withheld {
    /// The token lacks the grant, which only the installation's owner can change.
    refused: bool,
    /// An error is about every pull request in the answer.
    every: bool,
    /// The places in a list page that an error is about.
    rows: BTreeSet<u64>,
    /// GitHub's own words, redacted.
    reason: String,
}

impl Withheld {
    fn by(permission: Permission, errors: &[Value]) -> Self {
        let mut withheld = Self {
            refused: !permission.reads_merge_queue(),
            ..Self::default()
        };
        let mut about = Vec::new();
        for error in errors {
            let path = array(error.get("path"));
            let named = if path.is_empty() {
                let message = text(error, "message").to_lowercase();
                ["mergequeue", "merge_queue", "merge queue"]
                    .iter()
                    .any(|name| message.contains(name))
            } else {
                path.iter()
                    .any(|step| step == "isInMergeQueue" || step == "mergeQueueEntry")
            };
            if named {
                match path.iter().find_map(Value::as_u64) {
                    Some(row) => _ = withheld.rows.insert(row),
                    None => withheld.every = true,
                }
                about.push(error.clone());
            }
        }
        withheld.reason = summarize_graphql_errors(&about);
        withheld
    }

    /// Whether an error names the merge queue.
    fn failed(&self) -> bool {
        self.every || !self.rows.is_empty()
    }

    /// The merge queue facts of the pull request node `raw`, which is at `row` of a list page.
    fn queue(&self, raw: &Value, row: Option<u64>) -> MergeQueue {
        let withheld =
            self.refused || self.every || row.is_some_and(|row| self.rows.contains(&row));
        normalize::merge_queue(raw, withheld)
    }

    /// Why facts are missing.
    fn why(&self) -> String {
        if self.refused {
            QUEUE_REFUSED.to_owned()
        } else if self.reason.is_empty() {
            "GitHub's answer left out the merge queue.".to_owned()
        } else {
            format!("GitHub withheld the merge queue: {}", self.reason)
        }
    }
}

/// GitHub's usable answer to one GraphQL operation.
struct GraphQlAnswer {
    data: Value,
    installation_id: i64,
    /// GitHub also reported errors, so a `null` in `data` can be a value it could not resolve.
    partial: bool,
    withheld: Withheld,
}

async fn execute_graphql(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    operation: GraphQlOperation,
    variables: Value,
) -> Result<GraphQlAnswer, PrReadError> {
    let permission = match operation {
        installation::PULL_REQUEST_DETAIL => Permission::PullRequestDetail,
        installation::PULL_REQUEST_ACTIVITY => Permission::PullRequestContents,
        _ => Permission::PullRequests,
    };
    let (token, installation_id, permission) =
        read_token(read_cache, api, repository, permission).await?;
    let body = json!({
        "operationName": operation.name,
        "query": operation.query,
        "variables": variables,
    });
    let req = request_with_accept(Method::POST, api, "/graphql", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .json(&body);
    let answer = send_checked(req, BODY_LIMIT)
        .await
        .map_err(|error| unanswered(&error, "GitHub GraphQL request failed."))?;

    if let Some(limited) = rate_limited(&answer) {
        return Err(limited);
    }
    let status = answer.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        read_cache.forget(repository);
        return Err(PrReadError::NotAuthorized(
            "GitHub refused the installation token.",
        ));
    }
    if !answer.successful() {
        return Err(PrReadError::Unavailable(format!(
            "GitHub GraphQL returned HTTP {}.",
            status.as_u16()
        )));
    }
    let payload: Value = answer
        .json()
        .map_err(|_| PrReadError::Unavailable("Invalid JSON from GitHub GraphQL.".into()))?;
    let mut partial = false;
    let withheld = Withheld::by(permission, array(payload.get("errors")));
    if let Some(errors) = payload.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        partial = true;
        let summary_msg = summarize_graphql_errors(errors);
        if graphql_rate_limited(errors) {
            tracing::warn!(
                operation = operation.name,
                owner = %repository.owner,
                repo = %repository.name,
                error_summary = %summary_msg,
                "GitHub GraphQL rate limited"
            );
            return Err(PrReadError::RateLimited(parse_rate_limit(answer.headers())));
        }
        let is_pr_operation = matches!(
            operation,
            installation::PULL_REQUEST_SUMMARY
                | installation::PULL_REQUEST_DETAIL
                | installation::PULL_REQUEST_ACTIVITY
        );
        let missing_repo = payload
            .pointer("/data/repository")
            .is_none_or(Value::is_null);
        let missing_pr = is_pr_operation
            && payload
                .pointer("/data/repository/pullRequest")
                .is_none_or(Value::is_null);
        let is_not_found = errors.iter().any(|e| text(e, "type") == "NOT_FOUND");
        if is_not_found && (missing_repo || missing_pr) {
            let msg = if is_pr_operation {
                "Pull request not found."
            } else {
                "Repository not found."
            };
            return Err(PrReadError::NotFound(msg.into()));
        }
        if payload.get("data").is_none_or(Value::is_null) || missing_repo || missing_pr {
            tracing::warn!(
                operation = operation.name,
                owner = %repository.owner,
                repo = %repository.name,
                error_count = errors.len(),
                error_summary = %summary_msg,
                "GitHub GraphQL returned errors without usable data"
            );
            if withheld.failed() {
                return Err(PrReadError::MergeQueue(withheld.why()));
            }
            let message = if summary_msg.is_empty() {
                "GitHub GraphQL returned errors without data.".into()
            } else {
                format!("GitHub GraphQL error: {summary_msg}")
            };
            return Err(PrReadError::Unavailable(message));
        }
        tracing::warn!(
            operation = operation.name,
            owner = %repository.owner,
            repo = %repository.name,
            error_count = errors.len(),
            error_summary = %summary_msg,
            "GitHub GraphQL returned partial errors"
        );
    }
    let data = payload
        .get("data")
        .cloned()
        .ok_or_else(|| PrReadError::Unavailable("Missing data in GitHub GraphQL answer.".into()))?;
    Ok(GraphQlAnswer {
        data,
        installation_id,
        partial,
        withheld,
    })
}

/// Converts a GitHub GraphQL pull request summary node into a [`UpsertPullRequest`]. `partial` says that its answer
/// carried errors ([`normalize::head_checks`]), and `queue` what it told about the merge queue.
fn parse_summary_node(
    project_id: i64,
    repository_id: i64,
    repository: &str,
    raw: &Value,
    partial: bool,
    queue: MergeQueue,
    synced_at: DateTime<Utc>,
) -> Option<UpsertPullRequest> {
    let number = raw.get("number").and_then(Value::as_i64)?;
    let title = text(raw, "title").to_owned();
    let url = text(raw, "url").to_owned();
    if url.is_empty() {
        return None;
    }
    let norm = summary(raw, "github.com");
    let pr_state = match state(raw) {
        "merged" => PullRequestState::Merged,
        "closed" => PullRequestState::Closed,
        _ => PullRequestState::Open,
    };
    let author = serde_json::from_value::<PullRequestActor>(norm["author"].clone()).ok();
    let label_list: Vec<PullRequestLabel> = labels(raw.get("labels").unwrap_or(&Value::Null))
        .into_iter()
        .filter_map(|v| serde_json::from_value::<PullRequestLabel>(v).ok())
        .collect();

    let mut requested_reviewers = Vec::new();
    let mut requested_teams = Vec::new();
    for req in nodes(raw.get("reviewRequests").unwrap_or(&Value::Null)) {
        if let Some(reviewer) = req.get("requestedReviewer") {
            let login = text(reviewer, "login").trim();
            if !login.is_empty() {
                requested_reviewers.push(login.to_owned());
            } else {
                let team = text(reviewer, "combinedSlug").trim();
                let team = if team.is_empty() {
                    text(reviewer, "slug").trim()
                } else {
                    team
                };
                if !team.is_empty() {
                    requested_teams.push(team.to_owned());
                }
            }
        }
    }
    requested_reviewers.sort();
    requested_reviewers.dedup();
    requested_teams.sort();
    requested_teams.dedup();

    let now_iso = synced_at.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let created_at = trimmed(raw.get("createdAt"))
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| now_iso.clone());
    let updated_at = trimmed(raw.get("updatedAt"))
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| created_at.clone());

    Some(UpsertPullRequest {
        project_id,
        repository_id,
        number,
        node_id: trimmed(raw.get("id")).as_str().map(str::to_owned),
        repository: repository.to_owned(),
        title,
        url,
        state: pr_state,
        is_draft: raw.get("isDraft") == Some(&Value::Bool(true)),
        head_branch: text(raw, "headRefName").to_owned(),
        head_sha: text(raw, "headRefOid").to_owned(),
        base_branch: text(raw, "baseRefName").to_owned(),
        author,
        labels: label_list,
        requested_reviewers,
        requested_teams,
        review_decision: norm
            .get("reviewDecision")
            .and_then(Value::as_str)
            .map(str::to_owned),
        checks: normalize::head_checks(raw, partial),
        mergeability: norm
            .get("mergeability")
            .and_then(Value::as_str)
            .map(str::to_owned),
        queue,
        additions: raw.get("additions").and_then(Value::as_i64).unwrap_or(0),
        deletions: raw.get("deletions").and_then(Value::as_i64).unwrap_or(0),
        changed_files: raw.get("changedFiles").and_then(Value::as_i64).unwrap_or(0),
        comment_count: raw
            .pointer("/comments/totalCount")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        created_at,
        updated_at,
        merged_at: trimmed(raw.get("mergedAt")).as_str().map(str::to_owned),
        closed_at: trimmed(raw.get("closedAt")).as_str().map(str::to_owned),
        synced_at,
    })
}

/// One page of viewer-free repository pull requests returned from GitHub GraphQL.
pub struct ListSyncPage {
    pub installation_id: i64,
    pub repository_id: i64,
    pub repository: String,
    pub items: Vec<UpsertPullRequest>,
    pub next_cursor: Option<String>,
    /// Why the merge queue facts of an item are missing, when they are.
    pub queue_error: Option<String>,
}

/// One pull request returned by [`fetch_pr_summary`].
#[derive(Debug)]
pub struct PrSummary {
    pub item: UpsertPullRequest,
    pub installation_id: i64,
    /// Why its merge queue facts are missing, when they are.
    pub queue_error: Option<String>,
}

/// Parameters for fetching one page of viewer-free PR summaries.
#[derive(Debug, Clone, Copy)]
pub struct ListSyncParams<'a> {
    pub project_id: i64,
    pub states: &'a [&'a str],
    pub first: usize,
    pub after: Option<&'a str>,
    pub now: DateTime<Utc>,
}

/// Fetches a page of pull request summaries for one repository using the installation token.
pub async fn fetch_repository_list_page(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    params: ListSyncParams<'_>,
) -> Result<ListSyncPage, PrReadError> {
    let vars = json!({
        "owner": repository.owner,
        "name": repository.name,
        "states": params.states,
        "first": params.first.clamp(1, 50),
        "after": params.after,
    });
    let GraphQlAnswer {
        data,
        installation_id,
        partial,
        withheld,
    } = execute_graphql(
        read_cache,
        api,
        repository,
        installation::REPOSITORY_PULL_REQUESTS_PAGE,
        vars,
    )
    .await?;
    let repo_node = data
        .get("repository")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound("Repository not found.".into()))?;
    let repository_id = repo_node
        .get("databaseId")
        .and_then(Value::as_i64)
        .ok_or_else(|| PrReadError::Unavailable("Missing repository databaseId.".into()))?;
    let repo_name = text(repo_node, "nameWithOwner");
    let canonical_repo = if repo_name.is_empty() {
        format!("{}/{}", repository.owner, repository.name)
    } else {
        repo_name.to_owned()
    };
    // Without the connection the page proves nothing, not even that no pull request is open.
    let prs = repo_node
        .get("pullRequests")
        .filter(|v| !v.is_null())
        .ok_or_else(|| {
            PrReadError::Unavailable("Missing pull requests in GitHub answer.".into())
        })?;
    // An error in a field that is never null takes the whole pull request with it. A page with such a gap must not look
    // like one that the pull request left.
    if withheld.failed() && nodes(prs).iter().any(Value::is_null) {
        return Err(PrReadError::MergeQueue(withheld.why()));
    }
    let items: Vec<UpsertPullRequest> = (0..)
        .zip(nodes(prs))
        .filter_map(|(row, node)| {
            parse_summary_node(
                params.project_id,
                repository_id,
                &canonical_repo,
                node,
                partial,
                withheld.queue(node, Some(row)),
                params.now,
            )
        })
        .collect();
    let queue_error = items
        .iter()
        .any(|item| item.queue == MergeQueue::Missing)
        .then(|| withheld.why());
    let next_cursor = cursor(prs).as_str().map(str::to_owned);
    Ok(ListSyncPage {
        installation_id,
        repository_id,
        repository: canonical_repo,
        items,
        next_cursor,
        queue_error,
    })
}

/// Fetches one authoritative pull request summary using the installation token. A merge queue that GitHub failed to tell
/// fails the read, which can succeed later. One that the installation does not grant is only reported.
pub async fn fetch_pr_summary(
    read_cache: &ReadCache,
    api: &str,
    project_id: i64,
    repository: &Repository,
    number: i64,
    now: DateTime<Utc>,
) -> Result<PrSummary, PrReadError> {
    let vars = json!({
        "owner": repository.owner,
        "name": repository.name,
        "number": number,
    });
    let GraphQlAnswer {
        data,
        installation_id,
        partial,
        withheld,
    } = execute_graphql(
        read_cache,
        api,
        repository,
        installation::PULL_REQUEST_SUMMARY,
        vars,
    )
    .await?;
    let repo_node = data
        .get("repository")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound("Repository not found.".into()))?;
    let repository_id = repo_node
        .get("databaseId")
        .and_then(Value::as_i64)
        .ok_or_else(|| PrReadError::Unavailable("Missing repository databaseId.".into()))?;
    let repo_name = text(repo_node, "nameWithOwner");
    let canonical_repo = if repo_name.is_empty() {
        format!("{}/{}", repository.owner, repository.name)
    } else {
        repo_name.to_owned()
    };
    let pr_node = repo_node
        .get("pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound(format!("Pull request #{number} not found.")))?;
    let queue = withheld.queue(pr_node, None);
    let queue_error = (queue == MergeQueue::Missing).then(|| withheld.why());
    if let Some(error) = &queue_error
        && !withheld.refused
    {
        return Err(PrReadError::MergeQueue(error.clone()));
    }
    let item = parse_summary_node(
        project_id,
        repository_id,
        &canonical_repo,
        pr_node,
        partial,
        queue,
        now,
    )
    .ok_or_else(|| PrReadError::Unavailable("Incomplete pull request summary.".into()))?;
    Ok(PrSummary {
        item,
        installation_id,
        queue_error,
    })
}

/// Normalizes a GitHub GraphQL `OrbitInstallationPrDetail` payload into Conn's canonical flat
/// `PullRequestDetail` JSON shape (viewer-free read-only baseline; `writes::apply_viewer_overlay`
/// layers write capabilities and `viewerPermissions` per caller).
pub(crate) fn normalize_pr_detail(
    project_id: i64,
    repository: &Repository,
    data: &Value,
    number: i64,
) -> Result<Value, PrReadError> {
    let repo = data.get("repository").unwrap_or(&Value::Null);
    let raw = repo
        .get("pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound(format!("Pull request #{number} not found.")))?;

    let repo_name = text(repo, "nameWithOwner");
    let canonical_repo = if repo_name.is_empty() {
        format!("{}/{}", repository.owner, repository.name)
    } else {
        repo_name.to_owned()
    };

    let contexts = nodes(raw.get("commits").unwrap_or(&Value::Null))
        .first()
        .and_then(|c| c.pointer("/commit/statusCheckRollup/contexts"))
        .map(nodes)
        .unwrap_or(&[]);
    let normalized_checks = normalize::checks(contexts);

    let mut reviewers: Vec<Value> = Vec::new();
    let mut push_unique_reviewer = |candidate: Value| {
        let login = text(&candidate, "login");
        if login.is_empty() {
            return;
        }
        if !reviewers
            .iter()
            .any(|existing| text(existing, "login").eq_ignore_ascii_case(login))
        {
            reviewers.push(candidate);
        }
    };
    for req in nodes(raw.get("reviewRequests").unwrap_or(&Value::Null)) {
        let Some(target) = req.get("requestedReviewer") else {
            continue;
        };
        let actor = normalize::actor(Some(target), "github.com");
        if !actor.is_null() {
            push_unique_reviewer(actor);
            continue;
        }
        let team_slug = text(target, "combinedSlug").trim();
        let team_slug = if team_slug.is_empty() {
            text(target, "slug").trim()
        } else {
            team_slug
        };
        if !team_slug.is_empty() {
            push_unique_reviewer(json!({
                "login": team_slug,
                "name": trimmed(target.get("teamName")),
                "avatarUrl": trimmed(target.get("teamAvatarUrl")),
            }));
        }
    }
    for review in nodes(raw.get("latestReviews").unwrap_or(&Value::Null)) {
        if review.get("isMinimized") == Some(&Value::Bool(true)) {
            continue;
        }
        let actor = normalize::actor(review.get("author"), "github.com");
        if !actor.is_null() {
            push_unique_reviewer(actor);
        }
    }

    let mut detail = summary(raw, "github.com");
    if let Some(obj) = detail.as_object_mut() {
        for key in ["stack", "reviewDecision", "checksState"] {
            obj.remove(key);
        }
        obj.insert("provider".to_owned(), json!("github"));
        obj.insert("projectId".to_owned(), json!(project_id.to_string()));
        obj.insert("projectTitle".to_owned(), json!(""));
        obj.insert("workspaceRoot".to_owned(), json!(""));
        obj.insert("repository".to_owned(), json!(canonical_repo));
        obj.insert(
            "isDraft".to_owned(),
            json!(raw.get("isDraft") == Some(&Value::Bool(true))),
        );
        obj.insert(
            "additions".to_owned(),
            json!(raw.get("additions").and_then(Value::as_i64).unwrap_or(0)),
        );
        obj.insert(
            "deletions".to_owned(),
            json!(raw.get("deletions").and_then(Value::as_i64).unwrap_or(0)),
        );
        obj.insert(
            "changedFiles".to_owned(),
            json!(raw.get("changedFiles").and_then(Value::as_i64).unwrap_or(0)),
        );
        obj.insert("headSha".to_owned(), trimmed(raw.get("headRefOid")));
        obj.insert("baseSha".to_owned(), trimmed(raw.get("baseRefOid")));
        obj.insert("createdAt".to_owned(), trimmed(raw.get("createdAt")));
        obj.insert("body".to_owned(), json!(text(raw, "body")));
        obj.insert(
            "headRepositoryNameWithOwner".to_owned(),
            trimmed(raw.pointer("/headRepository/nameWithOwner")),
        );
        obj.insert(
            "maintainerCanModify".to_owned(),
            json!(raw.get("maintainerCanModify") == Some(&Value::Bool(true))),
        );
        if let Some(sha) = trimmed(raw.pointer("/mergeCommit/oid")).as_str() {
            obj.insert("mergeCommitSha".to_owned(), json!(sha));
        }
        let merged_by = normalize::actor(raw.get("mergedBy"), "github.com");
        if !merged_by.is_null() {
            obj.insert("mergedBy".to_owned(), merged_by);
        }
        obj.insert(
            "labels".to_owned(),
            json!(labels(raw.get("labels").unwrap_or(&Value::Null))),
        );
        obj.insert("reviewers".to_owned(), json!(reviewers));
        obj.insert("checks".to_owned(), json!(normalized_checks));
        obj.insert(
            "mergeCapabilities".to_owned(),
            json!({
                "merge": repo.get("mergeCommitAllowed") == Some(&Value::Bool(true)),
                "squash": repo.get("squashMergeAllowed") == Some(&Value::Bool(true)),
                "rebase": repo.get("rebaseMergeAllowed") == Some(&Value::Bool(true)),
            }),
        );
        obj.insert(
            "capabilities".to_owned(),
            json!({
                "diff": true,
                "comment": false,
                "actions": [],
                "mergeMethods": ["merge", "squash", "rebase"],
                "deleteBranch": false,
                "updateMethods": [],
                "search": false,
                "reactions": false,
                "viewedFiles": Value::Null,
                "review": {
                    "inlineComment": false,
                    "rangeComment": false,
                    "reply": false,
                    "resolve": false,
                    "verdicts": [],
                },
                "reviewers": {
                    "request": false,
                    "listCandidates": false,
                },
                "edit": {
                    "changeRequest": false,
                    "comment": false,
                },
                "labels": false,
            }),
        );
        obj.insert(
            "viewerPermissions".to_owned(),
            json!({
                "actions": [],
                "comment": false,
                "resolve": false,
                "verdicts": [],
                "requestReviewers": false,
                "updateMethods": [],
                "labels": false,
                "editChangeRequest": false,
            }),
        );
        obj.insert("viewer".to_owned(), Value::Null);
        obj.insert(
            "mergeStateStatus".to_owned(),
            trimmed(raw.get("mergeStateStatus")),
        );
        obj.insert(
            "isCrossRepository".to_owned(),
            json!(raw.get("isCrossRepository") == Some(&Value::Bool(true))),
        );
        obj.insert(
            "autoMergeEnabled".to_owned(),
            json!(!raw.get("autoMergeRequest").is_none_or(Value::is_null)),
        );
        let auto_merge_method = raw
            .pointer("/autoMergeRequest/mergeMethod")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .filter(|m| matches!(m.as_str(), "merge" | "squash" | "rebase"));
        obj.insert("autoMergeMethod".to_owned(), json!(auto_merge_method));
        obj.insert(
            "autoMergeAllowed".to_owned(),
            json!(repo.get("autoMergeAllowed") == Some(&Value::Bool(true))),
        );
    }

    Ok(detail)
}

/// Fetches viewer-free pull request detail (cached in `DetailCache`). Without the merge queue facts of an open pull request
/// it fails, so a reader never takes a refused field for "not queued".
pub async fn fetch_pr_detail(
    read_cache: &ReadCache,
    detail_cache: &DetailCache,
    api: &str,
    project_id: i64,
    repository: &Repository,
    number: i64,
) -> Result<Value, PrReadError> {
    let fetch = async || {
        let vars = json!({
            "owner": repository.owner,
            "name": repository.name,
            "number": number,
        });
        let GraphQlAnswer { data, withheld, .. } = execute_graphql(
            read_cache,
            api,
            repository,
            installation::PULL_REQUEST_DETAIL,
            vars,
        )
        .await?;
        let mut detail = normalize_pr_detail(project_id, repository, &data, number)?;
        let queue = withheld.queue(&data["repository"]["pullRequest"], None);
        let Some(queued) = queue.is_queued() else {
            return Err(PrReadError::MergeQueue(withheld.why()));
        };
        detail["isInMergeQueue"] = json!(queued);
        if let Some(position) = queue.position() {
            detail["mergeQueuePosition"] = json!(position);
        }
        Ok(detail)
    };
    detail_cache
        .read(project_id, number, View::Detail, fetch)
        .await
}

/// Normalizes a GitHub GraphQL `OrbitInstallationPrActivity` payload into Conn's canonical
/// `PullRequestActivity` JSON shape.
pub(crate) fn normalize_pr_activity(data: &Value, number: i64) -> Result<Value, PrReadError> {
    let raw = data
        .pointer("/repository/pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound(format!("Pull request #{number} not found.")))?;

    let mut comments: Vec<Value> = Vec::new();
    for comment in nodes(raw.get("comments").unwrap_or(&Value::Null)) {
        if comment.is_null() || comment.get("isMinimized") == Some(&Value::Bool(true)) {
            continue;
        }
        let id = trimmed(comment.get("id"));
        let created = trimmed(comment.get("createdAt"));
        if id.is_null() || created.is_null() {
            continue;
        }
        comments.push(json!({
            "id": id,
            "kind": "issue-comment",
            "author": normalize::actor(comment.get("author"), "github.com"),
            "body": text(comment, "body"),
            "createdAt": created,
            "editedAt": trimmed(comment.get("lastEditedAt")),
            "url": trimmed(comment.get("url")),
            "path": Value::Null,
            "reviewState": Value::Null,
            "reactions": reactions(comment, ""),
        }));
    }

    for review in nodes(raw.get("reviews").unwrap_or(&Value::Null)) {
        if review.is_null() || review.get("isMinimized") == Some(&Value::Bool(true)) {
            continue;
        }
        let id = trimmed(review.get("id"));
        let submitted = trimmed(review.get("submittedAt"));
        let verdict = matches!(
            text(review, "state"),
            "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
        );
        if id.is_null()
            || submitted.is_null()
            || (text(review, "body").trim().is_empty() && !verdict)
        {
            continue;
        }
        comments.push(json!({
            "id": id,
            "kind": "review",
            "author": normalize::actor(review.get("author"), "github.com"),
            "body": text(review, "body"),
            "createdAt": submitted,
            "editedAt": trimmed(review.get("lastEditedAt")),
            "url": trimmed(review.get("url")),
            "path": Value::Null,
            "reviewState": trimmed(review.get("state")),
            "reactions": reactions(review, ""),
        }));
    }
    comments.sort_by(|a, b| text(a, "createdAt").cmp(text(b, "createdAt")));

    let review_threads: Vec<Value> = nodes(raw.get("reviewThreads").unwrap_or(&Value::Null))
        .iter()
        .filter_map(|t| {
            if t.is_null() {
                return None;
            }
            let loaded = nodes(t.get("comments").unwrap_or(&Value::Null));
            let visible: Vec<&Value> = loaded
                .iter()
                .filter(|c| {
                    !c.is_null()
                        && c.get("isMinimized") != Some(&Value::Bool(true))
                        && !trimmed(c.get("id")).is_null()
                        && !trimmed(c.get("createdAt")).is_null()
                })
                .collect();
            if text(t, "path").trim().is_empty()
                || text(t, "id").trim().is_empty()
                || visible.is_empty()
            {
                return None;
            }
            let thread_comments: Vec<Value> = visible
                .iter()
                .map(|c| {
                    let mut obj = json!({
                        "id": trimmed(c.get("id")),
                        "author": normalize::actor(c.get("author"), "github.com"),
                        "body": text(c, "body"),
                        "createdAt": trimmed(c.get("createdAt")),
                        "editedAt": trimmed(c.get("lastEditedAt")),
                        "url": trimmed(c.get("url")),
                        "reactions": reactions(c, ""),
                    });
                    if let Some(review_url) = c
                        .pointer("/pullRequestReview/url")
                        .filter(|v| !trimmed(Some(v)).is_null())
                    {
                        obj["reviewUrl"] = review_url.clone();
                    }
                    obj
                })
                .collect();
            let hidden = loaded.len().saturating_sub(visible.len()) as u64;
            let total = t
                .pointer("/comments/totalCount")
                .and_then(Value::as_u64)
                .unwrap_or(loaded.len() as u64)
                .saturating_sub(hidden)
                .max(thread_comments.len() as u64);
            let side = if text(t, "diffSide").eq_ignore_ascii_case("LEFT") {
                "left"
            } else {
                "right"
            };
            let mut thread_obj = json!({
                "id": trimmed(t.get("id")),
                "path": trimmed(t.get("path")),
                "line": t.get("line").filter(|l| l.as_u64().is_some_and(|n| n > 0)),
                "side": side,
                "isResolved": t.get("isResolved") == Some(&Value::Bool(true)),
                "isOutdated": t.get("isOutdated") == Some(&Value::Bool(true)),
                "comments": thread_comments,
                "commentCount": total,
            });
            let next_comments = cursor(t.get("comments").unwrap_or(&Value::Null));
            if !next_comments.is_null() {
                thread_obj["nextCommentsCursor"] = next_comments;
            }
            Some(thread_obj)
        })
        .collect();

    let commits: Vec<Value> = nodes(raw.get("commits").unwrap_or(&Value::Null))
        .iter()
        .filter_map(|item| {
            let commit = item.get("commit")?;
            let oid = text(commit, "oid").trim();
            let committed_date = trimmed(commit.get("committedDate"));
            if oid.is_empty() || committed_date.is_null() {
                return None;
            }
            let authors: Vec<Value> = nodes(commit.get("authors").unwrap_or(&Value::Null))
                .iter()
                .filter_map(|a| {
                    let mut user = normalize::actor(a.get("user"), "github.com");
                    if !user.is_null() {
                        if user.get("name").is_none_or(Value::is_null) {
                            let git_name = trimmed(a.get("name"));
                            if !git_name.is_null() {
                                user["name"] = git_name;
                            }
                        }
                        Some(user)
                    } else {
                        trimmed(a.get("name")).as_str().map(|name| {
                            json!({
                                "login": name,
                                "name": name,
                                "avatarUrl": trimmed(a.get("avatarUrl")),
                            })
                        })
                    }
                })
                .collect();
            Some(json!({
                "oid": oid,
                "messageHeadline": text(commit, "messageHeadline"),
                "committedDate": committed_date,
                "authors": authors,
            }))
        })
        .collect();

    let comment_count = comments.len() as u64
        + review_threads
            .iter()
            .filter_map(|t| t.get("commentCount").and_then(Value::as_u64))
            .sum::<u64>();
    let comments_truncated = raw.pointer("/comments/pageInfo/hasNextPage")
        == Some(&Value::Bool(true))
        || raw.pointer("/reviews/pageInfo/hasNextPage") == Some(&Value::Bool(true));
    let review_threads_truncated = raw.pointer("/reviewThreads/pageInfo/hasNextPage")
        == Some(&Value::Bool(true))
        || review_threads
            .iter()
            .any(|t| t.get("nextCommentsCursor").is_some());

    Ok(json!({
        "author": normalize::actor(raw.get("author"), "github.com"),
        "comments": comments,
        "commentCount": comment_count,
        "commentsTruncated": comments_truncated,
        "reviewThreadsTruncated": review_threads_truncated,
        "reviewThreads": review_threads,
        "commits": commits,
        "reactions": reactions(raw, ""),
    }))
}

/// Applies `viewer_login` reaction matching onto a caller-local clone of cached `activity` JSON
/// (PR, comments, reviews, and review thread comments), setting `viewerHasReacted` and excluding
/// the viewer from `actors` without mutating the shared viewer-free `DetailCache`.
pub fn apply_viewer_login_to_activity(activity: &mut Value, viewer_login: &str) {
    let login = viewer_login.trim();
    if login.is_empty() {
        return;
    }
    let apply_list = |reactions_val: Option<&mut Value>| {
        let Some(items) = reactions_val.and_then(Value::as_array_mut) else {
            return;
        };
        for item in items {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let Some(actors) = obj.get_mut("actors").and_then(Value::as_array_mut) else {
                continue;
            };
            let before = actors.len();
            actors.retain(|actor| {
                actor
                    .as_str()
                    .is_none_or(|a| !a.eq_ignore_ascii_case(login))
            });
            if actors.len() != before {
                obj.insert("viewerHasReacted".to_owned(), json!(true));
            }
        }
    };
    let Some(obj) = activity.as_object_mut() else {
        return;
    };
    apply_list(obj.get_mut("reactions"));
    if let Some(comments) = obj.get_mut("comments").and_then(Value::as_array_mut) {
        for comment in comments {
            apply_list(comment.get_mut("reactions"));
        }
    }
    if let Some(threads) = obj.get_mut("reviewThreads").and_then(Value::as_array_mut) {
        for thread in threads {
            if let Some(comments) = thread.get_mut("comments").and_then(Value::as_array_mut) {
                for comment in comments {
                    apply_list(comment.get_mut("reactions"));
                }
            }
        }
    }
}

/// Fetches viewer-free pull request activity (comments, reviews, review threads, commits).
pub async fn fetch_pr_activity(
    read_cache: &ReadCache,
    detail_cache: &DetailCache,
    api: &str,
    project_id: i64,
    repository: &Repository,
    number: i64,
) -> Result<Value, PrReadError> {
    let fetch = async || {
        let vars = json!({
            "owner": repository.owner,
            "name": repository.name,
            "number": number,
        });
        let GraphQlAnswer { data, .. } = execute_graphql(
            read_cache,
            api,
            repository,
            installation::PULL_REQUEST_ACTIVITY,
            vars,
        )
        .await?;
        normalize_pr_activity(&data, number)
    };
    detail_cache
        .read(project_id, number, View::Activity, fetch)
        .await
}

/// Parameters for [`fetch_pr_diff`].
#[derive(Debug, Clone, Copy)]
pub struct DiffParams<'a> {
    pub project_id: i64,
    pub number: i64,
    pub commit: Option<&'a str>,
    pub cursor: Option<&'a str>,
}

/// Fetches a pull request unified diff (raw 8 MiB diff or paged `/files` via `orbit_github_pr::diff::files_patch`).
pub async fn fetch_pr_diff(
    read_cache: &ReadCache,
    detail_cache: &DetailCache,
    api: &str,
    repository: &Repository,
    params: DiffParams<'_>,
) -> Result<Value, PrReadError> {
    let DiffParams { commit, cursor, .. } = params;
    if let Some(sha) = commit
        && !is_sha(sha)
    {
        return Err(PrReadError::Invalid(
            "The named commit was not a valid commit sha.".into(),
        ));
    }
    let page = parse_diff_page_cursor(cursor).ok_or_else(|| {
        PrReadError::Invalid("The diff cursor was not a valid page cursor.".into())
    })?;
    let view = View::Diff {
        commit: commit.map(str::to_owned),
        page,
    };
    detail_cache
        .read(params.project_id, params.number, view, || {
            read_pr_diff(read_cache, api, repository, params, page)
        })
        .await
}

/// Reads one diff from GitHub for [`fetch_pr_diff`], which checked `params`.
async fn read_pr_diff(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    params: DiffParams<'_>,
    page: u32,
) -> Result<Value, PrReadError> {
    let DiffParams {
        number,
        commit,
        cursor,
        ..
    } = params;
    // One commit's files hang under the commit, a pull request's own files under the pull request.
    let permission = if commit.is_some() {
        Permission::PullRequestContents
    } else {
        Permission::PullRequestsMinimal
    };
    let (token, _, _) = read_token(read_cache, api, repository, permission).await?;
    let pr_path = format!(
        "/repos/{}/{}/pulls/{number}",
        repository.owner, repository.name
    );

    if commit.is_none() && cursor.is_none() {
        let req = request_with_accept(Method::GET, api, &pr_path, "application/vnd.github.diff")
            .header("Authorization", format!("Bearer {token}"));
        match send_checked(req, DIFF_BODY_LIMIT).await {
            Ok(answer) if answer.successful() => {
                if let Ok(patch) = String::from_utf8(answer.body().to_vec()) {
                    return Ok(json!({"patch": patch, "truncated": false, "nextCursor": null}));
                }
            }
            Ok(answer) if answer.status() == StatusCode::NOT_FOUND => {
                return Err(PrReadError::NotFound(format!(
                    "Pull request #{number} not found."
                )));
            }
            Ok(answer) => {
                if let Some(limited) = rate_limited(&answer) {
                    return Err(limited);
                }
            }
            Err(error @ ApiError::RateLimited(_)) => return Err(unanswered(&error, "")),
            // A diff over the limit, for one, still arrives in pages of files.
            Err(_) => {}
        }
    }

    let endpoint = match commit {
        Some(sha) => format!(
            "/repos/{}/{}/commits/{sha}?per_page=100&page={page}",
            repository.owner, repository.name
        ),
        None => format!("{pr_path}/files?per_page=100&page={page}"),
    };
    let req = request_with_accept(Method::GET, api, &endpoint, "application/vnd.github+json")
        .header("Authorization", format!("Bearer {token}"));
    let answer = send_checked(req, DIFF_BODY_LIMIT)
        .await
        .map_err(|error| unanswered(&error, "GitHub diff files request failed."))?;
    if answer.status() == StatusCode::NOT_FOUND {
        return Err(PrReadError::NotFound(format!(
            "Pull request #{number} diff not found."
        )));
    }
    if let Some(limited) = rate_limited(&answer) {
        return Err(limited);
    }
    if !answer.successful() {
        return Err(PrReadError::Unavailable(format!(
            "GitHub returned HTTP {} for diff files.",
            answer.status().as_u16()
        )));
    }
    let raw: Value = answer
        .json()
        .map_err(|_| PrReadError::Unavailable("Invalid JSON from GitHub diff files.".into()))?;
    let files = if commit.is_some() {
        array(raw.get("files"))
    } else {
        raw.as_array().map_or(&[] as &[Value], Vec::as_slice)
    };
    let mut result = files_patch(files);
    if files.len() >= 100 {
        result["nextCursor"] = json!((page + 1).to_string());
    }
    Ok(result)
}

/// Parameters for [`fetch_pr_file_contents`].
#[derive(Debug, Clone, Copy)]
pub struct FileContentsParams<'a> {
    pub number: i64,
    pub old_path: &'a str,
    pub new_path: &'a str,
    pub change_type: &'a str,
    pub commit: Option<&'a str>,
}

/// Fetches old/new file contents for one changed file of a PR (verified against the PR's changed file list).
pub async fn fetch_pr_file_contents(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    params: FileContentsParams<'_>,
) -> Result<Value, PrReadError> {
    let FileContentsParams {
        number,
        old_path,
        new_path,
        change_type,
        commit,
    } = params;
    if let Some(sha) = commit
        && !is_sha(sha)
    {
        return Err(PrReadError::Invalid(
            "The named commit was not a valid commit sha.".into(),
        ));
    }
    if old_path.is_empty() || new_path.is_empty() {
        return Err(PrReadError::Invalid(
            "old_path and new_path are required.".into(),
        ));
    }
    let (token, _) = read_cache
        .token_with_installation(api, repository, Permission::PullRequestContents)
        .await
        .map_err(map_token_error)?;

    let pr_path = format!(
        "/repos/{}/{}/pulls/{number}",
        repository.owner, repository.name
    );
    let (base_sha, head_sha, found) = if let Some(sha) = commit {
        let endpoint = format!(
            "/repos/{}/{}/commits/{sha}?per_page=100&page=1",
            repository.owner, repository.name
        );
        let req = request_with_accept(Method::GET, api, &endpoint, "application/vnd.github+json")
            .header("Authorization", format!("Bearer {token}"));
        let answer = send_bounded(req, BODY_LIMIT)
            .await
            .map_err(|_| PrReadError::Unavailable("GitHub commit read failed.".into()))?;
        if !answer.successful() {
            return Err(PrReadError::NotFound("Commit not found.".into()));
        }
        let raw: Value = answer
            .json()
            .map_err(|_| PrReadError::Unavailable("Invalid commit JSON.".into()))?;
        let parent = raw
            .pointer("/parents/0/sha")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let files = array(raw.get("files"));
        (
            parent,
            sha.to_owned(),
            contains_file(files, old_path, new_path),
        )
    } else {
        let req = request_with_accept(Method::GET, api, &pr_path, "application/vnd.github+json")
            .header("Authorization", format!("Bearer {token}"));
        let answer = send_bounded(req, BODY_LIMIT)
            .await
            .map_err(|_| PrReadError::Unavailable("GitHub PR metadata read failed.".into()))?;
        if answer.status() == StatusCode::NOT_FOUND {
            return Err(PrReadError::NotFound(format!(
                "Pull request #{number} not found."
            )));
        }
        if !answer.successful() {
            return Err(PrReadError::Unavailable("GitHub PR read failed.".into()));
        }
        let pr: Value = answer
            .json()
            .map_err(|_| PrReadError::Unavailable("Invalid PR JSON.".into()))?;
        let base = pr
            .pointer("/base/sha")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let head = pr
            .pointer("/head/sha")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let mut found = false;
        for page in 1..=10 {
            let endpoint = format!("{pr_path}/files?per_page=100&page={page}");
            let req =
                request_with_accept(Method::GET, api, &endpoint, "application/vnd.github+json")
                    .header("Authorization", format!("Bearer {token}"));
            let answer = send_bounded(req, DIFF_BODY_LIMIT)
                .await
                .map_err(|_| PrReadError::Unavailable("GitHub PR files read failed.".into()))?;
            if !answer.successful() {
                break;
            }
            let files: Value = answer.json().unwrap_or(Value::Null);
            let slice = files.as_array().map_or(&[] as &[Value], Vec::as_slice);
            if contains_file(slice, old_path, new_path) {
                found = true;
                break;
            }
            if slice.len() < 100 {
                break;
            }
        }
        (base, head, found)
    };

    if !found {
        return Err(PrReadError::Invalid(
            "Requested file is not part of this pull request.".into(),
        ));
    }

    let read_file = |revision: String, path: String| {
        let token = token.clone();
        let api = api.to_owned();
        let owner = repository.owner.clone();
        let name = repository.name.clone();
        async move {
            if revision.is_empty() {
                return Ok(String::new());
            }
            let encoded = path
                .split('/')
                .map(encode_component)
                .collect::<Vec<_>>()
                .join("/");
            let endpoint = format!(
                "/repos/{owner}/{name}/contents/{encoded}?ref={}",
                encode_component(&revision)
            );
            let req = request_with_accept(
                Method::GET,
                &api,
                &endpoint,
                "application/vnd.github.raw+json",
            )
            .header("Authorization", format!("Bearer {token}"));
            let answer = send_bounded(req, FILE_BODY_LIMIT).await.map_err(|_| {
                PrReadError::Invalid(format!(
                    "The diff file '{path}' exceeds the 1 MB limit or failed to load."
                ))
            })?;
            if !answer.successful() {
                return Err(PrReadError::NotFound(format!(
                    "Could not read '{path}' at {revision}."
                )));
            }
            let contents = String::from_utf8(answer.body().to_vec())
                .map_err(|_| PrReadError::Invalid(format!("The diff file '{path}' is binary.")))?;
            if contents.contains('\0') {
                return Err(PrReadError::Invalid(format!(
                    "The diff file '{path}' is binary."
                )));
            }
            Ok(contents)
        }
    };

    let old_contents = if change_type == "added" {
        String::new()
    } else {
        read_file(base_sha, old_path.to_owned()).await?
    };
    let new_contents = if change_type == "deleted" {
        String::new()
    } else {
        read_file(head_sha, new_path.to_owned()).await?
    };

    Ok(json!({
        "oldContents": old_contents,
        "newContents": new_contents,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        DetailCache, MAX_GRAPHQL_ERROR_SUMMARY_CHARS, View, apply_viewer_login_to_activity,
        normalize_pr_activity, normalize_pr_detail, sanitize_diagnostic_text,
        summarize_graphql_errors, writes,
    };
    use crate::github::Repository;

    #[test]
    fn summarize_graphql_errors_joins_deduplicates_redacts_and_bounds_length() {
        let ghs_token = "ghs_FakeSecretToken1234567890abcd";
        let ghp_token = "ghp_AnotherSecretToken9876543210wxyz";
        let errors = vec![
            json!({"message": format!("Field 'name' doesn't exist on type 'Actor' (token {ghs_token})")}),
            json!({"message": format!("Field 'name' doesn't exist on type 'Actor' (token {ghs_token})")}),
            json!({"message": format!("  Fields 'name' conflict\n  Bearer {ghp_token}  ")}),
            json!({"message": "Third error"}),
            json!({"message": "Fourth error is excluded"}),
        ];
        let summary = summarize_graphql_errors(&errors);
        assert!(
            !summary.contains(ghs_token) && !summary.contains(ghp_token),
            "tokens must be redacted from GraphQL summary: {summary}"
        );
        assert_eq!(
            summary,
            "Field 'name' doesn't exist on type 'Actor' (token [REDACTED]); Fields 'name' conflict Bearer [REDACTED]; Third error"
        );

        // Redaction must run BEFORE truncation so a token straddling the cut boundary is never
        // partially preserved.
        let boundary_msg = format!("{} {ghs_token} tail", "x".repeat(225));
        let sanitized = sanitize_diagnostic_text(&boundary_msg, MAX_GRAPHQL_ERROR_SUMMARY_CHARS);
        assert!(
            !sanitized.contains("ghs_") && !sanitized.contains("FakeSecret"),
            "token at truncation boundary must be fully redacted: {sanitized}"
        );
        assert_eq!(sanitized.chars().count(), MAX_GRAPHQL_ERROR_SUMMARY_CHARS);
        assert!(sanitized.ends_with("..."));
    }

    #[test]
    fn normalize_pr_detail_handles_user_team_bot_ghost_and_matches_panel_and_overlay_contract() {
        let repo = Repository::parse("hardimpactdev/orbit").expect("valid repo");
        let data: Value = serde_json::from_str(
            r#"{
            "repository": {
                "databaseId": 500,
                "nameWithOwner": "hardimpactdev/orbit",
                "mergeCommitAllowed": true,
                "squashMergeAllowed": true,
                "rebaseMergeAllowed": false,
                "autoMergeAllowed": true,
                "pullRequest": {
                    "id": "PR_1",
                    "number": 709,
                    "title": "Fix PR detail GraphQL",
                    "body": "Fixes schema bugs",
                    "url": "https://github.com/hardimpactdev/orbit/pull/709",
                    "state": "OPEN",
                    "isDraft": false,
                    "headRefName": "fix/pr-detail-graphql",
                    "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "baseRefName": "main",
                    "baseRefOid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "createdAt": "2026-12-17T10:00:00Z",
                    "updatedAt": "2026-12-17T12:00:00Z",
                    "closedAt": null,
                    "mergedAt": null,
                    "additions": 42,
                    "deletions": 7,
                    "changedFiles": 3,
                    "mergeable": "MERGEABLE",
                    "mergeStateStatus": "CLEAN",
                    "reviewDecision": "APPROVED",
                    "isCrossRepository": false,
                    "maintainerCanModify": true,
                    "headRepository": { "nameWithOwner": "hardimpactdev/orbit" },
                    "mergeCommit": null,
                    "mergedBy": null,
                    "autoMergeRequest": { "mergeMethod": "SQUASH" },
                    "author": {
                        "__typename": "User",
                        "login": "nckrtl",
                        "name": "Nick",
                        "avatarUrl": "https://avatars.githubusercontent.com/u/1"
                    },
                    "labels": {
                        "nodes": [
                            { "name": "bug", "color": "d73a4a", "description": "Something broken" }
                        ]
                    },
                    "reviewRequests": {
                        "nodes": [
                            {
                                "requestedReviewer": {
                                    "__typename": "User",
                                    "login": "alice",
                                    "name": "Alice",
                                    "avatarUrl": "https://avatars.githubusercontent.com/u/2"
                                }
                            },
                            {
                                "requestedReviewer": {
                                    "__typename": "Bot",
                                    "login": "copilot",
                                    "avatarUrl": "https://avatars.githubusercontent.com/u/3"
                                }
                            },
                            {
                                "requestedReviewer": {
                                    "__typename": "Team",
                                    "slug": "core",
                                    "combinedSlug": "hardimpactdev/core",
                                    "teamName": "Core Team",
                                    "teamAvatarUrl": "https://avatars.githubusercontent.com/t/4"
                                }
                            },
                            {
                                "requestedReviewer": null
                            }
                        ]
                    },
                    "latestReviews": {
                        "nodes": [
                            {
                                "state": "APPROVED",
                                "isMinimized": false,
                                "submittedAt": "2026-12-17T11:00:00Z",
                                "author": {
                                    "__typename": "User",
                                    "login": "bob",
                                    "name": "Bob",
                                    "avatarUrl": "https://avatars.githubusercontent.com/u/5"
                                }
                            },
                            {
                                "state": "COMMENTED",
                                "isMinimized": false,
                                "submittedAt": "2026-12-17T11:05:00Z",
                                "author": null
                            },
                            {
                                "state": "APPROVED",
                                "isMinimized": false,
                                "submittedAt": "2026-12-17T11:10:00Z",
                                "author": {
                                    "__typename": "User",
                                    "login": "alice",
                                    "name": "Alice",
                                    "avatarUrl": "https://avatars.githubusercontent.com/u/2"
                                }
                            }
                        ]
                    },
                    "commits": {
                        "nodes": [{
                            "commit": {
                                "oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                "statusCheckRollup": {
                                    "state": "SUCCESS",
                                    "contexts": {
                                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                                        "nodes": [{
                                            "__typename": "CheckRun",
                                            "name": "ci",
                                            "status": "COMPLETED",
                                            "conclusion": "SUCCESS",
                                            "detailsUrl": "https://github.com/check/1",
                                            "startedAt": "2026-12-17T10:00:00Z",
                                            "completedAt": "2026-12-17T10:01:00Z",
                                            "isRequired": true
                                        }]
                                    }
                                }
                            }
                        }]
                    }
                }
            }
        }"#,
        )
        .expect("valid detail fixture json");

        let mut detail = normalize_pr_detail(78, &repo, &data, 709).expect("detail normalized");
        assert!(
            detail.get("summary").is_none(),
            "detail must be flat, not nested under `summary`"
        );
        assert_eq!(detail["provider"], "github");
        assert_eq!(detail["projectId"], "78");
        assert_eq!(detail["repository"], "hardimpactdev/orbit");
        assert_eq!(detail["number"], 709);
        assert_eq!(detail["title"], "Fix PR detail GraphQL");
        assert_eq!(detail["state"], "open");
        assert_eq!(detail["isDraft"], false);
        assert_eq!(detail["mergeability"], "mergeable");
        assert_eq!(detail["additions"], 42);
        assert_eq!(detail["deletions"], 7);
        assert_eq!(detail["changedFiles"], 3);
        assert_eq!(detail["headBranch"], "fix/pr-detail-graphql");
        assert_eq!(detail["baseBranch"], "main");
        assert_eq!(detail["autoMergeEnabled"], true);
        assert_eq!(detail["autoMergeMethod"], "squash");
        assert_eq!(
            detail["mergeCapabilities"],
            json!({ "merge": true, "squash": true, "rebase": false })
        );
        // Baseline viewer-free read has required `capabilities` and `viewerPermissions` objects.
        assert_eq!(detail["capabilities"]["diff"], true);
        assert_eq!(detail["capabilities"]["comment"], false);
        assert_eq!(detail["capabilities"]["reviewers"]["request"], false);
        assert_eq!(detail["viewerPermissions"]["comment"], false);
        assert_eq!(detail["viewerPermissions"]["actions"], json!([]));

        // Reviewers are flat IssueActor[] (User, Bot, Team using aliased fields, deduplicated, Ghost skipped).
        let reviewers = detail["reviewers"].as_array().expect("reviewers array");
        assert_eq!(reviewers.len(), 4);
        assert_eq!(reviewers[0]["login"], "alice");
        assert_eq!(reviewers[0]["name"], "Alice");
        assert_eq!(reviewers[1]["login"], "copilot");
        assert_eq!(reviewers[1]["isBot"], true);
        assert_eq!(reviewers[2]["login"], "hardimpactdev/core");
        assert_eq!(reviewers[2]["name"], "Core Team");
        assert_eq!(
            reviewers[2]["avatarUrl"],
            "https://avatars.githubusercontent.com/t/4"
        );
        assert_eq!(reviewers[3]["login"], "bob");

        // Viewer overlay reads flat `state`/`isDraft` and upgrades `capabilities` + `viewerPermissions`.
        let overlay = json!({
            "viewer": { "login": "reviewer1" },
            "repository": {
                "viewerPermission": "WRITE",
                "pullRequest": {
                    "viewerDidAuthor": false,
                    "viewerCanUpdate": true,
                    "viewerCanUpdateBranch": true
                }
            }
        });
        writes::merge_viewer_overlay(&mut detail, &overlay);
        assert_eq!(detail["viewer"], "reviewer1");
        assert_eq!(detail["capabilities"]["comment"], true);
        assert_eq!(detail["capabilities"]["reactions"], true);
        assert_eq!(detail["capabilities"]["updateMethods"], json!(["merge"]));
        let actions: Vec<&str> = detail["viewerPermissions"]["actions"]
            .as_array()
            .expect("actions array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(actions.contains(&"merge"), "actions: {actions:?}");
        assert!(actions.contains(&"draft"), "actions: {actions:?}");
        assert!(actions.contains(&"close"), "actions: {actions:?}");
        assert!(actions.contains(&"update-branch"), "actions: {actions:?}");
        assert_eq!(
            detail["viewerPermissions"]["updateMethods"],
            json!(["merge"])
        );
    }

    #[test]
    fn fork_and_missing_head_prs_hide_delete_branch_and_only_advertise_merge_update_method() {
        let repo = Repository::parse("hardimpactdev/orbit").expect("valid repo");
        let overlay = json!({
            "viewer": { "login": "maintainer" },
            "repository": {
                "viewerPermission": "ADMIN",
                "pullRequest": {
                    "viewerDidAuthor": false,
                    "viewerCanUpdate": true,
                    "viewerCanUpdateBranch": true
                }
            }
        });

        // Merged fork PR whose head branch name (`release`) collides with an upstream branch.
        let fork_data: Value = serde_json::from_str(
            r#"{
                "repository": {
                    "databaseId": 500,
                    "nameWithOwner": "hardimpactdev/orbit",
                    "mergeCommitAllowed": true,
                    "squashMergeAllowed": true,
                    "rebaseMergeAllowed": true,
                    "autoMergeAllowed": true,
                    "pullRequest": {
                        "id": "PR_FORK",
                        "number": 801,
                        "title": "Fork PR",
                        "body": "",
                        "url": "https://github.com/hardimpactdev/orbit/pull/801",
                        "state": "MERGED",
                        "isDraft": false,
                        "headRefName": "release",
                        "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "baseRefName": "main",
                        "baseRefOid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "createdAt": "2026-12-17T10:00:00Z",
                        "updatedAt": "2026-12-17T12:00:00Z",
                        "closedAt": "2026-12-17T12:00:00Z",
                        "mergedAt": "2026-12-17T12:00:00Z",
                        "additions": 1,
                        "deletions": 0,
                        "changedFiles": 1,
                        "mergeable": "UNKNOWN",
                        "mergeStateStatus": "CLEAN",
                        "reviewDecision": null,
                        "isCrossRepository": true,
                        "maintainerCanModify": false,
                        "headRepository": { "nameWithOwner": "contributor/orbit" },
                        "autoMergeRequest": null,
                        "author": { "__typename": "User", "login": "contrib", "avatarUrl": null },
                        "labels": { "nodes": [] },
                        "reviewRequests": { "nodes": [] },
                        "latestReviews": { "nodes": [] },
                        "commits": { "nodes": [] }
                    }
                }
            }"#,
        )
        .expect("valid fork json");

        let mut fork_detail = normalize_pr_detail(78, &repo, &fork_data, 801).expect("fork detail");
        writes::merge_viewer_overlay(&mut fork_detail, &overlay);
        assert_eq!(fork_detail["capabilities"]["deleteBranch"], false);
        assert!(
            !fork_detail["capabilities"]["actions"]
                .as_array()
                .expect("cap actions")
                .iter()
                .any(|a| a == "delete-branch"),
            "fork PR capabilities must not include delete-branch"
        );
        assert!(
            !fork_detail["viewerPermissions"]["actions"]
                .as_array()
                .expect("viewer actions")
                .iter()
                .any(|a| a == "delete-branch"),
            "fork PR viewerPermissions must not include delete-branch"
        );
        assert_eq!(
            fork_detail["capabilities"]["updateMethods"],
            json!(["merge"])
        );
        assert_eq!(
            fork_detail["viewerPermissions"]["updateMethods"],
            json!(["merge"])
        );

        // Deleted-fork PR (`headRepository: null`, even if `isCrossRepository: false`) also hides deleteBranch.
        let mut missing_head_data = fork_data.clone();
        missing_head_data["repository"]["pullRequest"]["isCrossRepository"] = json!(false);
        missing_head_data["repository"]["pullRequest"]["headRepository"] = Value::Null;
        let mut missing_head_detail =
            normalize_pr_detail(78, &repo, &missing_head_data, 801).expect("missing head detail");
        writes::merge_viewer_overlay(&mut missing_head_detail, &overlay);
        assert_eq!(missing_head_detail["capabilities"]["deleteBranch"], false);
        assert!(
            !missing_head_detail["viewerPermissions"]["actions"]
                .as_array()
                .expect("viewer actions")
                .iter()
                .any(|a| a == "delete-branch")
        );

        // Same-repository merged PR DOES allow delete-branch.
        let mut same_repo_data = fork_data;
        same_repo_data["repository"]["pullRequest"]["isCrossRepository"] = json!(false);
        same_repo_data["repository"]["pullRequest"]["headRepository"] =
            json!({ "nameWithOwner": "HardImpactDev/Orbit" });
        let mut same_repo_detail =
            normalize_pr_detail(78, &repo, &same_repo_data, 801).expect("same repo detail");
        writes::merge_viewer_overlay(&mut same_repo_detail, &overlay);
        assert_eq!(same_repo_detail["capabilities"]["deleteBranch"], true);
        assert!(
            same_repo_detail["viewerPermissions"]["actions"]
                .as_array()
                .expect("viewer actions")
                .iter()
                .any(|a| a == "delete-branch")
        );
    }

    #[tokio::test]
    async fn shared_cached_activity_overlays_per_viewer_reaction_state_without_mutating_cache() {
        let data: Value = serde_json::from_str(
            r#"{
                "repository": {
                    "pullRequest": {
                        "author": { "__typename": "User", "login": "nckrtl", "avatarUrl": null },
                        "reactionGroups": [
                            {
                                "content": "ROCKET",
                                "reactors": {
                                    "totalCount": 2,
                                    "nodes": [
                                        { "__typename": "User", "login": "alice" },
                                        { "__typename": "User", "login": "charlie" }
                                    ]
                                }
                            },
                            {
                                "content": "THUMBS_UP",
                                "reactors": {
                                    "totalCount": 15,
                                    "nodes": [
                                        { "__typename": "User", "login": "charlie" }
                                    ]
                                }
                            }
                        ],
                        "comments": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                {
                                    "id": "IC_1",
                                    "body": "Great work",
                                    "createdAt": "2026-12-17T10:30:00Z",
                                    "lastEditedAt": null,
                                    "url": "https://github.com/hardimpactdev/orbit/pull/709#issuecomment-1",
                                    "isMinimized": false,
                                    "author": { "__typename": "User", "login": "alice", "avatarUrl": null },
                                    "reactionGroups": [
                                        {
                                            "content": "THUMBS_UP",
                                            "reactors": {
                                                "totalCount": 1,
                                                "nodes": [{ "__typename": "User", "login": "alice" }]
                                            }
                                        }
                                    ]
                                }
                            ]
                        },
                        "reviews": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                {
                                    "id": "PRR_1",
                                    "state": "APPROVED",
                                    "body": "LGTM",
                                    "submittedAt": "2026-12-17T11:00:00Z",
                                    "lastEditedAt": null,
                                    "url": "https://github.com/hardimpactdev/orbit/pull/709#pullrequestreview-1",
                                    "isMinimized": false,
                                    "author": { "__typename": "User", "login": "bob", "avatarUrl": null },
                                    "reactionGroups": [
                                        {
                                            "content": "HEART",
                                            "reactors": {
                                                "totalCount": 1,
                                                "nodes": [{ "__typename": "User", "login": "bob" }]
                                            }
                                        }
                                    ]
                                }
                            ]
                        },
                        "reviewThreads": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                {
                                    "id": "PRRT_1",
                                    "path": "src/lib.rs",
                                    "line": 10,
                                    "diffSide": "RIGHT",
                                    "isResolved": false,
                                    "isOutdated": false,
                                    "comments": {
                                        "totalCount": 1,
                                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                                        "nodes": [
                                            {
                                                "id": "PRRC_1",
                                                "body": "Nice catch",
                                                "createdAt": "2026-12-17T11:00:00Z",
                                                "lastEditedAt": null,
                                                "url": "https://github.com/hardimpactdev/orbit/pull/709#discussion_r1",
                                                "isMinimized": false,
                                                "author": { "__typename": "User", "login": "bob", "avatarUrl": null },
                                                "pullRequestReview": null,
                                                "reactionGroups": [
                                                    {
                                                        "content": "EYES",
                                                        "reactors": {
                                                            "totalCount": 2,
                                                            "nodes": [
                                                                { "__typename": "User", "login": "alice" },
                                                                { "__typename": "User", "login": "bob" }
                                                            ]
                                                        }
                                                    }
                                                ]
                                            }
                                        ]
                                    }
                                }
                            ]
                        },
                        "commits": { "nodes": [] }
                    }
                }
            }"#,
        )
        .expect("valid activity json");

        let cache = DetailCache::default();
        let read = async || {
            cache
                .read(78, 709, View::Activity, async || {
                    normalize_pr_activity(&data, 709)
                })
                .await
                .expect("activity normalized")
        };

        // Viewer 1: Alice (via login match + authoritative GraphQL overlay, including >10 reactor THUMBS_UP).
        let mut alice_view = read().await;
        apply_viewer_login_to_activity(&mut alice_view, "alice");
        let alice_overlay: Value = serde_json::from_str(
            r#"{
                "viewer": { "login": "alice" },
                "repository": {
                    "pullRequest": {
                        "reactionGroups": [
                            { "content": "ROCKET", "viewerHasReacted": true },
                            { "content": "THUMBS_UP", "viewerHasReacted": true }
                        ],
                        "comments": {
                            "nodes": [{ "id": "IC_1", "reactionGroups": [{ "content": "THUMBS_UP", "viewerHasReacted": true }] }]
                        },
                        "reviews": {
                            "nodes": [{ "id": "PRR_1", "reactionGroups": [{ "content": "HEART", "viewerHasReacted": false }] }]
                        },
                        "reviewThreads": {
                            "nodes": [{ "comments": { "nodes": [{ "id": "PRRC_1", "reactionGroups": [{ "content": "EYES", "viewerHasReacted": true }] }] } }]
                        }
                    }
                }
            }"#,
        )
        .expect("alice overlay");
        writes::merge_activity_viewer_overlay(&mut alice_view, &alice_overlay);

        assert_eq!(alice_view["reactions"][0]["viewerHasReacted"], true);
        assert_eq!(alice_view["reactions"][0]["actors"], json!(["charlie"]));
        assert_eq!(
            alice_view["reactions"][1]["viewerHasReacted"], true,
            "authoritative overlay catches reactions beyond first 10 actors"
        );
        assert_eq!(
            alice_view["comments"][0]["reactions"][0]["viewerHasReacted"],
            true
        );
        assert_eq!(
            alice_view["comments"][1]["reactions"][0]["viewerHasReacted"],
            false
        );
        assert_eq!(
            alice_view["reviewThreads"][0]["comments"][0]["reactions"][0]["viewerHasReacted"],
            true
        );
        assert_eq!(
            alice_view["reviewThreads"][0]["comments"][0]["reactions"][0]["actors"],
            json!(["bob"])
        );

        // Viewer 2: Bob reads from the SAME cache entry and sees his own reaction state.
        let mut bob_view = read().await;
        apply_viewer_login_to_activity(&mut bob_view, "bob");
        assert_eq!(bob_view["reactions"][0]["viewerHasReacted"], false);
        assert_eq!(
            bob_view["reactions"][0]["actors"],
            json!(["alice", "charlie"])
        );
        assert_eq!(bob_view["reactions"][1]["viewerHasReacted"], false);
        assert_eq!(
            bob_view["comments"][0]["reactions"][0]["viewerHasReacted"],
            false
        );
        assert_eq!(
            bob_view["comments"][1]["reactions"][0]["viewerHasReacted"],
            true
        );
        assert_eq!(
            bob_view["reviewThreads"][0]["comments"][0]["reactions"][0]["viewerHasReacted"],
            true
        );
        assert_eq!(
            bob_view["reviewThreads"][0]["comments"][0]["reactions"][0]["actors"],
            json!(["alice"])
        );

        // Shared cache itself stays strictly viewer-free.
        let unauthed = read().await;
        assert_eq!(unauthed["reactions"][0]["viewerHasReacted"], false);
        assert_eq!(
            unauthed["comments"][0]["reactions"][0]["viewerHasReacted"],
            false
        );
        assert_eq!(
            unauthed["comments"][1]["reactions"][0]["viewerHasReacted"],
            false
        );
        assert_eq!(
            unauthed["reviewThreads"][0]["comments"][0]["reactions"][0]["viewerHasReacted"],
            false
        );
    }

    #[test]
    fn normalize_pr_activity_drops_null_and_incomplete_comment_nodes() {
        let data: Value = serde_json::from_str(
            r#"{
                "repository": {
                    "pullRequest": {
                        "author": { "__typename": "User", "login": "nckrtl", "avatarUrl": null },
                        "reactionGroups": [],
                        "comments": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                null,
                                { "id": null, "body": "missing id", "createdAt": "2026-12-17T10:00:00Z", "isMinimized": false },
                                { "id": "IC_valid", "body": "valid", "createdAt": "2026-12-17T10:05:00Z", "isMinimized": false, "author": null, "reactionGroups": [] }
                            ]
                        },
                        "reviews": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                null,
                                { "id": null, "state": "APPROVED", "body": "no id", "submittedAt": "2026-12-17T10:10:00Z", "isMinimized": false }
                            ]
                        },
                        "reviewThreads": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                null,
                                {
                                    "id": "PRRT_all_null",
                                    "path": "src/a.rs",
                                    "line": 5,
                                    "diffSide": "RIGHT",
                                    "isResolved": false,
                                    "isOutdated": false,
                                    "comments": { "totalCount": 1, "nodes": [null] }
                                },
                                {
                                    "id": "PRRT_missing_id",
                                    "path": "src/b.rs",
                                    "line": 6,
                                    "diffSide": "RIGHT",
                                    "isResolved": false,
                                    "isOutdated": false,
                                    "comments": {
                                        "totalCount": 1,
                                        "nodes": [{ "id": null, "body": "phantom", "createdAt": "2026-12-17T10:15:00Z", "isMinimized": false }]
                                    }
                                },
                                {
                                    "id": "PRRT_mixed",
                                    "path": "src/c.rs",
                                    "line": 7,
                                    "diffSide": "RIGHT",
                                    "isResolved": false,
                                    "isOutdated": false,
                                    "comments": {
                                        "totalCount": 2,
                                        "nodes": [
                                            null,
                                            { "id": "PRRC_ok", "body": "real comment", "createdAt": "2026-12-17T10:20:00Z", "isMinimized": false, "author": null, "reactionGroups": [] }
                                        ]
                                    }
                                }
                            ]
                        },
                        "commits": { "nodes": [] }
                    }
                }
            }"#,
        )
        .expect("valid partial activity json");

        let activity = normalize_pr_activity(&data, 709).expect("partial activity normalized");
        let comments = activity["comments"].as_array().expect("comments array");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["id"], "IC_valid");

        let threads = activity["reviewThreads"].as_array().expect("threads array");
        assert_eq!(
            threads.len(),
            1,
            "all-null and missing-id threads must be omitted: {threads:?}"
        );
        assert_eq!(threads[0]["id"], "PRRT_mixed");
        assert_eq!(threads[0]["commentCount"], 1);
        let thread_comments = threads[0]["comments"].as_array().expect("thread comments");
        assert_eq!(thread_comments.len(), 1);
        assert_eq!(thread_comments[0]["id"], "PRRC_ok");
        assert_eq!(activity["commentCount"], 2);
    }

    #[test]
    fn normalize_pr_activity_merges_comments_and_reviews_and_handles_all_actor_types() {
        let data: Value = serde_json::from_str(
            r#"{
            "repository": {
                "pullRequest": {
                    "author": { "__typename": "User", "login": "nckrtl", "name": "Nick", "avatarUrl": null },
                    "reactionGroups": [
                        {
                            "content": "ROCKET",
                            "reactors": {
                                "totalCount": 2,
                                "nodes": [
                                    { "__typename": "User", "login": "alice" },
                                    { "__typename": "Bot", "login": "orbit-bot" }
                                ]
                            }
                        }
                    ],
                    "comments": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [
                            {
                                "id": "IC_1",
                                "body": "Looks promising",
                                "createdAt": "2026-12-17T10:30:00Z",
                                "lastEditedAt": null,
                                "url": "https://github.com/hardimpactdev/orbit/pull/709#issuecomment-1",
                                "isMinimized": false,
                                "author": { "__typename": "Bot", "login": "orbit-bot", "avatarUrl": "https://avatars.githubusercontent.com/u/9" },
                                "reactionGroups": []
                            },
                            {
                                "id": "IC_hidden",
                                "body": "spam",
                                "createdAt": "2026-12-17T10:35:00Z",
                                "lastEditedAt": null,
                                "url": "https://github.com/hardimpactdev/orbit/pull/709#issuecomment-2",
                                "isMinimized": true,
                                "author": null,
                                "reactionGroups": []
                            }
                        ]
                    },
                    "reviews": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [
                            {
                                "id": "PRR_1",
                                "state": "CHANGES_REQUESTED",
                                "body": "Please alias Team fields",
                                "submittedAt": "2026-12-17T11:00:00Z",
                                "lastEditedAt": null,
                                "url": "https://github.com/hardimpactdev/orbit/pull/709#pullrequestreview-1",
                                "isMinimized": false,
                                "author": { "__typename": "User", "login": "alice", "name": "Alice", "avatarUrl": "https://avatars.githubusercontent.com/u/2" },
                                "reactionGroups": []
                            },
                            {
                                "id": "PRR_empty_commented",
                                "state": "COMMENTED",
                                "body": "   ",
                                "submittedAt": "2026-12-17T11:05:00Z",
                                "lastEditedAt": null,
                                "url": "https://github.com/hardimpactdev/orbit/pull/709#pullrequestreview-2",
                                "isMinimized": false,
                                "author": null,
                                "reactionGroups": []
                            }
                        ]
                    },
                    "reviewThreads": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [
                            {
                                "id": "PRRT_1",
                                "path": "contracts/github-pr/src/graphql.rs",
                                "line": 226,
                                "diffSide": "RIGHT",
                                "isResolved": false,
                                "isOutdated": false,
                                "comments": {
                                    "totalCount": 1,
                                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                                    "nodes": [
                                        {
                                            "id": "PRRC_1",
                                            "body": "Alias Team.name here",
                                            "createdAt": "2026-12-17T11:00:00Z",
                                            "lastEditedAt": null,
                                            "url": "https://github.com/hardimpactdev/orbit/pull/709#discussion_r1",
                                            "isMinimized": false,
                                            "author": null,
                                            "pullRequestReview": { "url": "https://github.com/hardimpactdev/orbit/pull/709#pullrequestreview-1" },
                                            "reactionGroups": []
                                        }
                                    ]
                                }
                            }
                        ]
                    },
                    "commits": {
                        "nodes": [
                            {
                                "commit": {
                                    "oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                    "messageHeadline": "fix: alias Team fields",
                                    "committedDate": "2026-12-17T10:00:00Z",
                                    "authors": {
                                        "nodes": [
                                            {
                                                "name": "Ghost Committer",
                                                "avatarUrl": "https://avatars.githubusercontent.com/u/0",
                                                "user": null
                                            }
                                        ]
                                    }
                                }
                            }
                        ]
                    }
                }
            }
        }"#,
        )
        .expect("valid activity fixture json");

        let activity = normalize_pr_activity(&data, 709).expect("activity normalized");
        assert_eq!(activity["author"]["login"], "nckrtl");
        assert_eq!(activity["reactions"][0]["content"], "rocket");
        assert_eq!(activity["reactions"][0]["count"], 2);
        assert_eq!(activity["commentsTruncated"], false);
        assert_eq!(activity["reviewThreadsTruncated"], false);

        let comments = activity["comments"].as_array().expect("comments array");
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0]["kind"], "issue-comment");
        assert_eq!(comments[0]["author"]["isBot"], true);
        assert_eq!(comments[1]["kind"], "review");
        assert_eq!(comments[1]["reviewState"], "CHANGES_REQUESTED");
        assert_eq!(comments[1]["author"]["login"], "alice");

        assert_eq!(activity["commentCount"], 3);
        let threads = activity["reviewThreads"].as_array().expect("threads array");
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0]["comments"][0]["author"], Value::Null);
        assert_eq!(
            activity["commits"][0]["authors"][0]["login"],
            "Ghost Committer"
        );
    }
}
