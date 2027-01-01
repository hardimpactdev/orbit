//! Hub Pull Requests HTTP read API (`pull-request:list`, `pull-request:lookup`, `pull-request:show`,
//! `pull-request:refresh`) backed by `pr_sources` / `pull_requests` + `PrObserver` + `ReadCache`.

use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_extension::task_pull_requests::{PullRequestRef, TaskPullRequests};
use orbit_github_pr::wire::{
    HubPullRequestEntry, HubPullRequestListResponse, HubPullRequestLookupResponse,
    HubPullRequestRefreshResponse, HubPullRequestViewResponse, PullRequestTask,
};
use orbit_hub_core::access::Caller;
use serde::Deserialize;
use serde_json::json;

use super::{Api, ApiError, ApiResult, data, github_oauth::caller_profile_id};
use crate::AppState;
use crate::db::{
    github_auth, projects,
    pull_requests::{self as store, ListFilter, PrSource, SourceState},
};
use crate::github::{
    Repository,
    pull_requests::{
        DiffParams, FileContentsParams, PrReadError, apply_viewer_login_to_activity,
        fetch_pr_activity, fetch_pr_detail, fetch_pr_diff, fetch_pr_file_contents,
        fetch_pr_summary,
        observe::PrObserver,
        writes::{self, InlineReviewCommentInput, PrWriteError},
    },
    read_cache::ReadCache,
    token::project_repository,
    user_auth::{UserAuthError, resolve_user_token},
};

pub fn routes(route: &mut Api<'_>) {
    route.get("pull-request:list", "/pull-requests", list);
    route.get("pull-request:lookup", "/pull-requests/lookup", lookup);
    route.post("pull-request:refresh", "/pull-requests/refresh", refresh);
    route.get(
        "pull-request:show",
        "/pull-requests/{project}/{number}",
        show,
    );
    route.post(
        "pull-request:action",
        "/pull-requests/{project}/{number}/actions",
        pr_action,
    );
    route.post(
        "pull-request:comment",
        "/pull-requests/{project}/{number}/comment",
        pr_comment,
    );
    route.post(
        "pull-request:review",
        "/pull-requests/{project}/{number}/review",
        pr_review,
    );
    route.post(
        "pull-request:reply",
        "/pull-requests/{project}/{number}/reply",
        pr_reply,
    );
    route.post(
        "pull-request:resolution",
        "/pull-requests/{project}/{number}/resolution",
        pr_resolution,
    );
    route.post(
        "pull-request:reaction",
        "/pull-requests/{project}/{number}/reaction",
        pr_reaction,
    );
    route.post(
        "pull-request:edit",
        "/pull-requests/{project}/{number}/edit",
        pr_edit,
    );
}

fn map_write_error(error: PrWriteError) -> ApiError {
    match error {
        PrWriteError::Conflict(msg) => ApiError::new(StatusCode::CONFLICT, "github.conflict", msg),
        PrWriteError::QueueOnly => ApiError::new(
            StatusCode::CONFLICT,
            "pull_request.merge_queue_required",
            PrWriteError::QueueOnly.to_string(),
        ),
        PrWriteError::Forbidden(msg) => {
            ApiError::new(StatusCode::FORBIDDEN, "github.forbidden", msg)
        }
        PrWriteError::NotFound(msg) => ApiError::new(StatusCode::NOT_FOUND, "not_found", msg),
        PrWriteError::Validation(msg) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed", msg)
        }
        PrWriteError::Unavailable(msg) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "github.unavailable", msg)
        }
    }
}

fn map_user_auth_error(error: UserAuthError) -> ApiError {
    match error {
        UserAuthError::NotConfigured(msg) => {
            ApiError::new(StatusCode::CONFLICT, "github.oauth_unconfigured", msg)
        }
        UserAuthError::NotConnected(msg) => {
            ApiError::new(StatusCode::UNAUTHORIZED, "github.auth_required", msg)
        }
        UserAuthError::ReconnectRequired(msg) => {
            ApiError::new(StatusCode::UNAUTHORIZED, "github.reconnect_required", msg)
        }
        UserAuthError::InvalidToken(msg) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "github.invalid_auth", msg)
        }
        UserAuthError::Unavailable(msg) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "github.unavailable", msg)
        }
    }
}

