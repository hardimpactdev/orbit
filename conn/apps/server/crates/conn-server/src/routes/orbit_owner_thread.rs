//! Create an idle owner in General. Only a later task delivery may start its first turn.

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use conn_contract::{ProviderInteractionMode, RuntimeMode};
use conn_engine::EngineError;
use conn_mcp::SelectionResolutionError;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AppState, http::controllers::no_store};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    environment_id: String,
    request_id: String,
    title: String,
    model: Model,
    #[serde(default = "full_access")]
    runtime_mode: RuntimeMode,
    #[serde(default = "default_interaction")]
    interaction_mode: ProviderInteractionMode,
}

fn full_access() -> RuntimeMode {
    RuntimeMode::FullAccess
}

fn default_interaction() -> ProviderInteractionMode {
    ProviderInteractionMode::Default
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Model {
    instance_id: String,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
}

fn refused(reason: &str, message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"reason": reason, "message": message})),
    )
        .into_response()
}

fn conflict(reason: &str, message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"reason": reason, "message": message})),
    )
        .into_response()
}

fn archived() -> Response {
    conflict("thread_archived", "The task owner thread is archived.")
}

fn invalid(message: &str) -> Response {
    refused("invalid_request", message)
}

fn selection_error(error: SelectionResolutionError) -> Response {
    match error {
        SelectionResolutionError::InvalidRequest(message) => invalid(&message),
        SelectionResolutionError::ModelRefused(message) => refused("model_refused", &message),
        SelectionResolutionError::EffortRefused(message) => refused("effort_refused", &message),
    }
}

fn failed() -> Response {
    crate::http::internal_reason("owner_thread_failed")
}

pub(super) async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Request>, JsonRejection>,
) -> Response {
    no_store(create_owner(&state, &headers, body).await.into_response())
}

async fn create_owner(
    state: &AppState,
    headers: &HeaderMap,
    body: Result<Json<Request>, JsonRejection>,
) -> Result<Json<Value>, Response> {
    let Json(request) = body.map_err(|_| invalid("Invalid owner thread request or mode."))?;
    super::delivery::authorize_agent(state, headers, &request.environment_id).await?;
    let request_id = uuid::Uuid::try_parse(&request.request_id)
        .ok()
        .filter(|id| request.request_id.len() == 36 && id.get_variant() == uuid::Variant::RFC4122)
        .ok_or_else(|| invalid("requestId must be a hyphenated RFC 4122 UUID."))?;
    let title = request.title.trim();
    if title.is_empty()
        || title.chars().count() > 256
        || request.title.chars().any(|c| c.is_ascii_control())
    {
        return Err(invalid(
            "title must contain 1 to 256 characters without ASCII controls.",
        ));
    }
    for field in [&request.model.instance_id, &request.model.model] {
        if field.is_empty() || field.trim() != field || field.chars().any(char::is_control) {
            return Err(invalid(
                "model.instanceId and model.model must be nonempty without outer spaces or control characters.",
            ));
        }
    }

    let engine = super::engine(state).map_err(|_| failed())?;
    let scratch = engine
        .call("projects.ensureScratch", json!({}))
        .await
        .map_err(|_| failed())?;
    let project = scratch["projectId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(failed)?;
    let id = format!("orbit-task-owner:{request_id}");
    // A lost response must replay even after a catalog change, while archived owners refuse cleanly.
    match engine.get_thread_projection(id.as_str().into()).await {
        Ok(projection) if projection["thread"]["projectId"] == project => {
            if !projection["thread"]["deletedAt"].is_null() {
                return Err(failed());
            }
            if !projection["thread"]["archivedAt"].is_null() {
                return Err(archived());
            }
            return Ok(Json(json!({"threadId": id, "created": false})));
        }
        Err(EngineError::Rejected(_)) => {}
        Ok(_) | Err(EngineError::Internal(_)) => return Err(failed()),
    }

    let environment = state.deps.environment.as_ref().ok_or_else(failed)?;
    crate::settings::refresh(environment).await;
    if environment.settings.needs_reload() {
        return Err(failed());
    }

    let now = conn_support::time::iso_from_ms(conn_support::time::now_ms());
    let providers = crate::methods::provider::server_providers(&state.deps, &now);
    let mut selection = json!(request.model);
    conn_mcp::resolve_model_selection(&providers, &mut selection).map_err(selection_error)?;
    let result = engine
        .launch_thread(json!({
            "commandId": id, "threadId": id, "projectId": project, "title": title,
            "modelSelection": selection, "runtimeMode": request.runtime_mode,
            "interactionMode": request.interaction_mode, "workspaceStrategy": {"type": "root"},
            "createdBy": "agent", "creationSource": "server"
        }))
        .await
        .map_err(|error| {
            if let EngineError::Rejected(error) = error {
                if let Some(refusal) = SelectionResolutionError::from_engine_error(&error) {
                    return selection_error(refusal);
                }
                if !environment.settings.needs_reload()
                    && !engine.provider_instance_enabled(project, &request.model.instance_id)
                {
                    return refused(
                        "model_refused",
                        "The provider instance is disabled for this project.",
                    );
                }
            }
            failed()
        })?;
    if !result["projection"]["thread"]["archivedAt"].is_null() {
        return Err(archived());
    }
    let thread_id = result["threadId"]
        .as_str()
        .filter(|returned| *returned == id)
        .ok_or_else(failed)?;
    Ok(Json(
        json!({"threadId": thread_id, "created": result["resumed"] != true}),
    ))
}
