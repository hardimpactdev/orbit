//! Personal GitHub pull request writes and viewer-overlay reads executed strictly on Hub with
//! the caller's decrypted user token (`ghu_` or personal token). No token ever leaves Hub.

use laravel::http::client::reqwest::{Method, StatusCode};
use orbit_github_pr::{graphql::user::PULL_REQUEST_VIEWER_OVERLAY, normalize::encode_component};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::github::{BODY_LIMIT, Repository, request, request_with_accept, send_bounded};

#[derive(Debug, Clone)]
pub enum PrWriteError {
    Conflict(String),
    Forbidden(String),
    NotFound(String),
    Validation(String),
    Unavailable(String),
}

impl std::fmt::Display for PrWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::Validation(msg)
            | Self::Unavailable(msg) => f.write_str(msg),
        }
    }
}

async fn user_graphql(
    api: &str,
    token: &str,
    query: &str,
    variables: Value,
) -> Result<Value, PrWriteError> {
    let req = request(Method::POST, api, "/graphql")
        .header("Authorization", format!("Bearer {token}"))
        .json(json!({ "query": query, "variables": variables }));
    let answer = send_bounded(req, BODY_LIMIT)
        .await
        .map_err(|_| PrWriteError::Unavailable("GitHub GraphQL request failed.".to_owned()))?;
    map_status_error(
        answer.status(),
        &answer.json::<Value>().unwrap_or(Value::Null),
    )?;
    let body: Value = answer.json().map_err(|_| {
        PrWriteError::Unavailable("GitHub GraphQL returned invalid JSON.".to_owned())
    })?;
    if let Some(errors) = body.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        let msg = errors[0]
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("GitHub GraphQL error");
        let kind = errors[0].get("type").and_then(Value::as_str).unwrap_or("");
        return Err(match kind {
            "NOT_FOUND" => PrWriteError::NotFound(msg.to_owned()),
            "FORBIDDEN" => PrWriteError::Forbidden(msg.to_owned()),
            _ => PrWriteError::Validation(msg.to_owned()),
        });
    }
    body.get("data")
        .cloned()
        .ok_or_else(|| PrWriteError::Unavailable("GitHub GraphQL missing data.".to_owned()))
}

async fn user_rest(
    api: &str,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, PrWriteError> {
    let mut req = request_with_accept(method, api, path, "application/vnd.github+json")
        .header("Authorization", format!("Bearer {token}"));
    if let Some(payload) = body {
        req = req.json(&payload);
    }
    let answer = send_bounded(req, BODY_LIMIT)
        .await
        .map_err(|_| PrWriteError::Unavailable("GitHub REST request failed.".to_owned()))?;
    let parsed = answer.json::<Value>().unwrap_or(Value::Null);
    map_status_error(answer.status(), &parsed)?;
    Ok(parsed)
}

fn map_status_error(status: StatusCode, body: &Value) -> Result<(), PrWriteError> {
    if status.is_success() {
        return Ok(());
    }
    let msg = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("GitHub rejected the request.")
        .to_owned();
    Err(match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => PrWriteError::Forbidden(msg),
        StatusCode::NOT_FOUND => PrWriteError::NotFound(msg),
        StatusCode::CONFLICT => PrWriteError::Conflict(msg),
        StatusCode::UNPROCESSABLE_ENTITY => PrWriteError::Validation(msg),
        _ => PrWriteError::Unavailable(format!("GitHub returned HTTP {status}: {msg}")),
    })
}

/// Fetches the viewer-specific permission overlay (`PULL_REQUEST_VIEWER_OVERLAY`) and merges it
/// onto a viewer-free `detail` JSON payload when the caller has write permission.
pub async fn apply_viewer_overlay(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    detail: &mut Value,
) {
    let data = match user_graphql(
        api,
        token,
        PULL_REQUEST_VIEWER_OVERLAY.query,
        json!({
            "owner": repo.owner,
            "name": repo.name,
            "number": number,
        }),
    )
    .await
    {
        Ok(data) => data,
        Err(err) => {
            tracing::warn!(
                owner = %repo.owner,
                repo = %repo.name,
                number,
                error = %err,
                "PR viewer overlay GraphQL failed; serving read-only detail"
            );
            return;
        }
    };
    merge_viewer_overlay(detail, &data);
}

