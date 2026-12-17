//! Hub Pull Requests HTTP read API (`pull-request:list`, `pull-request:lookup`, `pull-request:show`,
//! `pull-request:refresh`) backed by `pr_sources` / `pull_requests` + `PrObserver` + `ReadCache`.

use axum::{
    Json,
    extract::{Path, Query},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_github_pr::wire::{
    HubPullRequestListResponse, HubPullRequestLookupResponse, HubPullRequestRefreshResponse,
    HubPullRequestViewResponse,
};
use serde::Deserialize;
use serde_json::json;

use super::{Api, ApiError, ApiResult, data};
use crate::AppState;
use crate::db::{
    projects,
    pull_requests::{self as store, ListFilter, PrSource, SourceState},
};
use crate::github::{
    Repository,
    pull_requests::{
        DiffParams, FileContentsParams, PrReadError, fetch_pr_activity, fetch_pr_detail,
        fetch_pr_diff, fetch_pr_file_contents, fetch_pr_summary, observe::PrObserver,
    },
    read_cache::ReadCache,
    token::project_repository,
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
        PrReadError::Unavailable(msg) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "github.unavailable", msg)
        }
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

async fn list(Query(query): Query<ListQuery>) -> ApiResult {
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
    let page = store::list_pull_requests(&filter).await?;
    let sync = store::sync_summary().await?;
    let payload = HubPullRequestListResponse {
        entries: page.entries,
        truncated: page.truncated,
        next_cursor: page.next_cursor,
        viewer_login: None,
        can_write: false,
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

    if let Some(entry) = store::find_by_repository_and_number(&canonical, query.number).await? {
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

    store::upsert_source(&PrSource {
        project_id,
        installation_id,
        repository_id: item.repository_id,
        repository: item.repository.clone(),
        state: SourceState::Current,
        retry_after: None,
        last_reconciled_at: None,
        degraded_reason: None,
        updated_at: now,
    })
    .await?;
    store::upsert_pr(&item).await?;

    let entry = store::find_by_repository_and_number(&item.repository, item.number)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Pull request could not be resolved after sync.",
            )
        })?;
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
    let repo = project_repository(&project).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "source.github_app_required",
            "The Project does not use a GitHub App repository.",
        )
    })?;
    let view = query.view.as_deref().unwrap_or("detail");
    let api = state.github_api.as_ref();
    let detail_cache = observer.detail_cache();

    let payload = match view {
        "detail" => fetch_pr_detail(&read_cache, detail_cache, api, project.id, &repo, number)
            .await
            .map_err(map_pr_error)?,
        "activity" => fetch_pr_activity(&read_cache, detail_cache, api, project.id, &repo, number)
            .await
            .map_err(map_pr_error)?,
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
        .map_err(map_pr_error)?,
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
        .map_err(map_pr_error)?,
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

    Ok(data(HubPullRequestViewResponse {
        project_slug: project.slug,
        project_id: project.id.to_string(),
        host: "github.com".to_owned(),
        repository: format!("{}/{}", repo.owner, repo.name),
        number,
        view: view.to_owned(),
        can_write: false,
        data: payload,
    }))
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
            observer.detail_cache().invalidate_pr(project.id, num);
            if let Some(src) = store::list_sources()
                .await?
                .into_iter()
                .find(|s| s.project_id == project.id)
            {
                observer.hint_pr(src.repository_id, num);
            } else {
                observer.refresh_project(project.id);
            }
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
mod tests;