fn github_repo_for_project(
    project: &projects::Project,
    prefer_personal: bool,
) -> Option<Repository> {
    if !prefer_personal {
        return project_repository(project);
    }
    if let Some(repo) = project_repository(project) {
        return Some(repo);
    }
    let identity = project.repository_identity.as_deref()?;
    let rest = identity.strip_prefix("github.com/")?;
    Repository::parse(rest).ok()
}

async fn caller_viewer_summary(caller: Option<&Caller>) -> ApiResult<(Option<String>, bool, i64)> {
    let Some(caller) = caller else {
        return Ok((None, false, 0));
    };
    let profile_id = caller_profile_id(caller).await?;
    let user = github_auth::get_user_token(profile_id).await?;
    let personal = github_auth::get_personal_token(profile_id).await?;
    let login = user
        .as_ref()
        .map(|u| u.github_login.clone())
        .or_else(|| personal.as_ref().map(|p| p.github_login.clone()));
    let can_write = login.is_some() && github_auth::node_can_write_github(&caller.node).await?;
    Ok((login, can_write, profile_id))
}

fn map_pr_error(error: PrReadError) -> ApiError {
    match error {
        PrReadError::NotAuthorized(msg) => {
            ApiError::new(StatusCode::FORBIDDEN, "source.github_app_denied", msg)
        }
        PrReadError::NotFound(msg) => ApiError::new(StatusCode::NOT_FOUND, "not_found", msg),
        PrReadError::Invalid(msg) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed", msg)
        }
        PrReadError::RateLimited(_) => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "github.rate_limited",
            "GitHub API rate limit reached; retry shortly.",
        ),
        PrReadError::Unavailable(msg) | PrReadError::MergeQueue(msg) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "github.unavailable", msg)
        }
    }
}

