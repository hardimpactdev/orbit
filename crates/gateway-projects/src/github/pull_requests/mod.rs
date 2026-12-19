//! Viewer-free GitHub pull request reads through the installed GitHub App (`ReadCache`),
//! normalizing all responses via `orbit-github-pr`.

pub mod observe;
pub mod writes;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::{Method, StatusCode};
use orbit_github_pr::{
    diff::{contains_file, files_patch, is_sha, parse_diff_page_cursor},
    graphql::{GraphQlOperation, installation},
    normalize::{
        self, array, cursor, encode_component, labels, nodes, reactions, state, summary, text,
        trimmed,
    },
    wire::{PullRequestActor, PullRequestLabel, PullRequestState},
};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::read_cache::{Permission, ReadCache};
use super::{BODY_LIMIT, GitHubError, Repository, request_with_accept, send_bounded};
use crate::db::pull_requests::UpsertPullRequest;

/// Raw unified diff response cap (8 MiB, matching Conn's `GitHubRest`).
const DIFF_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Single file expansion cap (1 MiB, matching Conn's `diff_file_contents`).
const FILE_BODY_LIMIT: usize = 1024 * 1024;
/// Short TTL for in-memory PR detail/activity/diff cache entries.
const DETAIL_CACHE_TTL: Duration = Duration::from_secs(45);
/// Maximum cached PR view entries kept in RAM.
const DETAIL_CACHE_MAX: usize = 128;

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
}

/// Bounded short-TTL in-memory cache for expensive viewer-free PR views (detail, activity, diff).
#[derive(Clone, Default)]
pub struct DetailCache {
    entries: Arc<Mutex<HashMap<CacheKey, CacheEntry>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    project_id: i64,
    number: i64,
    view: String,
    qualifier: String,
}

#[derive(Clone)]
struct CacheEntry {
    value: Value,
    expires_at: Instant,
}

impl DetailCache {
    /// Reads a fresh cached view if present.
    pub fn get(&self, project_id: i64, number: i64, view: &str, qualifier: &str) -> Option<Value> {
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let key = CacheKey {
            project_id,
            number,
            view: view.to_owned(),
            qualifier: qualifier.to_owned(),
        };
        if let Some(entry) = map.get(&key) {
            if now < entry.expires_at {
                return Some(entry.value.clone());
            }
            map.remove(&key);
        }
        None
    }

    /// Stores a view value under the short TTL, evicting expired/oldest entries if full.
    pub fn insert(&self, project_id: i64, number: i64, view: &str, qualifier: &str, value: Value) {
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, v| now < v.expires_at);
        if map.len() >= DETAIL_CACHE_MAX
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            CacheKey {
                project_id,
                number,
                view: view.to_owned(),
                qualifier: qualifier.to_owned(),
            },
            CacheEntry {
                value,
                expires_at: now + DETAIL_CACHE_TTL,
            },
        );
    }

    /// Evicts cached views for one PR.
    pub fn invalidate_pr(&self, project_id: i64, number: i64) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|k, _| !(k.project_id == project_id && k.number == number));
    }

    /// Evicts all cached views for one project.
    pub fn invalidate_project(&self, project_id: i64) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|k, _| k.project_id != project_id);
    }

    /// Evicts every cached view (e.g. on installation change).
    pub fn clear(&self) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        map.clear();
    }
}

async fn read_token(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    permission: Permission,
) -> Result<(String, i64), PrReadError> {
    match read_cache
        .token_with_installation(api, repository, permission)
        .await
    {
        Ok(pair) => Ok(pair),
        Err(GitHubError::NotInstalled) if permission == Permission::PullRequests => read_cache
            .token_with_installation(api, repository, Permission::PullRequestsMinimal)
            .await
            .map_err(map_token_error),
        Err(err) => Err(map_token_error(err)),
    }
}