/// Pure merge of a `PULL_REQUEST_VIEWER_OVERLAY` GraphQL `data` payload onto a canonical flat
/// `PullRequestDetail` JSON object.
pub(crate) fn merge_viewer_overlay(detail: &mut Value, data: &Value) {
    let viewer = data
        .pointer("/viewer/login")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let repo_perm = data
        .pointer("/repository/viewerPermission")
        .and_then(Value::as_str)
        .unwrap_or("READ");
    let can_write_repo = matches!(repo_perm, "WRITE" | "MAINTAIN" | "ADMIN");
    let pr = data.pointer("/repository/pullRequest");
    let viewer_did_author = pr
        .and_then(|p| p.get("viewerDidAuthor"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let viewer_can_update = pr
        .and_then(|p| p.get("viewerCanUpdate"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let viewer_can_update_branch = pr
        .and_then(|p| p.get("viewerCanUpdateBranch"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let state = detail
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("open");
    let is_draft = detail
        .get("isDraft")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut actions: Vec<&'static str> = Vec::new();
    if state == "open" {
        if can_write_repo && !is_draft {
            actions.push("merge");
        }
        if (viewer_did_author || can_write_repo) && is_draft {
            actions.push("ready");
        }
        if (viewer_did_author || can_write_repo) && !is_draft {
            actions.push("draft");
        }
        if viewer_did_author || can_write_repo {
            actions.push("close");
        }
        if viewer_can_update_branch {
            actions.push("update-branch");
        }
    } else if state == "closed" && (viewer_did_author || can_write_repo) {
        actions.push("reopen");
    }
    if state != "open" && can_write_repo {
        actions.push("delete-branch");
    }

    let verdicts: Vec<&'static str> = if viewer_did_author {
        vec!["comment"]
    } else if state == "open" {
        vec!["comment", "approve", "request-changes"]
    } else {
        vec!["comment"]
    };

    if let Some(obj) = detail.as_object_mut() {
        if let Some(login) = viewer {
            obj.insert("viewer".to_owned(), json!(login));
        }
        obj.insert(
            "viewerPermissions".to_owned(),
            json!({
                "actions": actions,
                "comment": true,
                "resolve": can_write_repo || viewer_did_author,
                "verdicts": verdicts,
                "requestReviewers": can_write_repo || viewer_did_author,
                "updateMethods": if viewer_can_update_branch { json!(["merge", "rebase"]) } else { json!([]) },
                "labels": can_write_repo,
                "editChangeRequest": viewer_can_update || viewer_did_author || can_write_repo,
            }),
        );
        if let Some(caps) = obj.get_mut("capabilities").and_then(Value::as_object_mut) {
            caps.insert("comment".to_owned(), json!(true));
            caps.insert("reactions".to_owned(), json!(true));
            caps.insert("deleteBranch".to_owned(), json!(true));
            caps.insert("updateMethods".to_owned(), json!(["merge", "rebase"]));
            caps.insert(
                "actions".to_owned(),
                json!([
                    "merge",
                    "ready",
                    "draft",
                    "close",
                    "reopen",
                    "delete-branch",
                    "update-branch"
                ]),
            );
            caps.insert(
                "review".to_owned(),
                json!({
                    "inlineComment": true,
                    "rangeComment": true,
                    "reply": true,
                    "resolve": true,
                    "verdicts": ["comment", "approve", "request-changes"],
                }),
            );
            caps.insert(
                "edit".to_owned(),
                json!({ "changeRequest": true, "comment": true }),
            );
        }
    }
}

/// Loads a PR's GraphQL node ID, head SHA, and head ref name for ownership & conflict checks.
async fn pr_identity(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
) -> Result<(String, String, String), PrWriteError> {
    const Q: &str = r#"query OrbitPrId($owner: String!, $name: String!, $number: Int!) {
      repository(owner: $owner, name: $name) {
        pullRequest(number: $number) { id headRefOid headRefName }
      }
    }"#;
    let data = user_graphql(
        api,
        token,
        Q,
        json!({ "owner": repo.owner, "name": repo.name, "number": number }),
    )
    .await?;
    let pr = data
        .pointer("/repository/pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| PrWriteError::NotFound(format!("PR #{number} not found.")))?;
    let id = pr
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| PrWriteError::Unavailable("Missing PR node ID.".to_owned()))?
        .to_owned();
    let head_sha = pr
        .get("headRefOid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let head_ref = pr
        .get("headRefName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok((id, head_sha, head_ref))
}

fn check_expected_head(actual: &str, expected: Option<&str>) -> Result<(), PrWriteError> {
    if let Some(exp) = expected.map(str::trim).filter(|s| !s.is_empty())
        && !actual.eq_ignore_ascii_case(exp)
    {
        return Err(PrWriteError::Conflict(format!(
            "PR head commit changed (expected {exp}, actual {actual}). Refresh before retrying."
        )));
    }
    Ok(())
}

/// Executes a pull request lifecycle action (`merge`, `ready`, `draft`, `close`, `reopen`,
/// `delete-branch`, `update-branch`).
pub async fn run_pr_action(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    action: &str,
    merge_method: Option<&str>,
    expected_head: Option<&str>,
) -> Result<Value, PrWriteError> {
    let owner = encode_component(&repo.owner);
    let name = encode_component(&repo.name);
    let (pr_node_id, head_sha, head_ref) = pr_identity(api, token, repo, number).await?;
    match action {
        "merge" => {
            check_expected_head(&head_sha, expected_head)?;
            let method = match merge_method.unwrap_or("squash") {
                "merge" => "merge",
                "rebase" => "rebase",
                "squash" => "squash",
                other => {
                    return Err(PrWriteError::Validation(format!(
                        "Unsupported merge_method '{other}'"
                    )));
                }
            };
            let mut body = json!({ "merge_method": method });
            if !head_sha.is_empty() {
                body["sha"] = json!(head_sha);
            }
            user_rest(
                api,
                token,
                Method::PUT,
                &format!("/repos/{owner}/{name}/pulls/{number}/merge"),
                Some(body),
            )
            .await
        }
        "ready" => {
            const M: &str = r#"mutation OrbitPrReady($id: ID!) {
              markPullRequestReadyForReview(input: { pullRequestId: $id }) {
                pullRequest { id isDraft }
              }
            }"#;
            user_graphql(api, token, M, json!({ "id": pr_node_id })).await
        }
        "draft" => {
            const M: &str = r#"mutation OrbitPrDraft($id: ID!) {
              convertPullRequestToDraft(input: { pullRequestId: $id }) {
                pullRequest { id isDraft }
              }
            }"#;
            user_graphql(api, token, M, json!({ "id": pr_node_id })).await
        }
        "close" => {
            user_rest(
                api,
                token,
                Method::PATCH,
                &format!("/repos/{owner}/{name}/pulls/{number}"),
                Some(json!({ "state": "closed" })),
            )
            .await
        }
        "reopen" => {
            user_rest(
                api,
                token,
                Method::PATCH,
                &format!("/repos/{owner}/{name}/pulls/{number}"),
                Some(json!({ "state": "open" })),
            )
            .await
        }
        "update-branch" => {
            check_expected_head(&head_sha, expected_head)?;
            let mut body = json!({});
            if !head_sha.is_empty() {
                body["expected_head_sha"] = json!(head_sha);
            }
            user_rest(
                api,
                token,
                Method::PUT,
                &format!("/repos/{owner}/{name}/pulls/{number}/update-branch"),
                Some(body),
            )
            .await
        }
        "delete-branch" => {
            if head_ref.is_empty() {
                return Err(PrWriteError::Validation(
                    "Pull request has no head branch to delete.".to_owned(),
                ));
            }
            let encoded_ref = head_ref
                .split('/')
                .map(encode_component)
                .collect::<Vec<_>>()
                .join("/");
            user_rest(
                api,
                token,
                Method::DELETE,
                &format!("/repos/{owner}/{name}/git/refs/heads/{encoded_ref}"),
                None,
            )
            .await?;
            Ok(json!({ "deleted": true, "branch": head_ref }))
        }
        other => Err(PrWriteError::Validation(format!(
            "Unsupported pull request action '{other}'."
        ))),
    }
}

/// Posts a new issue comment on a pull request.
pub async fn add_pr_comment(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    body: &str,
) -> Result<Value, PrWriteError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(PrWriteError::Validation(
            "Comment body cannot be empty.".to_owned(),
        ));
    }
    let owner = encode_component(&repo.owner);
    let name = encode_component(&repo.name);
    user_rest(
        api,
        token,
        Method::POST,
        &format!("/repos/{owner}/{name}/issues/{number}/comments"),
        Some(json!({ "body": trimmed })),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineReviewCommentInput {
    pub path: String,
    pub body: String,
    pub line: Option<i64>,
    pub side: Option<String>,
    pub start_line: Option<i64>,
    pub start_side: Option<String>,
}

/// Submits a pull request review (`comment`, `approve`, `request-changes`) with optional explicit
/// `commit_id` and inline comments.
#[allow(clippy::too_many_arguments)]
pub async fn submit_pr_review(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    verdict: &str,
    body: &str,
    commit_id: Option<&str>,
    comments: &[InlineReviewCommentInput],
) -> Result<Value, PrWriteError> {
    let event = match verdict.to_ascii_lowercase().as_str() {
        "approve" => "APPROVE",
        "request-changes" | "request_changes" => "REQUEST_CHANGES",
        "comment" => "COMMENT",
        other => {
            return Err(PrWriteError::Validation(format!(
                "Unsupported review verdict '{other}'."
            )));
        }
    };
    let owner = encode_component(&repo.owner);
    let name = encode_component(&repo.name);
    let mut payload = json!({
        "event": event,
        "body": body,
    });
    if let Some(sha) = commit_id.map(str::trim).filter(|s| !s.is_empty()) {
        payload["commit_id"] = json!(sha);
    }
    if !comments.is_empty() {
        let mut mapped = Vec::with_capacity(comments.len());
        for c in comments {
            let mut item = json!({
                "path": c.path,
                "body": c.body,
            });
            if let Some(line) = c.line {
                item["line"] = json!(line);
            }
            if let Some(side) = c.side.as_deref() {
                item["side"] = json!(side.to_ascii_uppercase());
            }
            if let Some(start_line) = c.start_line {
                item["start_line"] = json!(start_line);
            }
            if let Some(start_side) = c.start_side.as_deref() {
                item["start_side"] = json!(start_side.to_ascii_uppercase());
            }
            mapped.push(item);
        }
        payload["comments"] = Value::Array(mapped);
    }
    user_rest(
        api,
        token,
        Method::POST,
        &format!("/repos/{owner}/{name}/pulls/{number}/reviews"),
        Some(payload),
    )
    .await
}

/// Verifies that `thread_id` belongs to `repo#number` before mutating it (prevents cross-PR
/// thread IDOR).
async fn verify_thread_belongs_to_pr(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    thread_id: &str,
) -> Result<(), PrWriteError> {
    const Q: &str = r#"query OrbitVerifyThread($id: ID!) {
      node(id: $id) {
        ... on PullRequestReviewThread {
          pullRequest {
            number
            repository { nameWithOwner }
          }
        }
      }
    }"#;
    let data = user_graphql(api, token, Q, json!({ "id": thread_id })).await?;
    let actual_num = data
        .pointer("/node/pullRequest/number")
        .and_then(Value::as_i64);
    let actual_repo = data
        .pointer("/node/pullRequest/repository/nameWithOwner")
        .and_then(Value::as_str);
    let expected_repo = format!("{}/{}", repo.owner, repo.name);
    if actual_num != Some(number)
        || !actual_repo.is_some_and(|r| r.eq_ignore_ascii_case(&expected_repo))
    {
        return Err(PrWriteError::Forbidden(
            "Review thread does not belong to this pull request.".to_owned(),
        ));
    }
    Ok(())
}

/// Replies to a review thread after verifying it belongs to `repo#number`.
pub async fn reply_review_thread(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    thread_id: &str,
    body: &str,
) -> Result<Value, PrWriteError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(PrWriteError::Validation(
            "Reply body cannot be empty.".to_owned(),
        ));
    }
    verify_thread_belongs_to_pr(api, token, repo, number, thread_id).await?;
    const M: &str = r#"mutation OrbitReplyThread($threadId: ID!, $body: String!) {
      addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $threadId, body: $body }) {
        comment { id body createdAt }
      }
    }"#;
    user_graphql(
        api,
        token,
        M,
        json!({ "threadId": thread_id, "body": trimmed }),
    )
    .await
}

