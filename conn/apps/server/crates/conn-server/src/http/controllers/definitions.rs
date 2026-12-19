//! File definition and PHP navigation warming endpoints.

use std::sync::Arc;

use axum::{
    Json,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use conn_contract::source::{
    DefinitionRequest, PreparePhpNavigation, VerifiedDefinitions, full_commit_sha,
};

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
    answer(&files, &root, input, options.mode).await
}

/// Resolves `input` in the thread folder `root`. With `expectedHeadSha`, the checkout's
/// `HEAD` is checked before the lookup, which never runs on a mismatch, and again after it,
/// so a checkout that moved during the lookup attests nothing.
async fn answer(
    files: &conn_files::Files,
    root: &str,
    input: DefinitionRequest,
    mode: conn_files::navigation::DefinitionMode,
) -> Response {
    let DefinitionRequest {
        query,
        expected_head_sha,
        ..
    } = input;
    let Some(expected) = expected_head_sha else {
        return files
            .navigation
            .lookup(root, query, &files.internal, mode)
            .await
            .map(Json)
            .map_err(|message| (StatusCode::UNPROCESSABLE_ENTITY, message))
            .into_response();
    };
    let unverified = || Json(VerifiedDefinitions::default()).into_response();
    let Some(head) = verified_head(root, &expected).await else {
        return unverified();
    };
    let targets = match files
        .navigation
        .lookup(root, query, &files.internal, mode)
        .await
    {
        Ok(targets) => targets,
        Err(message) => return (StatusCode::UNPROCESSABLE_ENTITY, message).into_response(),
    };
    if verified_head(root, &head).await.is_none() {
        return unverified();
    }
    Json(VerifiedDefinitions {
        targets,
        verified_head_sha: Some(head),
    })
    .into_response()
}

/// The checkout's `HEAD` commit at `root` when it is exactly `expected`, a full hex SHA in
/// either case. `None` when `expected` is malformed, `root` is not in a Git checkout, `HEAD`
/// is unborn, or it names another commit.
async fn verified_head(root: &str, expected: &str) -> Option<String> {
    if !full_commit_sha(expected) {
        return None;
    }
    let head = conn_vcs::process::GitCommand::new(
        "Files.definitionHead",
        std::path::Path::new(root),
        ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )
    .text()
    .await
    .ok()?;
    let head = head.trim();
    (full_commit_sha(head) && head.eq_ignore_ascii_case(expected)).then(|| head.to_owned())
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

    fn git(cwd: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn request(path: &str, expected_head_sha: Option<&str>) -> DefinitionRequest {
        serde_json::from_value(serde_json::json!({
            "threadId": THREAD,
            "path": path,
            "line": 1,
            "column": 1,
            "expectedLine": "<?php",
            "expectedHeadSha": expected_head_sha,
        }))
        .unwrap()
    }

    /// `expectedHeadSha` is checked against the bound folder's checkout before the lookup.
    /// A mismatch, a malformed SHA or a folder outside Git answers an empty, unattested
    /// result without running the lookup. A match runs the lookup, and an omitted
    /// `expectedHeadSha` keeps the bare-list answer.
    #[tokio::test(flavor = "current_thread")]
    async fn folder_binding_definitions_check_the_expected_head() {
        use conn_files::navigation::DefinitionMode;

        let b = bound("definitions-head", false).await;
        let engine = b.engine();
        let root = navigation_root(Some(&engine), THREAD)
            .await
            .unwrap_or_else(|_| panic!("bound folder has no root"));
        let files = conn_files::Files::open(&b.dir.join("state")).unwrap();
        // A path the lookup refuses (`422`) shows whether the lookup ran.
        let refused = "hello.txt";
        let unattested = r#"{"targets":[]}"#;

        let outside = answer(
            &files,
            &root,
            request(refused, Some(&"a".repeat(40))),
            DefinitionMode::First,
        )
        .await;
        assert_eq!(outside.status(), StatusCode::OK);
        assert_eq!(body(outside).await, unattested, "folder outside Git");

        let folder = std::path::Path::new(&b.folder);
        git(folder, &["init", "-q", "-b", "main"]);
        git(folder, &["add", "."]);
        git(folder, &["commit", "-qm", "one"]);
        let old = git(folder, &["rev-parse", "HEAD"]);
        std::fs::write(folder.join("hello.txt"), "two").unwrap();
        git(folder, &["commit", "-qam", "two"]);
        let head = git(folder, &["rev-parse", "HEAD"]);

        for (case, expected) in [
            ("older commit", old.clone()),
            ("abbreviated", head[..12].to_owned()),
            ("not hex", "z".repeat(40)),
            ("branch name", "main".to_owned()),
        ] {
            let response = answer(
                &files,
                &root,
                request(refused, Some(&expected)),
                DefinitionMode::First,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{case}");
            assert_eq!(body(response).await, unattested, "{case}");
        }

        for expected in [head.clone(), head.to_ascii_uppercase()] {
            let response = answer(
                &files,
                &root,
                request(refused, Some(&expected)),
                DefinitionMode::Hover,
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "matching HEAD runs the lookup"
            );
        }
        assert_eq!(
            verified_head(&root, &head.to_ascii_uppercase()).await,
            Some(head.clone())
        );
        assert_eq!(verified_head(&root, &old).await, None);

        let omitted = answer(&files, &root, request(refused, None), DefinitionMode::First).await;
        assert_eq!(
            omitted.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "omitted: unchanged"
        );
    }
}