fn map_token_error(error: GitHubError) -> PrReadError {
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

async fn execute_graphql(
    read_cache: &ReadCache,
    api: &str,
    repository: &Repository,
    operation: GraphQlOperation,
    variables: Value,
) -> Result<(Value, i64), PrReadError> {
    let (token, installation_id) =
        read_token(read_cache, api, repository, Permission::PullRequests).await?;
    let body = json!({
        "operationName": operation.name,
        "query": operation.query,
        "variables": variables,
    });
    let req = request_with_accept(Method::POST, api, "/graphql", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .json(&body);
    let answer = send_bounded(req, BODY_LIMIT)
        .await
        .map_err(|_| PrReadError::Unavailable("GitHub GraphQL request failed.".into()))?;

    let status = answer.status();
    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN && parse_rate_limit(answer.headers()).is_some())
    {
        return Err(PrReadError::RateLimited(parse_rate_limit(answer.headers())));
    }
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
    if let Some(errors) = payload.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        let is_rate_limited = errors
            .iter()
            .any(|e| matches!(text(e, "type"), "RATE_LIMITED" | "MAX_NODE_LIMIT_EXCEEDED"));
        if is_rate_limited {
            return Err(PrReadError::RateLimited(parse_rate_limit(answer.headers())));
        }
        let is_not_found = errors.iter().any(|e| text(e, "type") == "NOT_FOUND");
        if is_not_found
            && payload
                .pointer("/data/repository/pullRequest")
                .is_none_or(Value::is_null)
        {
            return Err(PrReadError::NotFound("Pull request not found.".into()));
        }
        if payload.get("data").is_none_or(Value::is_null) {
            return Err(PrReadError::Unavailable(
                "GitHub GraphQL returned errors without data.".into(),
            ));
        }
    }
    let data = payload
        .get("data")
        .cloned()
        .ok_or_else(|| PrReadError::Unavailable("Missing data in GitHub GraphQL answer.".into()))?;
    Ok((data, installation_id))
}