/// Resolves or unresolves a review thread after verifying it belongs to `repo#number`.
pub async fn resolve_review_thread(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    thread_id: &str,
    resolved: bool,
) -> Result<Value, PrWriteError> {
    verify_thread_belongs_to_pr(api, token, repo, number, thread_id).await?;
    let mutation = if resolved {
        r#"mutation OrbitResolveThread($threadId: ID!) {
          resolveReviewThread(input: { threadId: $threadId }) {
            thread { id isResolved }
          }
        }"#
    } else {
        r#"mutation OrbitUnresolveThread($threadId: ID!) {
          unresolveReviewThread(input: { threadId: $threadId }) {
            thread { id isResolved }
          }
        }"#
    };
    user_graphql(api, token, mutation, json!({ "threadId": thread_id })).await
}

fn graphql_reaction_content(content: &str) -> Result<&'static str, PrWriteError> {
    match content {
        "thumbs-up" | "+1" | "THUMBS_UP" => Ok("THUMBS_UP"),
        "thumbs-down" | "-1" | "THUMBS_DOWN" => Ok("THUMBS_DOWN"),
        "laugh" | "LAUGH" => Ok("LAUGH"),
        "hooray" | "HOORAY" => Ok("HOORAY"),
        "confused" | "CONFUSED" => Ok("CONFUSED"),
        "heart" | "HEART" => Ok("HEART"),
        "rocket" | "ROCKET" => Ok("ROCKET"),
        "eyes" | "EYES" => Ok("EYES"),
        other => Err(PrWriteError::Validation(format!(
            "Unsupported reaction content '{other}'."
        ))),
    }
}

