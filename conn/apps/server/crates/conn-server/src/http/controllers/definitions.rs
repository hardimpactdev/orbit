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

/// The folder navigation reads for `thread`, live or archived: its bound folder, else its
/// worktree, else its project's root. A bound folder that is malformed, gone or retargeted
/// is refused (`409`), never replaced by the worktree or the project's root.
async fn navigation_root(
    engine: Option<&Arc<dyn conn_engine::Engine>>,
    thread: &str,
) -> Result<String, Box<Response>> {
    match Layout::load(engine).await.thread_root(engine, thread).await {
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

    /// Definitions and PHP warming read a bound thread's own folder, live or archived. A
    /// folder that is gone or now resolves elsewhere is refused (`409`), never replaced by
    /// the project's root.
    #[tokio::test(flavor = "current_thread")]
    async fn folder_binding_definitions_resolve_a_bound_thread() {
        for archived in [false, true] {
            let b = bound(&format!("definitions-{archived}"), archived).await;
            let engine = b.engine();
            match navigation_root(Some(&engine), THREAD).await {
                Ok(root) => assert_eq!(root, b.folder, "archived={archived}"),
                Err(response) => panic!(
                    "archived={archived}: {} {}",
                    response.status(),
                    body(*response).await
                ),
            }

            let elsewhere = b.dir.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::fs::remove_dir_all(&b.folder).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &b.folder).unwrap();
            for case in ["retargeted", "missing"] {
                if case == "missing" {
                    std::fs::remove_file(&b.folder).unwrap();
                }
                let Err(response) = navigation_root(Some(&engine), THREAD).await else {
                    panic!("archived={archived} {case}: a broken folder got a root")
                };
                let status = response.status();
                let text = body(*response).await;
                assert_eq!(status, StatusCode::CONFLICT, "{case}: {text}");
                assert!(text.contains(&b.folder), "{text}");
                assert!(!text.contains(&b.project), "{text}");
            }
        }
    }
}