/// Converts a GitHub GraphQL pull request summary node into a [`UpsertPullRequest`].
pub fn parse_summary_node(
    project_id: i64,
    repository_id: i64,
    repository: &str,
    raw: &Value,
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
        checks_state: norm
            .get("checksState")
            .and_then(Value::as_str)
            .map(str::to_owned),
        mergeability: norm
            .get("mergeability")
            .and_then(Value::as_str)
            .map(str::to_owned),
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
    let (data, installation_id) = execute_graphql(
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
    let prs = repo_node.get("pullRequests").unwrap_or(&Value::Null);
    let items = nodes(prs)
        .iter()
        .filter_map(|node| {
            parse_summary_node(
                params.project_id,
                repository_id,
                &canonical_repo,
                node,
                params.now,
            )
        })
        .collect();
    let next_cursor = cursor(prs).as_str().map(str::to_owned);
    Ok(ListSyncPage {
        installation_id,
        repository_id,
        repository: canonical_repo,
        items,
        next_cursor,
    })
}

/// Fetches one authoritative pull request summary using the installation token.
pub async fn fetch_pr_summary(
    read_cache: &ReadCache,
    api: &str,
    project_id: i64,
    repository: &Repository,
    number: i64,
    now: DateTime<Utc>,
) -> Result<(UpsertPullRequest, i64), PrReadError> {
    let vars = json!({
        "owner": repository.owner,
        "name": repository.name,
        "number": number,
    });
    let (data, installation_id) = execute_graphql(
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
    let item = parse_summary_node(project_id, repository_id, &canonical_repo, pr_node, now)
        .ok_or_else(|| PrReadError::Unavailable("Incomplete pull request summary.".into()))?;
    Ok((item, installation_id))
}

/// Fetches viewer-free pull request detail (cached for 45s in `DetailCache`).
pub async fn fetch_pr_detail(
    read_cache: &ReadCache,
    detail_cache: &DetailCache,
    api: &str,
    project_id: i64,
    repository: &Repository,
    number: i64,
) -> Result<Value, PrReadError> {
    if let Some(hit) = detail_cache.get(project_id, number, "detail", "") {
        return Ok(hit);
    }
    let vars = json!({
        "owner": repository.owner,
        "name": repository.name,
        "number": number,
    });
    let (data, _) = execute_graphql(
        read_cache,
        api,
        repository,
        installation::PULL_REQUEST_DETAIL,
        vars,
    )
    .await?;
    let repo = data.get("repository").unwrap_or(&Value::Null);
    let raw = repo
        .get("pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound(format!("Pull request #{number} not found.")))?;

    let contexts = nodes(raw.get("commits").unwrap_or(&Value::Null))
        .first()
        .and_then(|c| c.pointer("/commit/statusCheckRollup/contexts"))
        .map(nodes)
        .unwrap_or(&[]);
    let normalized_checks = normalize::checks(contexts);
    let statuses: Vec<&str> = normalized_checks
        .iter()
        .map(|c| text(c, "status"))
        .collect();
    let checks_state = normalize::rollup(&statuses);

    let mut summary_obj = summary(raw, "github.com");
    if !checks_state.is_null() {
        summary_obj["checksState"] = checks_state;
    }

    let mut reviewers = Vec::new();
    for review in nodes(raw.get("latestReviews").unwrap_or(&Value::Null)) {
        if review.get("isMinimized") == Some(&Value::Bool(true)) {
            continue;
        }
        let actor = normalize::actor(review.get("author"), "github.com");
        if actor.is_null() {
            continue;
        }
        let state_str = match text(review, "state") {
            "APPROVED" => "approved",
            "CHANGES_REQUESTED" => "changes-requested",
            "COMMENTED" => "commented",
            "DISMISSED" => "dismissed",
            _ => "pending",
        };
        reviewers.push(json!({
            "actor": actor,
            "state": state_str,
            "submittedAt": trimmed(review.get("submittedAt")),
        }));
    }
    for req in nodes(raw.get("reviewRequests").unwrap_or(&Value::Null)) {
        if let Some(target) = req.get("requestedReviewer") {
            let login = text(target, "login").trim();
            if !login.is_empty() {
                reviewers.push(json!({
                    "actor": normalize::actor(Some(target), "github.com"),
                    "state": "requested",
                }));
            } else {
                let team_slug = text(target, "combinedSlug").trim();
                let team_slug = if team_slug.is_empty() {
                    text(target, "slug").trim()
                } else {
                    team_slug
                };
                if !team_slug.is_empty() {
                    reviewers.push(json!({
                        "team": {
                            "slug": team_slug,
                            "name": trimmed(target.get("name")),
                            "avatarUrl": trimmed(target.get("avatarUrl")),
                        },
                        "state": "requested",
                    }));
                }
            }
        }
    }

    let mut merge_methods = Vec::new();
    if repo.get("mergeCommitAllowed") == Some(&Value::Bool(true)) {
        merge_methods.push("merge");
    }
    if repo.get("squashMergeAllowed") == Some(&Value::Bool(true)) {
        merge_methods.push("squash");
    }
    if repo.get("rebaseMergeAllowed") == Some(&Value::Bool(true)) {
        merge_methods.push("rebase");
    }

    let detail = json!({
        "summary": summary_obj,
        "headSha": trimmed(raw.get("headRefOid")),
        "baseSha": trimmed(raw.get("baseRefOid")),
        "createdAt": trimmed(raw.get("createdAt")),
        "body": text(raw, "body"),
        "labels": labels(raw.get("labels").unwrap_or(&Value::Null)),
        "reviewers": reviewers,
        "checks": normalized_checks,
        "mergeStateStatus": trimmed(raw.get("mergeStateStatus")),
        "isCrossRepository": raw.get("isCrossRepository") == Some(&Value::Bool(true)),
        "autoMergeEnabled": !raw.get("autoMergeRequest").is_none_or(Value::is_null),
        "autoMergeMethod": raw.pointer("/autoMergeRequest/mergeMethod").and_then(Value::as_str).map(str::to_lowercase),
        "allowedMergeMethods": merge_methods,
        "autoMergeAllowed": repo.get("autoMergeAllowed") == Some(&Value::Bool(true)),
        // Viewer-free installation read: Slice 2 layers viewer permissions on top when `ghu_` is connected.
        "viewerCanAct": false,
        "viewerDidAuthor": false,
        "viewerCanUpdate": false,
        "viewerCanMerge": false,
    });
    detail_cache.insert(project_id, number, "detail", "", detail.clone());
    Ok(detail)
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
    if let Some(hit) = detail_cache.get(project_id, number, "activity", "") {
        return Ok(hit);
    }
    let vars = json!({
        "owner": repository.owner,
        "name": repository.name,
        "number": number,
    });
    let (data, _) = execute_graphql(
        read_cache,
        api,
        repository,
        installation::PULL_REQUEST_ACTIVITY,
        vars,
    )
    .await?;
    let raw = data
        .pointer("/repository/pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrReadError::NotFound(format!("Pull request #{number} not found.")))?;

    let comments: Vec<Value> = nodes(raw.get("comments").unwrap_or(&Value::Null))
        .iter()
        .map(|c| {
            json!({
                "id": c.get("id"),
                "author": normalize::actor(c.get("author"), "github.com"),
                "body": text(c, "body"),
                "createdAt": trimmed(c.get("createdAt")),
                "editedAt": trimmed(c.get("lastEditedAt")),
                "url": trimmed(c.get("url")),
                "reactions": reactions(c, ""),
            })
        })
        .collect();

    let reviews: Vec<Value> = nodes(raw.get("reviews").unwrap_or(&Value::Null))
        .iter()
        .filter(|r| r.get("isMinimized") != Some(&Value::Bool(true)))
        .map(|r| {
            let state_str = match text(r, "state") {
                "APPROVED" => "approved",
                "CHANGES_REQUESTED" => "changes-requested",
                "COMMENTED" => "commented",
                "DISMISSED" => "dismissed",
                _ => "pending",
            };
            json!({
                "id": r.get("id"),
                "author": normalize::actor(r.get("author"), "github.com"),
                "state": state_str,
                "body": text(r, "body"),
                "submittedAt": trimmed(r.get("submittedAt")),
                "editedAt": trimmed(r.get("lastEditedAt")),
                "url": trimmed(r.get("url")),
                "reactions": reactions(r, ""),
            })
        })
        .collect();

    let review_threads: Vec<Value> = nodes(raw.get("reviewThreads").unwrap_or(&Value::Null))
        .iter()
        .filter_map(|t| {
            let loaded = nodes(t.get("comments").unwrap_or(&Value::Null));
            if loaded.is_empty() {
                return None;
            }
            let thread_comments: Vec<Value> = loaded
                .iter()
                .map(|c| {
                    let mut obj = json!({
                        "id": c.get("id"),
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
            let total = t
                .pointer("/comments/totalCount")
                .and_then(Value::as_u64)
                .unwrap_or(thread_comments.len() as u64);
            let side = if text(t, "diffSide").eq_ignore_ascii_case("LEFT") {
                "left"
            } else {
                "right"
            };
            Some(json!({
                "id": t.get("id"),
                "path": trimmed(t.get("path")),
                "line": t.get("line").filter(|l| l.as_u64().is_some_and(|n| n > 0)),
                "side": side,
                "isResolved": t.get("isResolved") == Some(&Value::Bool(true)),
                "isOutdated": t.get("isOutdated") == Some(&Value::Bool(true)),
                "comments": thread_comments,
                "commentCount": total,
            }))
        })
        .collect();

    let commits: Vec<Value> = nodes(raw.get("commits").unwrap_or(&Value::Null))
        .iter()
        .filter_map(|item| {
            let commit = item.get("commit")?;
            let authors: Vec<Value> = nodes(commit.get("authors").unwrap_or(&Value::Null))
                .iter()
                .filter_map(|a| {
                    let user = normalize::actor(a.get("user"), "github.com");
                    if !user.is_null() {
                        Some(user)
                    } else {
                        trimmed(a.get("name"))
                            .as_str()
                            .map(|name| json!({"login": name, "name": name}))
                    }
                })
                .collect();
            Some(json!({
                "oid": text(commit, "oid"),
                "messageHeadline": text(commit, "messageHeadline"),
                "committedDate": trimmed(commit.get("committedDate")),
                "authors": authors,
            }))
        })
        .collect();

    let activity = json!({
        "comments": comments,
        "reviews": reviews,
        "reviewThreads": review_threads,
        "commits": commits,
    });
    detail_cache.insert(project_id, number, "activity", "", activity.clone());
    Ok(activity)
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
    let DiffParams {
        project_id,
        number,
        commit,
        cursor,
    } = params;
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
    let qualifier = format!("c={}&p={page}", commit.unwrap_or(""));
    if let Some(hit) = detail_cache.get(project_id, number, "diff", &qualifier) {
        return Ok(hit);
    }

    let (token, _) = read_token(read_cache, api, repository, Permission::PullRequests).await?;
    let pr_path = format!(
        "/repos/{}/{}/pulls/{number}",
        repository.owner, repository.name
    );

    if commit.is_none() && cursor.is_none() {
        let req = request_with_accept(Method::GET, api, &pr_path, "application/vnd.github.diff")
            .header("Authorization", format!("Bearer {token}"));
        if let Ok(answer) = send_bounded(req, DIFF_BODY_LIMIT).await {
            if answer.successful() {
                if let Ok(patch) = String::from_utf8(answer.body().to_vec()) {
                    let result = json!({"patch": patch, "truncated": false, "nextCursor": null});
                    detail_cache.insert(project_id, number, "diff", &qualifier, result.clone());
                    return Ok(result);
                }
            } else if answer.status() == StatusCode::NOT_FOUND {
                return Err(PrReadError::NotFound(format!(
                    "Pull request #{number} not found."
                )));
            } else if answer.status() == StatusCode::TOO_MANY_REQUESTS
                || (answer.status() == StatusCode::FORBIDDEN
                    && parse_rate_limit(answer.headers()).is_some())
            {
                return Err(PrReadError::RateLimited(parse_rate_limit(answer.headers())));
            }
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
    let answer = send_bounded(req, DIFF_BODY_LIMIT)
        .await
        .map_err(|_| PrReadError::Unavailable("GitHub diff files request failed.".into()))?;
    if answer.status() == StatusCode::NOT_FOUND {
        return Err(PrReadError::NotFound(format!(
            "Pull request #{number} diff not found."
        )));
    }
    if answer.status() == StatusCode::TOO_MANY_REQUESTS
        || (answer.status() == StatusCode::FORBIDDEN
            && parse_rate_limit(answer.headers()).is_some())
    {
        return Err(PrReadError::RateLimited(parse_rate_limit(answer.headers())));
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
    detail_cache.insert(project_id, number, "diff", &qualifier, result.clone());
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
    let (token, _) =
        read_token(read_cache, api, repository, Permission::PullRequestContents).await?;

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