/// Names the Orbit task that published each entry, in one read for all of them. The core cannot read the Tasks tables:
/// without the extension, or when its read fails, the entries stay as they are.
async fn link_tasks(entries: &mut [HubPullRequestEntry]) {
    let Ok(tasks) = laravel::resolve::<dyn TaskPullRequests>().await else {
        return;
    };
    let pulls = entries
        .iter()
        .map(|entry| PullRequestRef {
            project: entry.project_id.parse().unwrap_or_default(),
            url: entry.url.clone(),
        })
        .collect();
    match tasks.published_by(pulls).await {
        Ok(published) => {
            for (entry, task) in entries.iter_mut().zip(published) {
                entry.task = task.map(|task| PullRequestTask {
                    id: task.id,
                    number: task.number,
                    project_code: task.project_code,
                    tokens: task.tokens,
                });
            }
        }
        Err(error) => tracing::warn!(
            code = error.code,
            "Tasks could not name the tasks of listed pull requests"
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    state: Option<String>,
    project: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(caller: Option<Extension<Caller>>, Query(query): Query<ListQuery>) -> ApiResult {
    if let Some(ref st) = query.state
        && !matches!(st.as_str(), "open" | "closed" | "merged" | "all")
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "state must be one of open, closed, merged, or all",
        ));
    }
    let filter = ListFilter {
        state: query.state,
        project: query.project,
        query: query.q,
        limit: query.limit.unwrap_or(50),
        cursor: query.cursor,
    };
    let mut page = store::list_pull_requests(&filter).await?;
    link_tasks(&mut page.entries).await;
    let sync = store::sync_summary().await?;
    let (viewer_login, can_write, _) =
        caller_viewer_summary(caller.as_ref().map(|Extension(c)| c)).await?;
    if let Some(ref login) = viewer_login {
        for entry in &mut page.entries {
            entry.viewer_review_requested = entry
                .requested_reviewers
                .iter()
                .any(|reviewer| reviewer.eq_ignore_ascii_case(login));
        }
    }
    let payload = HubPullRequestListResponse {
        entries: page.entries,
        truncated: page.truncated,
        next_cursor: page.next_cursor,
        viewer_login,
        can_write,
        sync,
    };
    Ok(data(payload))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupQuery {
    repository: String,
    number: i64,
    #[serde(default)]
    host: Option<String>,
}

async fn lookup(
    state: Inject<AppState>,
    read_cache: Inject<ReadCache>,
    Query(query): Query<LookupQuery>,
) -> ApiResult {
    if query.number < 1 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "number must be a positive integer",
        ));
    }
    if let Some(ref host) = query.host
        && !host.trim().is_empty()
        && !host.trim().eq_ignore_ascii_case("github.com")
    {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "Only github.com repositories are tracked by Orbit Hub.",
        ));
    }
    let repo = Repository::parse(query.repository.trim()).map_err(|_| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "repository must be owner/name",
        )
    })?;
    let canonical = format!("{}/{}", repo.owner, repo.name);

    if let Some(mut entry) = store::find_by_repository_and_number(&canonical, query.number).await? {
        // Unlike the list, the answer has no notice that its merge queue facts are missing or old.
        let project_id = entry.project_id.parse().unwrap_or_default();
        if let Some(error) = store::queue_error(project_id, entry.number).await? {
            return Err(map_pr_error(PrReadError::MergeQueue(error)));
        }
        link_tasks(std::slice::from_mut(&mut entry)).await;
        return Ok(data(HubPullRequestLookupResponse { entry }));
    }

    // Older closed/merged PR not in the recent projection: resolve its Orbit Project & fetch on demand.
    let identity = format!("github.com/{}/{}", repo.owner, repo.name);
    let project_ids = projects::github_app_projects(&identity).await?;
    let Some(&project_id) = project_ids.first() else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Repository {canonical} is not tracked by any Orbit Project."),
        ));
    };

    let now = Utc::now();
    let (item, installation_id) = fetch_pr_summary(
        &read_cache,
        state.github_api.as_ref(),
        project_id,
        &repo,
        query.number,
        now,
    )
    .await
    .map_err(map_pr_error)?;
    // Nothing older is known to answer with, and a stored row would hide the failure from the next lookup.
    if let Some(error) = item.queue_error {
        return Err(map_pr_error(PrReadError::MergeQueue(error)));
    }

    let source = PrSource {
        project_id,
        installation_id,
        repository_id: item.repository_id,
        repository: item.repository.clone(),
        state: SourceState::Current,
        retry_after: None,
        last_reconciled_at: None,
        degraded_reason: None,
        updated_at: now,
    };
    // A Project that got another repository meanwhile has no place for it.
    if store::upsert_source(&source, &identity).await? {
        store::upsert_pr(&item).await?;
    }

    let mut entry = store::find_by_repository_and_number(&item.repository, item.number)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Pull request could not be resolved after sync.",
            )
        })?;
    link_tasks(std::slice::from_mut(&mut entry)).await;
    Ok(data(HubPullRequestLookupResponse { entry }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowQuery {
    view: Option<String>,
    commit: Option<String>,
    cursor: Option<String>,
    old_path: Option<String>,
    new_path: Option<String>,
    change_type: Option<String>,
}

async fn show(
    state: Inject<AppState>,
    read_cache: Inject<ReadCache>,
    observer: Inject<PrObserver>,
    caller: Option<Extension<Caller>>,
    Path((project_slug, number)): Path<(String, i64)>,
    Query(query): Query<ShowQuery>,
) -> ApiResult {
    if number < 1 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "number must be a positive integer",
        ));
    }
    let project = projects::get_project(&project_slug).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Project '{project_slug}' not found."),
        )
    })?;
    let prefer_personal = projects::project_pr_actor(project.id).await? == "personal";
    let repo = github_repo_for_project(&project, prefer_personal).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "source.github_app_required",
            "The Project does not have a GitHub repository.",
        )
    })?;
    let view = query.view.as_deref().unwrap_or("detail");
    let api = state.github_api.as_ref();
    let detail_cache = observer.detail_cache();

    // A reader that a rate limit turned away is woken once the limit ends.
    let refused = |error: PrReadError| {
        if let PrReadError::RateLimited(retry_at) = error {
            observer.wake_readers(retry_at);
        }
        map_pr_error(error)
    };

    let mut payload = match view {
        "detail" => fetch_pr_detail(&read_cache, detail_cache, api, project.id, &repo, number)
            .await
            .map_err(refused)?,
        "activity" => fetch_pr_activity(&read_cache, detail_cache, api, project.id, &repo, number)
            .await
            .map_err(refused)?,
        "diff" => fetch_pr_diff(
            &read_cache,
            detail_cache,
            api,
            &repo,
            DiffParams {
                project_id: project.id,
                number,
                commit: query.commit.as_deref(),
                cursor: query.cursor.as_deref(),
            },
        )
        .await
        .map_err(refused)?,
        "file_contents" => fetch_pr_file_contents(
            &read_cache,
            api,
            &repo,
            FileContentsParams {
                number,
                old_path: query.old_path.as_deref().unwrap_or(""),
                new_path: query.new_path.as_deref().unwrap_or(""),
                change_type: query.change_type.as_deref().unwrap_or("modified"),
                commit: query.commit.as_deref(),
            },
        )
        .await
        .map_err(refused)?,
        other => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                format!(
                    "Unsupported view '{other}'. Use detail, activity, diff, or file_contents."
                ),
            ));
        }
    };

    if view == "detail"
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("projectId".to_owned(), json!(project.id.to_string()));
        obj.insert("projectTitle".to_owned(), json!(project.name));
        obj.insert(
            "workspaceRoot".to_owned(),
            json!(project.root.as_deref().unwrap_or("")),
        );
    }

    let (viewer_login, can_write, profile_id) =
        caller_viewer_summary(caller.as_ref().map(|Extension(c)| c)).await?;
    if view == "activity"
        && let Some(ref login) = viewer_login
    {
        apply_viewer_login_to_activity(&mut payload, login);
    }
    if can_write
        && matches!(view, "detail" | "activity")
        && let Ok(resolved) =
            resolve_user_token(&state.locks, api, profile_id, prefer_personal, Utc::now()).await
    {
        let viewer = writes::ViewerRead {
            cache: detail_cache,
            api,
            token: &resolved.token,
            project_id: project.id,
            repository: &repo,
            number,
        };
        if view == "detail" {
            writes::apply_viewer_overlay(&viewer, &mut payload).await
        } else {
            writes::apply_activity_viewer_overlay(&viewer, &mut payload).await
        }
        .map_err(refused)?;
    }

    Ok(data(HubPullRequestViewResponse {
        project_slug: project.slug,
        project_id: project.id.to_string(),
        host: "github.com".to_owned(),
        repository: format!("{}/{}", repo.owner, repo.name),
        number,
        view: view.to_owned(),
        can_write,
        data: payload,
    }))
}

