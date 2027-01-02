//! Orbit sidecar routes. The Agent's prompt session can deliver a catalog, annotation or task event, or ask for
//! one message from a provider CLI ([`message`]), with `orchestration:operate`. The read routes follow `docs/orbit-sidecar.md`.
//!
//! - `GET /api/orbit/events`: thread and turn events as server-sent events
//!   ([`crate::orbit_events`]).
//! - `GET /api/orbit/threads/{threadId}/usage`: tokens by provider and model.
//! - `GET /api/orbit/threads/{threadId}/line-diff`: lines added and removed by the thread's
//!   completed turns, or with `?base=<commit>` in its checkout as it is now.
//! - `GET /api/orbit/threads/{threadId}/runs/{runId}`: one run's status and why it failed.
//! - `GET /api/orbit/work`: unpushed work in every checkout this server knows.
//! - `GET /api/orbit/threads/{threadId}/export`: the task history export, one redacted page
//!   of the thread's own conversation ([`conn_engine::task_history`]).
//! - `GET /api/orbit/threads/{threadId}/children`: the threads it delegated to.
//! - `GET /api/orbit/config`: the answer of `server.getConfig`.
//! - `POST /api/orbit/providers/refresh`: `server.refreshProviders` and its answer.
//!
//! Every read route needs a bearer session with `orchestration:read`, as the orchestration
//! snapshot routes do. Answers hold counts, IDs, model names, branch names, paths and commit
//! subjects; never message text, thread titles, error messages or credentials. The first
//! exception is the task history export: it holds user and assistant message text, so it and
//! `/children` also need the Orbit agent's observer session ([`OBSERVER_SUBJECT`]). The second is
//! `/config` and `/providers/refresh`: they answer what the RPC methods answer the same scope,
//! settings redacted for clients and provider status messages included.

#[path = "orbit_delivery.rs"]
mod delivery;
#[path = "orbit_message.rs"]
mod message;
#[path = "orbit_owner_thread.rs"]
mod owner_thread;
#[path = "orbit_task_delivery.rs"]
mod task_delivery;

use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{
        Path, Query, State,
        rejection::{BytesRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use conn_contract::{SubscribeShellInput, from_json, to_json};
use conn_engine::{
    Engine, WorkspaceLineDiff, directory,
    task_history::{TASK_HISTORY_DEFAULT_LIMIT, TASK_HISTORY_MAX_LIMIT, TaskHistoryPage},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    AppState,
    orbit_events::{Tracker, sse_frame},
    table::{CallContext, Failure, Handler},
};

/// The scope every read route here needs.
const SCOPE: &str = "orchestration:read";
/// The only session subject that may read the task history export and children: the Orbit
/// agent's read-only relay session (`orbit-agent`'s `relay_args(Access::Observe)`).
const OBSERVER_SUBJECT: &str = "orbit-agent-conn-observe";
/// A comment line this often keeps proxies and the reader's idle timer from closing the stream.
const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// Checkouts `GET /api/orbit/work` reads, at most.
const MAX_CHECKOUTS: usize = 32;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/orbit/model-catalog", post(delivery::catalog))
        .route("/api/orbit/annotations/deliver", post(delivery::deliver))
        .route("/api/orbit/tasks/owner-thread", post(owner_thread::create))
        .route("/api/orbit/tasks/deliver", post(task_delivery::deliver))
        .route("/api/orbit/message", post(message::send))
        .route("/api/orbit/events", get(events))
        .route("/api/orbit/threads/{thread_id}/usage", get(usage))
        .route("/api/orbit/threads/{thread_id}/line-diff", get(line_diff))
        .route("/api/orbit/threads/{thread_id}/runs/{run_id}", get(run))
        .route("/api/orbit/work", get(work))
        .route("/api/orbit/threads/{thread_id}/export", get(export))
        .route("/api/orbit/threads/{thread_id}/children", get(children))
        .route("/api/orbit/config", get(config))
        .route("/api/orbit/providers/refresh", post(refresh_providers))
}

/// The session behind the request, checked off the runtime thread (the auth store may read
/// its file).
async fn principal(
    state: &AppState,
    headers: &HeaderMap,
    scope: &'static str,
) -> Result<crate::auth::Principal, Response> {
    let state = state.clone();
    let headers = headers.clone();
    match tokio::task::spawn_blocking(move || {
        crate::http::require_scope_blocking(&state, &headers, scope)
    })
    .await
    {
        Ok(result) => result.map_err(|response| *response),
        Err(error) => {
            eprintln!("conn-server: orbit route auth task failed: {error}");
            Err(crate::http::internal_reason("auth_verification_failed"))
        }
    }
}

async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    principal(state, headers, SCOPE).await.map(drop)
}

