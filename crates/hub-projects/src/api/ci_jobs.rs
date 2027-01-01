//! `GET /api/v1/ci/jobs` (`ci:jobs`, chart `docs/flows/ci/jobs.mmd`): the GitHub Actions jobs of the last 30 days by name,
//! from the Hub's own records. It asks GitHub nothing and says when GitHub last answered.

use axum::{
    Extension, Json,
    extract::{Query, rejection::QueryRejection},
};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use orbit_hub_core::{
    access::Caller,
    db::actions::{self as adb, JobFilter, JobPlace, ListedJob, Status},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, ci_repositories, decode_cursor, encode_cursor};
use crate::AppState;

/// The most jobs of one page, and how many it has unless asked for fewer.
const PAGE: usize = 50;

/// The results GitHub gives a job, as the Hub stores them (`github/actions/observe.rs`, `conclusion`).
const RESULTS: [&str; 10] = [
    "success",
    "failure",
    "neutral",
    "cancelled",
    "skipped",
    "timed_out",
    "action_required",
    "startup_failure",
    "stale",
    "unknown",
];

pub fn routes(route: &mut super::Api<'_>) {
    route.get("ci:jobs", "/ci/jobs", list);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    limit: Option<usize>,
    cursor: Option<String>,
    state: Option<String>,
    result: Option<String>,
    repository: Option<String>,
    workflow: Option<String>,
    runner: Option<String>,
    created_from: Option<String>,
    created_before: Option<String>,
}

fn time(field: &'static str, value: Option<&str>) -> ApiResult<Option<DateTime<Utc>>> {
    let parse = |value| DateTime::parse_from_rfc3339(value).map(|at| at.with_timezone(&Utc));
    value.map(parse).transpose().map_err(|_| {
        ApiError::validation(
            field,
            format!("{field} must be a time such as 2027-01-01T00:00:00Z"),
        )
    })
}

/// Where the page before ended.
fn place(cursor: &str) -> ApiResult<JobPlace> {
    let position = decode_cursor(cursor)?;
    let parse = || {
        let (at, job_id) = position.split_once(' ')?;
        Some(JobPlace {
            created_at: DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&Utc),
            job_id: job_id.parse().ok().filter(|id| *id > 0)?,
        })
    };
    parse().ok_or_else(|| ApiError::validation("cursor", "invalid cursor"))
}

async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    ask: Result<Query<Ask>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(ask) = ask.map_err(|error| {
        ApiError::validation("query", format!("invalid query: {}", error.body_text()))
    })?;
    let limit = match ask.limit.unwrap_or(PAGE) {
        limit @ 1..=PAGE => limit,
        _ => {
            return Err(ApiError::validation(
                "limit",
                format!("limit must be between 1 and {PAGE}"),
            ));
        }
    };
    let status = ask.state.as_deref().map(|state| {
        Status::parse(state).ok_or_else(|| {
            ApiError::validation("state", "state must be queued, in_progress or completed")
        })
    });
    let status = status.transpose()?;
    if let Some(result) = ask.result.as_deref()
        && !RESULTS.contains(&result)
    {
        return Err(ApiError::validation(
            "result",
            format!("result must be one of {}", RESULTS.join(", ")),
        ));
    }
    // Later than any job when no time is given.
    let now = Utc::now();
    let kept = now - adb::RETENTION;
    let from = time("created_from", ask.created_from.as_deref())?.map_or(kept, |at| at.max(kept));
    let before = time("created_before", ask.created_before.as_deref())?;
    let before = JobPlace {
        created_at: before.unwrap_or(now + adb::RETENTION),
        job_id: 0,
    };
    let after = ask.cursor.as_deref().map(place).transpose()?;
    // A cursor beyond the end of the time asked for does not widen it.
    let after = after.map_or(before, |after| {
        if (after.created_at, after.job_id) < (before.created_at, before.job_id) {
            after
        } else {
            before
        }
    });

    let mut reached = ci_repositories::reached(&state, &caller).await?;
    if let Some(wanted) = &ask.repository {
        reached.repositories.retain(|one| {
            let name = one.name.as_deref();
            name.is_some_and(|name| name.eq_ignore_ascii_case(wanted))
        });
        if reached.repositories.is_empty() {
            // The same for one that is not observed: the answer tells nobody what there is, and is no empty list.
            return Err(ApiError::validation(
                "repository",
                "repository must be the owner/name of an observed repository that you can read",
            ));
        }
    }
    let filter = JobFilter {
        repositories: &reached.ids(),
        from,
        after,
        status,
        conclusion: ask.result.as_deref(),
        workflow: ask.workflow.as_deref(),
        runner: ask.runner.as_deref(),
    };
    let mut jobs = adb::list_jobs(&filter, limit + 1).await?;
    let more = jobs.len() > limit;
    jobs.truncate(limit);
    let next = jobs
        .last()
        .filter(|_| more)
        .map(|last| encode_cursor(&format!("{} {}", last.created_at.to_rfc3339(), last.job_id)));
    let data: Vec<Value> = jobs
        .iter()
        .map(|job| view(job, reached.name(job.repository_id)))
        .collect();
    Ok(Json(json!({
        "data": data,
        "meta": {"next_cursor": next, "more": more, "repositories": reached.views()},
    })))
}

/// A job as `ci:jobs` and `ci:inventory` answer it.
pub(super) fn view(job: &ListedJob, repository: Option<&str>) -> Value {
    json!({
        "repository_id": job.repository_id,
        "repository": repository,
        "run_id": job.run_id,
        "run_attempt": job.run_attempt,
        "job_id": job.job_id,
        "name": job.name,
        "workflow": job.workflow,
        "head_sha": job.head_sha,
        "event": job.event,
        "pull_request": job.pull_request,
        "labels": job.labels,
        "status": job.status.as_str(),
        "conclusion": job.conclusion,
        "runner_id": job.runner_id,
        "runner_name": job.runner_name,
        "created_at": job.created_at,
        "started_at": job.started_at,
        "completed_at": job.completed_at,
        "read_at": job.read_at,
    })
}

#[cfg(test)]
#[path = "ci_jobs_tests.rs"]
mod tests;
