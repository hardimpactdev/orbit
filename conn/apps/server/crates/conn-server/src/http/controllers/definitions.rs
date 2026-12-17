//! File definition and PHP navigation warming endpoints.

use std::sync::Arc;

use axum::{
    Json,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use conn_contract::source::{DefinitionRequest, PreparePhpNavigation};

use crate::{AppState, methods::files::Layout};

use super::app_state;

#[derive(Debug, serde::Deserialize)]
pub struct Options {
    #[serde(default)]
    mode: conn_files::navigation::DefinitionMode,
}

async fn navigation_workspace(
    state: &AppState,
    thread: &str,
) -> Result<(Arc<conn_files::Files>, String), Box<Response>> {
    let Some(files) = state.deps.files.clone() else {
        return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()));
    };
    Ok((files, navigation_root(state.engine.as_ref(), thread).await?))
}

/// The folder navigation reads for `thread`. A thread bound to its own folder is refused
/// (`409`), never given its project's root.
async fn navigation_root(
    engine: Option<&Arc<dyn conn_engine::Engine>>,
    thread: &str,
) -> Result<String, Box<Response>> {
    match Layout::load(engine)
        .await
        .thread_root(thread, "Code navigation")
    {
        Ok(Some(root)) => Ok(root),
        Ok(None) => Err(Box::new(
            (StatusCode::NOT_FOUND, "Thread workspace is unavailable.").into_response(),
        )),
        Err(message) => Err(Box::new((StatusCode::CONFLICT, message).into_response())),
    }
}

pub async fn prepare_php(Json(input): Json<PreparePhpNavigation>) -> Response {
    let state = match app_state().await {
        Ok(state) => state,
        Err(response) => return response,
    };
    let (files, root) = match navigation_workspace(&state, &input.thread_id).await {
        Ok(workspace) => workspace,
        Err(response) => return *response,
    };
    files
        .navigation
        .warm_php(&root, input.path, &files.internal)
        .await
        .map(Json)
        .map_err(|message| (StatusCode::UNPROCESSABLE_ENTITY, message))
        .into_response()
}

pub async fn definition(
    Query(options): Query<Options>,
    Json(input): Json<DefinitionRequest>,
) -> Response {
    let state = match app_state().await {
        Ok(state) => state,
        Err(response) => return response,
    };
    let (files, root) = match navigation_workspace(&state, &input.thread_id).await {
        Ok(workspace) => workspace,
        Err(response) => return *response,
    };
    files
        .navigation
        .lookup(&root, input.query, &files.internal, options.mode)
        .await
        .map(Json)
        .map_err(|message| (StatusCode::UNPROCESSABLE_ENTITY, message))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::folder_binding_fixture::{THREAD, bound};

    async fn body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Definitions and PHP warming read no folder for a bound thread: `409`, never the
    /// project's root, live or archived.
    #[tokio::test(flavor = "current_thread")]
    async fn folder_binding_definitions_refuse_a_bound_thread() {
        for archived in [false, true] {
            let b = bound(&format!("definitions-{archived}"), archived).await;
            let engine = b.engine();
            let Err(response) = navigation_root(Some(&engine), THREAD).await else {
                panic!("archived={archived}: a bound thread got a navigation root")
            };
            let status = response.status();
            let text = body(*response).await;
            assert!(
                status == StatusCode::CONFLICT || (archived && status == StatusCode::NOT_FOUND),
                "archived={archived}: {status} {text}"
            );
            assert!(!text.contains(&b.project), "{text}");
        }
    }
}