/// Only the Orbit agent's observer session may export task history or list children.
async fn authorize_observer(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if principal(state, headers, SCOPE).await?.subject != OBSERVER_SUBJECT {
        return Err(crate::http::error(
            StatusCode::FORBIDDEN,
            "OrbitObserverRequiredError",
            "forbidden",
            "observer_required",
        ));
    }
    Ok(())
}

fn engine(state: &AppState) -> Result<Arc<dyn Engine>, Response> {
    state
        .engine
        .clone()
        .or_else(|| state.deps.engine.clone())
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())
}

fn failed(reason: &str, error: &str) -> Response {
    eprintln!("conn-server: {reason}: {error}");
    crate::http::internal_reason(reason)
}

fn thread_not_found() -> Response {
    crate::http::error(
        StatusCode::NOT_FOUND,
        "OrbitThreadNotFoundError",
        "not_found",
        "thread_not_found",
    )
}

/// `GET /api/orbit/threads/{threadId}/usage`.
async fn usage(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    match engine.thread_usage(&thread_id).await {
        Ok(Some(usage)) => Json(usage).into_response(),
        Ok(None) => thread_not_found(),
        Err(error) => failed("orbit_usage_failed", &error),
    }
}

/// `GET /api/orbit/threads/{threadId}/runs/{runId}`: the state of exactly that run.
async fn run(
    State(state): State<AppState>,
    Path((thread_id, run_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    match engine.thread_run(&thread_id, &run_id).await {
        Ok(Some(run)) => Json(run).into_response(),
        Ok(None) => crate::http::error(
            StatusCode::NOT_FOUND,
            "OrbitRunNotFoundError",
            "not_found",
            "run_not_found",
        ),
        Err(error) => failed("orbit_run_failed", &error),
    }
}

/// `GET /api/orbit/threads/{threadId}/line-diff?base=`: with `base`, the checkout as it is now
/// against that commit; without it, the thread's completed turns.
async fn line_diff(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid("invalid_query");
    };
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    if let Some(base) = query.get("base") {
        return match engine.thread_workspace_line_diff(&thread_id, base).await {
            Ok(WorkspaceLineDiff::Diff(diff)) => Json(diff).into_response(),
            Ok(WorkspaceLineDiff::ThreadNotFound) => thread_not_found(),
            Ok(WorkspaceLineDiff::InvalidBase) => invalid("invalid_base"),
            Ok(WorkspaceLineDiff::BaseNotFound) => crate::http::error(
                StatusCode::NOT_FOUND,
                "OrbitBaseNotFoundError",
                "not_found",
                "base_not_found",
            ),
            Err(error) => failed("orbit_line_diff_failed", &error),
        };
    }
    match engine.thread_line_diff(&thread_id).await {
        Ok(Some(diff)) => Json(diff).into_response(),
        Ok(None) => thread_not_found(),
        Err(error) => failed("orbit_line_diff_failed", &error),
    }
}

fn invalid(reason: &str) -> Response {
    crate::http::error(
        StatusCode::BAD_REQUEST,
        "EnvironmentRequestInvalidError",
        "invalid_request",
        reason,
    )
}

/// The `cursor` and `limit` of a task history page: the limit is 1 to
/// [`TASK_HISTORY_MAX_LIMIT`], [`TASK_HISTORY_DEFAULT_LIMIT`] when absent.
fn page_query(
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<(Option<String>, usize), Response> {
    let Ok(Query(query)) = query else {
        return Err(invalid("invalid_query"));
    };
    let limit = match query.get("limit") {
        None => TASK_HISTORY_DEFAULT_LIMIT,
        Some(text) => match text.parse::<usize>() {
            Ok(limit) if (1..=TASK_HISTORY_MAX_LIMIT).contains(&limit) => limit,
            _ => return Err(invalid("invalid_limit")),
        },
    };
    let cursor = query.get("cursor").cloned();
    if cursor.as_deref() == Some("") {
        return Err(invalid("invalid_cursor"));
    }
    Ok((cursor, limit))
}

fn history_page(page: Result<TaskHistoryPage, String>, reason: &str) -> Response {
    match page {
        Ok(TaskHistoryPage::Page(page)) => Json(page).into_response(),
        Ok(TaskHistoryPage::NotFound) => thread_not_found(),
        Ok(TaskHistoryPage::InvalidCursor) => invalid("invalid_cursor"),
        Err(error) => failed(reason, &error),
    }
}

/// `GET /api/orbit/threads/{threadId}/export?cursor=&limit=`.
async fn export(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_observer(&state, &headers).await {
        return response;
    }
    let (cursor, limit) = match page_query(query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    history_page(
        engine.task_history_export(&thread_id, cursor, limit).await,
        "orbit_export_failed",
    )
}

/// `GET /api/orbit/threads/{threadId}/children?cursor=&limit=`: threads whose
/// `delegatedFrom` is this server's environment and this thread.
async fn children(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_observer(&state, &headers).await {
        return response;
    }
    let (cursor, limit) = match page_query(query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let environment_id = state.descriptor.borrow()["environmentId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    history_page(
        engine
            .task_history_children(&thread_id, &environment_id, cursor, limit)
            .await,
        "orbit_children_failed",
    )
}

/// Answers with the unary RPC method `tag`, which the caller has authorized. A typed failure of
/// the method is a 502 with the error the method's contract names.
async fn rpc(state: &AppState, tag: &str, input: Value, reason: &str) -> Response {
    let Some(Handler::Unary(call)) = state.table.get(tag) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match call(CallContext::default(), input).await {
        Ok(value) => Json(value).into_response(),
        Err(Failure::Fail(error)) => (StatusCode::BAD_GATEWAY, Json(error)).into_response(),
        Err(Failure::Die(defect)) => {
            failed(reason, defect["message"].as_str().unwrap_or("a defect"))
        }
    }
}

/// `GET /api/orbit/config`: `server.getConfig`.
async fn config(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    rpc(&state, "server.getConfig", json!({}), "orbit_config_failed").await
}

/// `POST /api/orbit/providers/refresh`: `server.refreshProviders` with the JSON object in the
/// body as its input. An empty body is `{}`.
async fn refresh_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let input = match body {
        Ok(body) if body.is_empty() => json!({}),
        Ok(body) => match serde_json::from_slice::<Value>(&body) {
            Ok(input) if input.is_object() => input,
            _ => return invalid("invalid_body"),
        },
        Err(rejection) => return rejection.into_response(),
    };
    rpc(
        &state,
        "server.refreshProviders",
        input,
        "orbit_providers_refresh_failed",
    )
    .await
}

/// One checkout to read: a project's root, a thread's bound folder or a thread's worktree.
#[derive(Default)]
struct Checkout {
    project_id: Value,
    thread_ids: Vec<String>,
    /// A thread is bound to this folder: it is read only while the path still resolves to
    /// exactly itself ([`directory::verify_folder`]), as a turn there would be started.
    bound: bool,
}

impl Checkout {
    fn add_thread(&mut self, id: &str) {
        if !self.thread_ids.iter().any(|known| known == id) {
            self.thread_ids.push(id.to_owned());
        }
    }
}

/// The thread's folder binding when it is well formed ([`directory::resolve`]), whatever its
/// `worktreePath` says.
fn bound_folder(thread: &Value) -> Option<String> {
    let path = thread[directory::FOLDER_FIELD].as_str()?;
    let binding = json!({"worktreePath": null, "folderPath": path});
    directory::resolve(&binding, None)
        .ok()?
        .folder()
        .map(str::to_owned)
}

/// The key of a stored project root or worktree path: an absolute path in the form a folder
/// binding stores ([`directory::resolve`]), so a root saved as `/srv/workspace/` and a folder
/// bound as `/srv/workspace` are one checkout. Separators are collapsed and `.` parts dropped;
/// `..` is kept, as it cannot be resolved without the disk. Any other path is kept as stored.
fn checkout_key(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let parsed = std::path::Path::new(path);
    if !parsed.is_absolute() {
        return Some(path.to_owned());
    }
    let normal: std::path::PathBuf = parsed.components().collect();
    Some(
        normal
            .to_str()
            .map_or_else(|| path.to_owned(), str::to_owned),
    )
}

/// The checkouts [`Engine::work_checkouts`] names, sorted by path: project roots, and the bound
/// folder and the worktree of every live or archived thread. Deleted threads are not read. A
/// rowless thread's folder has no project unless a project row has that root; a thread that
/// names both a folder and a worktree is listed under each, since either may hold its work.
fn checkouts(shell: &Value) -> BTreeMap<String, Checkout> {
    let mut out: BTreeMap<String, Checkout> = BTreeMap::new();
    let projects = shell["projects"].as_array().into_iter().flatten();
    for project in projects {
        if let Some(root) = project["workspaceRoot"].as_str().and_then(checkout_key) {
            out.entry(root).or_default().project_id = project["id"].clone();
        }
    }
    let threads = shell["threads"].as_array().into_iter().flatten();
    for thread in threads {
        let Some(id) = thread["id"].as_str() else {
            continue;
        };
        if let Some(folder) = bound_folder(thread) {
            let entry = out.entry(folder).or_default();
            entry.bound = true;
            entry.add_thread(id);
        }
        if let Some(path) = thread["worktreePath"].as_str().and_then(checkout_key) {
            let entry = out.entry(path).or_default();
            if entry.project_id.is_null() {
                entry.project_id = thread["projectId"].clone();
            }
            entry.add_thread(id);
        }
    }
    out
}

/// `GET /api/orbit/work`.
async fn work(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let known = match engine.work_checkouts().await {
        Ok(known) => known,
        Err(error) => return failed("orbit_work_failed", &error),
    };
    Json(read_work(checkouts(&known), MAX_CHECKOUTS).await).into_response()
}

/// The `/work` answer for the first `limit` checkouts. When some were left out and none of the
/// listed ones is dirty, the top state is `unknown`: an unread checkout may hold work. A bound
/// folder that no longer resolves to exactly its path (gone, or replaced by a link) is not read
/// through: its row has no work, `reason: "folder_unavailable"`, and the state is `unknown`.
async fn read_work(all: BTreeMap<String, Checkout>, limit: usize) -> Value {
    let truncated = all.len() > limit;
    let (mut dirty, mut unknown) = (false, truncated);
    let mut rows = Vec::new();
    for (path, checkout) in all.into_iter().take(limit) {
        let unavailable =
            checkout.bound && directory::verify_folder_async(path.clone()).await.is_err();
        let read = if unavailable {
            Err(None)
        } else {
            conn_vcs::work::unpushed_work(std::path::Path::new(&path))
                .await
                .map_err(Some)
        };
        let (work, reason) = match read {
            Ok(Some(work)) => {
                dirty |= work.state != conn_vcs::work::WorkState::Clean;
                (serde_json::to_value(&work).unwrap_or(Value::Null), None)
            }
            Ok(None) => (Value::Null, Some("not_a_repository")),
            Err(None) => {
                unknown = true;
                (Value::Null, Some("folder_unavailable"))
            }
            Err(Some(error)) => {
                eprintln!("conn-server: orbit work read failed: {error}");
                unknown = true;
                (Value::Null, Some("git_failed"))
            }
        };
        rows.push(json!({
            "path": path,
            "projectId": checkout.project_id,
            "threadIds": checkout.thread_ids,
            "work": work,
            "reason": reason,
        }));
    }
    let state = if dirty {
        "dirty"
    } else if unknown {
        "unknown"
    } else {
        "clean"
    };
    json!({
        "readAt": conn_support::time::now_iso(),
        "state": state,
        "checkouts": rows,
        "truncated": truncated,
    })
}

/// A body fed by a channel of text frames.
struct Frames(mpsc::Receiver<String>);

impl futures_core::Stream for Frames {
    type Item = Result<String, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|frame| frame.map(Ok))
    }
}

/// Sends the events one shell item causes. False when the reader is gone.
async fn forward(
    tracker: &mut Tracker,
    item: &Value,
    initial: bool,
    tx: &mpsc::Sender<String>,
) -> bool {
    let now = conn_support::time::now_iso();
    let mut events = Vec::new();
    match item["kind"].as_str() {
        Some("snapshot") => {
            let threads = item["snapshot"]["threads"].as_array().into_iter().flatten();
            for row in threads {
                events.extend(tracker.observe(row, initial, &now));
            }
        }
        Some("thread.updated") => events.extend(tracker.observe(&item["thread"], initial, &now)),
        Some("thread.removed") => {
            if let Some(id) = item["threadId"].as_str() {
                tracker.removed(id);
            }
        }
        _ => {}
    }
    for event in events {
        if tx.send(sse_frame(&event)).await.is_err() {
            return false;
        }
    }
    true
}

/// `GET /api/orbit/events`: the current state of every followed thread (`initial: true`),
/// a `synchronized` event, then live events, with a keep-alive comment every 15 s.
async fn events(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let input: SubscribeShellInput = match from_json(json!({"requestCompletionMarker": true})) {
        Ok(input) => input,
        Err(error) => return failed("orbit_events_failed", &error.to_string()),
    };
    let mut shell = match engine.subscribe_shell(input).await {
        Ok(shell) => shell,
        Err(error) => return failed("orbit_events_failed", &format!("{error:?}")),
    };
    let (tx, rx) = mpsc::channel::<String>(16);
    tokio::spawn(async move {
        let mut tracker = Tracker::new();
        let mut initial = true;
        let mut keep_alive = tokio::time::interval(KEEP_ALIVE);
        keep_alive.tick().await;
        loop {
            tokio::select! {
                () = tx.closed() => return,
                _ = keep_alive.tick() => {
                    if tx.send(": keep-alive\n\n".to_owned()).await.is_err() {
                        return;
                    }
                }
                item = shell.recv() => {
                    let Some(Ok(item)) = item else {
                        // The shell stream ended or failed: end ours, the reader reconnects.
                        return;
                    };
                    let item = to_json(&item);
                    if item["kind"] == "synchronized" {
                        initial = false;
                        let frame = sse_frame(&json!({
                            "version": crate::orbit_events::EVENTS_VERSION,
                            "eventId": "synchronized",
                            "type": "synchronized",
                            "occurredAt": conn_support::time::now_iso(),
                        }));
                        if tx.send(frame).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    if !forward(&mut tracker, &item, initial, &tx).await {
                        return;
                    }
                }
            }
        }
    });
    let mut response = Body::from_stream(Frames(rx)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

#[cfg(test)]
#[path = "orbit_tests.rs"]
mod tests;
