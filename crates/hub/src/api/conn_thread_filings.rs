//! General-thread filings, held by the Hub so every device sees where a Conn thread is filed.
//!
//! - `GET /conn/environments/{environment}/thread-filings` (`conn:thread-filing:list`): the environment's filings.
//! - `PUT /conn/environments/{environment}/thread-filings/{thread}` (`conn:thread-filing:put`): files the thread
//!   under `project_id`, or moves it there, and answers the Project's current `{ id, slug }`.
//! - `DELETE /conn/environments/{environment}/thread-filings/{thread}` (`conn:thread-filing:delete`): unfiles the
//!   thread; repeating it is a no-op.
//!
//! Every request needs the environment, registered by an Instance or a host Node, and the direct access edge to its
//! serving node ([`access::thread_filing_access`]). Filing or moving also needs access to the destination Project
//! ([`access::allows_project`]); the Project a thread leaves is not checked, so a caller who lost it can still move
//! or unfile its own thread. A filing is a label only: it changes no Project, Instance, thread, grant or session.

use axum::{Extension, extract::Path, extract::rejection::JsonRejection};
use chrono::Utc;
use laravel::container::Inject;
use orbit_hub_shared_operations::{NODE_ACCESS_REQUIRED, NOT_FOUND};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, data};
use crate::{
    AppState,
    access::{self, Caller, EnvironmentAccess},
    db::{self, thread_filings as fdb},
};

pub const LIST: &str = "conn:thread-filing:list";
pub const PUT: &str = "conn:thread-filing:put";
pub const DELETE: &str = "conn:thread-filing:delete";

pub fn routes(route: &mut super::Api<'_>) {
    route.get(
        LIST,
        "/conn/environments/{environment}/thread-filings",
        list,
    );
    route.http_only(LIST);
    route.put(
        PUT,
        "/conn/environments/{environment}/thread-filings/{thread}",
        put,
    );
    route.http_only(PUT);
    route.delete(
        DELETE,
        "/conn/environments/{environment}/thread-filings/{thread}",
        delete,
    );
    route.http_only(DELETE);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutBody {
    project_id: i64,
}

/// The longest thread id a filing keeps.
const THREAD_ID_MAX: usize = 256;

fn valid_thread(thread: &str) -> ApiResult<()> {
    if thread.is_empty() || thread.len() > THREAD_ID_MAX || thread.chars().any(char::is_control) {
        return Err(ApiError::validation(
            "thread",
            format!("thread must be 1 to {THREAD_ID_MAX} characters without control characters."),
        ));
    }
    Ok(())
}

/// Refuses unless `caller` reaches `environment`. A missing environment is `404` for every caller.
async fn require_environment(caller: &Caller, environment: &str) -> ApiResult<()> {
    match access::thread_filing_access(&caller.node, environment).await? {
        EnvironmentAccess::Allowed { .. } => Ok(()),
        EnvironmentAccess::Missing => Err(ApiError::refusal(
            &NOT_FOUND,
            format!("Conn environment {environment} not found"),
        )),
        EnvironmentAccess::Refused { serving } => Err(ApiError::refusal(
            &NODE_ACCESS_REQUIRED,
            "Node access is required.",
        )
        .with_details(json!({
            "consumer_node": {"name": caller.node},
            "serving_node": {"name": serving},
        }))),
    }
}

async fn list(Extension(caller): Extension<Caller>, Path(environment): Path<String>) -> ApiResult {
    require_environment(&caller, &environment).await?;
    Ok(data(json!(fdb::list(&environment).await?)))
}

async fn put(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path((environment, thread)): Path<(String, String)>,
    body: Result<axum::Json<PutBody>, JsonRejection>,
) -> ApiResult {
    valid_thread(&thread)?;
    let axum::Json(body) = body?;
    let filing = super::transaction(async || {
        require_environment(&caller, &environment).await?;
        // Access comes first, so a caller without it learns nothing about which Projects exist.
        if !access::allows_project(&state, &caller.node, body.project_id).await? {
            return Err(ApiError::refusal(
                &NODE_ACCESS_REQUIRED,
                format!("Access to Project {} is required.", body.project_id),
            )
            .with_details(json!({
                "consumer_node": {"name": caller.node},
                "project": {"id": body.project_id},
            })));
        }
        if db::projects::get_project_by_id(body.project_id)
            .await?
            .is_none()
        {
            return Err(ApiError::validation_with_details(
                format!("Project {} not found.", body.project_id),
                json!({"project_id": ["The selected project does not exist."]}),
            ));
        }
        Ok(fdb::put(&environment, &thread, body.project_id, Utc::now()).await?)
    })
    .await?;
    Ok(data(json!(filing)))
}

async fn delete(
    Extension(caller): Extension<Caller>,
    Path((environment, thread)): Path<(String, String)>,
) -> ApiResult {
    valid_thread(&thread)?;
    let removed = super::transaction(async || {
        require_environment(&caller, &environment).await?;
        Ok(fdb::delete(&environment, &thread).await?)
    })
    .await?;
    Ok(data(json!({ "removed": removed })))
}