async fn authorize_write(
    state: &AppState,
    caller: &Caller,
    project_slug: &str,
    number: i64,
) -> ApiResult<(projects::Project, Repository, String)> {
    if number < 1 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "number must be a positive integer",
        ));
    }
    if !github_auth::node_can_write_github(&caller.node).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "github.write_denied",
            format!(
                "Device '{}' is not authorized for personal GitHub writes. Grant can_write_github on Hub first.",
                caller.node
            ),
        ));
    }
    let project = projects::get_project(project_slug).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Project '{project_slug}' not found."),
        )
    })?;
    let prefer_personal = projects::project_pr_actor(project.id).await? == "personal";
    let repo = github_repo_for_project(&project, prefer_personal).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "source.github_app_required",
            "The Project does not have a GitHub repository.",
        )
    })?;
    let profile_id = caller_profile_id(caller).await?;
    let resolved = resolve_user_token(
        &state.locks,
        state.github_api.as_ref(),
        profile_id,
        prefer_personal,
        Utc::now(),
    )
    .await
    .map_err(map_user_auth_error)?;
    Ok((project, repo, resolved.token))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActionBody {
    action: String,
    merge_method: Option<String>,
    expected_head: Option<String>,
}

async fn pr_action(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<ActionBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::run_pr_action(
        state.github_api.as_ref(),
        &token,
        &repo,
        number,
        body.action.trim(),
        body.merge_method.as_deref(),
        body.expected_head.as_deref(),
    )
    .await
    .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentBody {
    body: String,
}

async fn pr_comment(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<CommentBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::add_pr_comment(state.github_api.as_ref(), &token, &repo, number, &body.body)
        .await
        .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewBody {
    verdict: String,
    #[serde(default)]
    body: String,
    commit_id: Option<String>,
    #[serde(default)]
    comments: Vec<InlineReviewCommentInput>,
}

async fn pr_review(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<ReviewBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::submit_pr_review(
        state.github_api.as_ref(),
        &token,
        &repo,
        number,
        &body.verdict,
        &body.body,
        body.commit_id.as_deref(),
        &body.comments,
    )
    .await
    .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReplyBody {
    thread_id: String,
    body: String,
}

async fn pr_reply(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<ReplyBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::reply_review_thread(
        state.github_api.as_ref(),
        &token,
        &repo,
        number,
        body.thread_id.trim(),
        &body.body,
    )
    .await
    .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolutionBody {
    thread_id: String,
    resolved: bool,
}

async fn pr_resolution(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<ResolutionBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::resolve_review_thread(
        state.github_api.as_ref(),
        &token,
        &repo,
        number,
        body.thread_id.trim(),
        body.resolved,
    )
    .await
    .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReactionBody {
    subject_id: Option<String>,
    content: String,
    reacted: bool,
}

async fn pr_reaction(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<ReactionBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::toggle_reaction(
        state.github_api.as_ref(),
        &token,
        &repo,
        number,
        body.subject_id.as_deref(),
        body.content.trim(),
        body.reacted,
    )
    .await
    .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EditBody {
    title: Option<String>,
    body: Option<String>,
    comment_id: Option<String>,
}

async fn pr_edit(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    Path((project_slug, number)): Path<(String, i64)>,
    Json(body): Json<EditBody>,
) -> ApiResult {
    let (project, repo, token) = authorize_write(&state, &caller, &project_slug, number).await?;
    let res = writes::edit_pr_or_comment(
        state.github_api.as_ref(),
        &token,
        &repo,
        number,
        body.title.as_deref(),
        body.body.as_deref(),
        body.comment_id.as_deref(),
    )
    .await
    .map_err(map_write_error)?;
    observer.refresh_pr(project.id, number);
    Ok(data(res))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshBody {
    project: Option<String>,
    number: Option<i64>,
}

async fn refresh(
    observer: Inject<PrObserver>,
    body: Option<Json<RefreshBody>>,
) -> ApiResult<Response> {
    let req = body.map(|Json(v)| v).unwrap_or_default();
    if let Some(slug) = req
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let project = projects::get_project(slug).await?.ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("Project '{slug}' not found."),
            )
        })?;
        if let Some(num) = req.number {
            if num < 1 {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "number must be positive",
                ));
            }
            observer.refresh_pr(project.id, num);
        } else {
            observer.refresh_project(project.id);
        }
    } else {
        observer.detail_cache().clear();
        observer.refresh_all();
    }
    let sync = store::sync_summary().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "data": HubPullRequestRefreshResponse { queued: true, sync }
        })),
    )
        .into_response())
}

#[cfg(test)]
#[path = "pull_requests_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "pull_requests_route_tests.rs"]
mod route_tests;