/// Adds or removes a reaction on the PR itself or one of its comments.
pub async fn toggle_reaction(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> Result<Value, PrWriteError> {
    let gql_content = graphql_reaction_content(content)?;
    let target_id = match subject_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_owned(),
        None => pr_identity(api, token, repo, number).await?.0,
    };
    let mutation = if reacted {
        r#"mutation OrbitAddReaction($subjectId: ID!, $content: ReactionContent!) {
          addReaction(input: { subjectId: $subjectId, content: $content }) {
            reaction { content }
          }
        }"#
    } else {
        r#"mutation OrbitRemoveReaction($subjectId: ID!, $content: ReactionContent!) {
          removeReaction(input: { subjectId: $subjectId, content: $content }) {
            reaction { content }
          }
        }"#
    };
    user_graphql(
        api,
        token,
        mutation,
        json!({ "subjectId": target_id, "content": gql_content }),
    )
    .await
}

/// Edits a PR's title/body, or edits a PR comment.
pub async fn edit_pr_or_comment(
    api: &str,
    token: &str,
    repo: &Repository,
    number: i64,
    title: Option<&str>,
    body: Option<&str>,
    comment_id: Option<&str>,
) -> Result<Value, PrWriteError> {
    if let Some(cid) = comment_id.map(str::trim).filter(|s| !s.is_empty()) {
        let new_body = body
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrWriteError::Validation("body is required to edit a comment.".to_owned())
            })?;
        const M: &str = r#"mutation OrbitEditComment($id: ID!, $body: String!) {
          updateIssueComment(input: { id: $id, body: $body }) {
            issueComment { id body updatedAt }
          }
        }"#;
        return user_graphql(api, token, M, json!({ "id": cid, "body": new_body })).await;
    }

    let owner = encode_component(&repo.owner);
    let name = encode_component(&repo.name);
    let mut patch = serde_json::Map::new();
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        patch.insert("title".to_owned(), json!(t));
    }
    if let Some(b) = body {
        patch.insert("body".to_owned(), json!(b));
    }
    if patch.is_empty() {
        return Err(PrWriteError::Validation(
            "Provide title or body to edit the pull request.".to_owned(),
        ));
    }
    user_rest(
        api,
        token,
        Method::PATCH,
        &format!("/repos/{owner}/{name}/pulls/{number}"),
        Some(Value::Object(patch)),
    )
    .await
}
