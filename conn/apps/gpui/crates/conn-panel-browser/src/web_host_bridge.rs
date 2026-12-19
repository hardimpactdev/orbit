//! Host RPC, pull-request diff, SSE event stream, and host-action endpoints for
//! [`super::web_bridge::WebBridge`].
//!
//! Security model:
//! - A panel whose registration enables the bridge (`api.send`, at an origin that registration
//!   names) may use every endpoint here. No panel id and no install location takes part; older
//!   capability names grant nothing.
//! - Every `/conn/*` endpoint requires the session's 256-bit bearer token, serves only requests
//!   without an `Origin` or from the panel's mounted registered origin (the bridge's own loopback
//!   origin for static files), and keeps its safety checks: the allowed Conn calls and the
//!   commands that may be dispatched, typed parsing and size limits, and URL validation on host
//!   actions.
//! - Server RPCs and streams route through the owning thread's live `conn_client::Connection`
//!   (primary or linked environment automatically), so server bearer tokens never enter CEF.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use conn_client::{ClientError, Connection, StreamId};
use conn_desktop::orbit::OrbitRealtimeEvent;
use conn_desktop::orbit::client::TasksInvalidation;
use conn_desktop::orbit::realtime::TasksLiveStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};

use super::web_bridge::{build_http_response, json_error_body, read_exact_body_bytes};
use crate::orbit_tasks::OrbitTasksRuntime;

/// Maximum request body accepted by `/conn/rpc`, `/conn/pull-requests/diff`, and `/conn/host-action`.
const MAX_HOST_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum UTF-8 byte length of a prompt submitted through `HostPanelAction::SendPrompt`.
const MAX_PROMPT_BYTES: usize = 256 * 1024;
/// Maximum concurrent `GET /conn/events` SSE clients per bridge instance.
const MAX_SSE_CLIENTS: usize = 8;
/// Interval between SSE keepalive comments so dropped sockets are detected promptly.
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
/// Upper bound for writing one SSE frame so a stalled client cannot block bridge shutdown.
const SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

use super::web_bridge::CAPABILITY_API_SEND;

/// Whether `capabilities` holds the bridge switch: the whole bridge, or nothing.
#[must_use]
pub fn bridge_enabled(capabilities: &HashSet<String>) -> bool {
    capabilities.contains(CAPABILITY_API_SEND)
}

const LINKED_ITEMS_RPC_METHODS: &[&str] = &[
    "server.getConfig",
    "orchestration.getThreadProjection",
    "issues.detail",
    "pullRequests.changeBreakdown",
];

const LINKED_ITEMS_DISPATCH_COMMANDS: &[&str] = &[
    "thread.pull-request.link",
    "thread.pull-request.unlink",
    "thread.pull-request.watch",
];

const PULL_REQUESTS_RPC_METHODS: &[&str] = &[
    "server.getConfig",
    "orchestration.getThreadProjection",
    "git.resolvePullRequest",
    "pullRequests.list",
    "pullRequests.listStats",
    "pullRequests.detail",
    "pullRequests.activity",
    "pullRequests.filesViewed",
    "pullRequests.diffFileContents",
    "pullRequests.reviewerCandidates",
    "pullRequests.labelCandidates",
    "pullRequests.invalidate",
    "pullRequests.runAction",
    "pullRequests.update",
    "pullRequests.comment",
    "pullRequests.replyToThread",
    "pullRequests.setThreadResolution",
    "pullRequests.setFilesViewed",
    "pullRequests.requestReviewers",
    "pullRequests.setLabels",
    "pullRequests.submitReview",
    "pullRequests.setReaction",
];

/// Strictly allowlisted desktop shell intents dispatched by bridged panels via `POST /conn/host-action`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum HostPanelAction {
    #[serde(rename_all = "camelCase")]
    OpenPullRequest {
        #[serde(default)]
        project_id: Option<String>,
        host: String,
        repository: String,
        number: i64,
        url: String,
    },
    OpenPullRequestsInbox,
    #[serde(rename_all = "camelCase")]
    OpenIssue {
        project_id: String,
        tracker: String,
        host: String,
        scope: String,
        key: String,
        display_key: String,
        url: String,
    },
    #[serde(rename_all = "camelCase")]
    OpenExternal {
        url: String,
    },
    #[serde(rename_all = "camelCase")]
    SendPrompt {
        prompt: String,
    },
    #[serde(rename_all = "camelCase")]
    OpenTaskAgent {
        environment_id: String,
        thread_id: String,
        #[serde(default)]
        task_id: Option<i64>,
        #[serde(default)]
        agent_label: Option<String>,
        #[serde(default)]
        agent_role: Option<String>,
    },
    CloseTaskAgent,
    /// Initiates user-to-server GitHub OAuth on Orbit Hub natively and opens the authorize URL
    /// in the system browser (keeping `POST /api/v1/github/oauth/start` out of CEF).
    ConnectGitHub,
    #[serde(rename_all = "camelCase")]
    OpenTab {
        url: String,
        #[serde(default)]
        background: bool,
    },
    /// Shows Hub Instance `instance_id` in Mission Control's native Fleet view. Navigation only:
    /// the host never connects to, wakes or changes the Instance.
    #[serde(rename_all = "camelCase")]
    OpenFleetInstance {
        instance_id: i64,
    },
    /// Shows one changed file of a pull request in the native Diff panel at the exact
    /// `(baseSha, headSha)` comparison the caller shows, and remembers where the caller was so
    /// Back returns there. Reads from Station only: the host never provisions an instance,
    /// checkout or worktree for it.
    OpenPullRequestCode(PullRequestCodeTarget),
}

/// The `openPullRequestCode` payload: one self-contained, revision-bound pull request file.
///
/// Every field is explicit, so the hosted PR panel, the iPhone handoff and any later emitter
/// send the same shape. The host never fills a missing field from the selected thread or its
/// project; the request names the Station environment it was read from, and the host refuses it
/// unless that is the sending panel's own environment.
///
/// ```json
/// {
///   "action": "openPullRequestCode",
///   "environmentId": "env-a",
///   "projectId": "proj-1",
///   "host": "github.com",
///   "expectedAccountId": "acct-1",
///   "repository": "owner/name",
///   "number": 715,
///   "baseSha": "<40 or 64 hex>",
///   "headSha": "<40 or 64 hex>",
///   "file": { "changeType": "rename-changed", "oldPath": "a.rs", "newPath": "b.rs", "binary": false },
///   "line": 12,
///   "scrollTop": 480
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PullRequestCodeTarget {
    /// The Station environment the caller read the pull request from.
    pub environment_id: String,
    /// The Station project that owns the repository.
    pub project_id: String,
    /// Provider host, such as `github.com`.
    pub host: String,
    /// The provider account the caller saw; Station refuses the read for any other.
    #[serde(default)]
    pub expected_account_id: Option<String>,
    /// `owner/name`.
    pub repository: String,
    pub number: i64,
    /// Full 40- or 64-character hex commit hashes; abbreviations are refused.
    pub base_sha: String,
    pub head_sha: String,
    /// The changed file to show.
    pub file: PullRequestCodeFile,
    /// 1-based line in the new file (the old file for a deletion) the caller pointed at.
    #[serde(default)]
    pub line: Option<u32>,
    /// The caller's scroll offset in pixels, restored on Back.
    #[serde(default)]
    pub scroll_top: Option<u32>,
}

/// One changed file of an [`PullRequestCodeTarget`], as the provider reported it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PullRequestCodeFile {
    pub change_type: conn_contract::ReviewDiffChangeType,
    /// Path at `baseSha`; empty for an added file.
    #[serde(default)]
    pub old_path: String,
    /// Path at `headSha`; empty for a deleted file.
    #[serde(default)]
    pub new_path: String,
    #[serde(default)]
    pub binary: bool,
}

impl PullRequestCodeFile {
    /// The path the caller had selected: the new path, or the old one for a deletion.
    #[must_use]
    pub fn selected_path(&self) -> &str {
        if self.new_path.is_empty() {
            &self.old_path
        } else {
            &self.new_path
        }
    }
}

/// A repository-relative path a provider could report: no control characters, not absolute,
/// no empty, `.` or `..` segments.
fn is_repository_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// A single clean token: non-empty, at most `max` bytes, no whitespace or control characters.
fn is_clean_token(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl PullRequestCodeTarget {
    /// Checks the payload before the host sees it.
    ///
    /// # Errors
    ///
    /// The first invalid field, as a message for the panel.
    pub fn validate(&self) -> Result<(), &'static str> {
        use conn_contract::ReviewDiffChangeType as Change;
        if !is_clean_token(&self.environment_id, 256) || !is_clean_token(&self.project_id, 256) {
            return Err("environmentId and projectId are required");
        }
        if !is_clean_token(&self.host, 253) {
            return Err("Invalid pull request host");
        }
        if self
            .expected_account_id
            .as_deref()
            .is_some_and(|account| !is_clean_token(account, 256))
        {
            return Err("Invalid expectedAccountId");
        }
        let repository_ok = is_clean_token(&self.repository, 512)
            && self
                .repository
                .split_once('/')
                .is_some_and(|(owner, name)| {
                    !owner.is_empty() && !name.is_empty() && !name.contains('/')
                });
        if !repository_ok {
            return Err("repository must be owner/name");
        }
        if self.number <= 0 {
            return Err("number must be a positive pull request number");
        }
        if !conn_client::is_full_commit_sha(&self.base_sha)
            || !conn_client::is_full_commit_sha(&self.head_sha)
        {
            return Err("baseSha and headSha must be full 40- or 64-character commit hashes");
        }
        let file = &self.file;
        let old = || is_repository_path(&file.old_path);
        let new = || is_repository_path(&file.new_path);
        let paths_ok = match file.change_type {
            Change::Change => old() && file.old_path == file.new_path,
            Change::RenamePure | Change::RenameChanged => {
                old() && new() && file.old_path != file.new_path
            }
            Change::New => file.old_path.is_empty() && new(),
            Change::Deleted => old() && file.new_path.is_empty(),
        };
        if !paths_ok {
            return Err("file paths do not match the change type");
        }
        if self.line == Some(0) {
            return Err("line is 1-based");
        }
        Ok(())
    }
}

/// Live host handles wired into [`super::web_bridge::WebBridge`] for bridged panels.
#[derive(Clone, Default)]
pub struct HostBridgeRuntime {
    /// Dynamic owning thread [`Connection`] (`primary` or linked environment).
    pub connection: Option<watch::Receiver<Option<Connection>>>,
    /// App-owned Orbit Tasks NATS runtime for the `orbit_tasks` events.
    pub orbit_tasks: Option<Arc<OrbitTasksRuntime>>,
    /// Channel delivering validated [`HostPanelAction`] intents to `WebPanelHost`.
    pub host_action_tx: Option<mpsc::Sender<HostPanelAction>>,
}

impl fmt::Debug for HostBridgeRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBridgeRuntime")
            .field("has_connection", &self.connection.is_some())
            .field("has_orbit_tasks", &self.orbit_tasks.is_some())
            .field("has_host_action_tx", &self.host_action_tx.is_some())
            .finish()
    }
}

/// Shared state held inside `BridgeState` for `/conn/*` endpoints.
#[derive(Debug)]
pub struct HostBridgeState {
    /// The registered origin the panel is mounted at (the bridge's own origin for static files);
    /// `None` serves no page origin.
    pub mounted_origin: Option<String>,
    pub runtime: HostBridgeRuntime,
    active_sse: Arc<AtomicUsize>,
}

impl HostBridgeState {
    pub fn new(mounted_origin: Option<String>, runtime: HostBridgeRuntime) -> Self {
        Self {
            mounted_origin,
            runtime,
            active_sse: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The bridge-wide origin rule, re-checked here: no `Origin`, or the mounted origin.
    fn origin_allowed(&self, origin: Option<&str>) -> bool {
        origin.is_none_or(|origin| self.mounted_origin.as_deref() == Some(origin))
    }

    fn current_connection(&self) -> Option<Connection> {
        self.runtime
            .connection
            .as_ref()
            .and_then(|rx| rx.borrow().clone())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnRpcRequest {
    method: String,
    #[serde(default)]
    payload: Value,
}

/// Checks whether a bridged panel may call `method` (and for `orchestration.dispatchCommand`,
/// its `payload.type`): the allowed Conn calls, the same list for every bridged panel.
#[must_use]
pub fn is_conn_rpc_allowed(capabilities: &HashSet<String>, method: &str, payload: &Value) -> bool {
    if !bridge_enabled(capabilities) {
        return false;
    }
    if method == "orchestration.dispatchCommand" {
        return payload
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|cmd_type| LINKED_ITEMS_DISPATCH_COMMANDS.contains(&cmd_type));
    }
    LINKED_ITEMS_RPC_METHODS.contains(&method) || PULL_REQUESTS_RPC_METHODS.contains(&method)
}

/// Validates that `raw` is a clean `http://` or `https://` URL with a non-empty host,
/// rejecting leading/trailing whitespace and ASCII control characters so WHATWG URL parsing
/// cannot diverge from OS URL launchers (`open`).
#[must_use]
pub fn is_http_or_https_url(raw: &str) -> bool {
    if raw.is_empty() || raw != raw.trim() || raw.bytes().any(|b| b.is_ascii_control()) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(|h| !h.is_empty())
}

/// Validates the bridge switch and payload invariants for a [`HostPanelAction`]. Any bridged
/// panel may call any host action; URLs, prompts and ids keep their checks.
pub fn validate_host_action(
    capabilities: &HashSet<String>,
    action: &HostPanelAction,
) -> Result<(), (u16, &'static str)> {
    if !bridge_enabled(capabilities) {
        return Err((403, "Missing capability: api.send"));
    }
    match action {
        HostPanelAction::OpenPullRequest {
            project_id,
            host,
            repository,
            number,
            url,
        } => {
            if project_id.as_deref().is_some_and(|id| id.trim().is_empty()) {
                return Err((400, "Invalid pull request projectId"));
            }
            if host.trim().is_empty()
                || repository.trim().is_empty()
                || *number <= 0
                || !is_http_or_https_url(url)
            {
                return Err((400, "Invalid pull request target"));
            }
            Ok(())
        }
        HostPanelAction::OpenPullRequestsInbox
        | HostPanelAction::CloseTaskAgent
        | HostPanelAction::ConnectGitHub => Ok(()),
        HostPanelAction::OpenIssue { url, .. } => {
            if !is_http_or_https_url(url) {
                return Err((400, "Invalid issue URL"));
            }
            Ok(())
        }
        HostPanelAction::OpenExternal { url } => {
            if !is_http_or_https_url(url) {
                return Err((400, "Only http:// and https:// URLs may be opened"));
            }
            Ok(())
        }
        HostPanelAction::SendPrompt { prompt } => {
            if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
                return Err((400, "Invalid prompt payload"));
            }
            Ok(())
        }
        HostPanelAction::OpenTaskAgent {
            environment_id,
            thread_id,
            ..
        } => {
            if environment_id.trim().is_empty() || thread_id.trim().is_empty() {
                return Err((400, "environmentId and threadId are required"));
            }
            Ok(())
        }
        HostPanelAction::OpenTab { url, .. } => {
            if !is_http_or_https_url(url) {
                return Err((400, "Only http:// and https:// URLs may be opened in a tab"));
            }
            Ok(())
        }
        HostPanelAction::OpenFleetInstance { instance_id } => {
            if *instance_id <= 0 {
                return Err((400, "instanceId must be a positive Hub Instance id"));
            }
            Ok(())
        }
        HostPanelAction::OpenPullRequestCode(target) => target.validate().map_err(|msg| (400, msg)),
    }
}

fn client_error_response(err: ClientError, cors: &str) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    match err {
        ClientError::Rpc(rpc_err) => {
            let body = serde_json::to_vec(&json!({
                "ok": false,
                "kind": "rpc",
                "error": rpc_err,
            }))
            .unwrap_or_else(|_| json_error_body("RPC failed"));
            build_http_response(200, "OK", json_ct, cors, &body)
        }
        other => {
            let body = serde_json::to_vec(&json!({
                "ok": false,
                "kind": "connection",
                "error": other.to_string(),
            }))
            .unwrap_or_else(|_| json_error_body("Server connection error"));
            build_http_response(502, "Bad Gateway", json_ct, cors, &body)
        }
    }
}

/// Handles `POST /conn/rpc`.
pub async fn handle_conn_rpc(
    stream: &mut TcpStream,
    origin: Option<&str>,
    body_prefix: Vec<u8>,
    content_length: usize,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    cors: &str,
) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    if !bridge_enabled(capabilities) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing capability: api.send"),
        );
    }
    if content_length > MAX_HOST_JSON_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json_ct,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body_bytes(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json_ct,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let req = match serde_json::from_slice::<ConnRpcRequest>(&raw) {
        Ok(req) => req,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json_ct,
                cors,
                &json_error_body(&format!("Invalid RPC payload: {err}")),
            );
        }
    };
    let payload = if req.payload.is_null() {
        json!({})
    } else {
        req.payload
    };
    if !is_conn_rpc_allowed(capabilities, &req.method, &payload) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Method not allowed for panels"),
        );
    }
    let Some(conn) = host.current_connection() else {
        let body = serde_json::to_vec(&json!({
            "ok": false,
            "kind": "no_connection",
            "error": "Not connected to a Conn server",
        }))
        .unwrap_or_else(|_| json_error_body("Not connected to a Conn server"));
        return build_http_response(503, "Service Unavailable", json_ct, cors, &body);
    };
    match conn.call_json(&req.method, payload).await {
        Ok(result) => {
            let body = serde_json::to_vec(&json!({ "ok": true, "result": result }))
                .unwrap_or_else(|_| json_error_body("Failed to serialize RPC response"));
            build_http_response(200, "OK", json_ct, cors, &body)
        }
        Err(err) => client_error_response(err, cors),
    }
}

/// Handles `POST /conn/pull-requests/diff`, proxying `conn.pull_request_diff_page(...)`.
pub async fn handle_conn_pull_request_diff(
    stream: &mut TcpStream,
    origin: Option<&str>,
    body_prefix: Vec<u8>,
    content_length: usize,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    cors: &str,
) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    if !bridge_enabled(capabilities) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing capability: api.send"),
        );
    }
    if content_length > MAX_HOST_JSON_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json_ct,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body_bytes(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json_ct,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let input = match serde_json::from_slice::<conn_contract::PullRequestDiffInput>(&raw) {
        Ok(input) => input,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json_ct,
                cors,
                &json_error_body(&format!("Invalid pull request diff input: {err}")),
            );
        }
    };
    let Some(conn) = host.current_connection() else {
        let body = serde_json::to_vec(&json!({
            "ok": false,
            "kind": "no_connection",
            "error": "Not connected to a Conn server",
        }))
        .unwrap_or_else(|_| json_error_body("Not connected to a Conn server"));
        return build_http_response(503, "Service Unavailable", json_ct, cors, &body);
    };
    match conn.pull_request_diff_page(input).await {
        Ok(result) => {
            let body = serde_json::to_vec(&json!({ "ok": true, "result": result }))
                .unwrap_or_else(|_| json_error_body("Failed to serialize diff response"));
            build_http_response(200, "OK", json_ct, cors, &body)
        }
        Err(err) => client_error_response(err, cors),
    }
}

/// Handles `POST /conn/host-action`.
pub async fn handle_conn_host_action(
    stream: &mut TcpStream,
    origin: Option<&str>,
    body_prefix: Vec<u8>,
    content_length: usize,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    cors: &str,
) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    if !bridge_enabled(capabilities) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing capability: api.send"),
        );
    }
    if content_length > MAX_HOST_JSON_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json_ct,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body_bytes(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json_ct,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let action = match serde_json::from_slice::<HostPanelAction>(&raw) {
        Ok(action) => action,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json_ct,
                cors,
                &json_error_body(&format!("Invalid host action: {err}")),
            );
        }
    };
    if let Err((status, msg)) = validate_host_action(capabilities, &action) {
        let reason = if status == 403 {
            "Forbidden"
        } else {
            "Bad Request"
        };
        return build_http_response(status, reason, json_ct, cors, &json_error_body(msg));
    }
    let Some(tx) = &host.runtime.host_action_tx else {
        return build_http_response(
            503,
            "Service Unavailable",
            json_ct,
            cors,
            &json_error_body("Host action channel is unavailable"),
        );
    };
    match tx.try_send(action) {
        Ok(()) => build_http_response(200, "OK", json_ct, cors, br#"{"ok":true}"#),
        Err(mpsc::error::TrySendError::Full(_)) => build_http_response(
            429,
            "Too Many Requests",
            json_ct,
            cors,
            &json_error_body("Host action queue is full"),
        ),
        Err(mpsc::error::TrySendError::Closed(_)) => build_http_response(
            503,
            "Service Unavailable",
            json_ct,
            cors,
            &json_error_body("Host action receiver closed"),
        ),
    }
}

struct SseClientGuard(Arc<AtomicUsize>);

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn try_acquire_sse_slot(counter: &Arc<AtomicUsize>) -> Option<SseClientGuard> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= MAX_SSE_CLIENTS {
            return None;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Some(SseClientGuard(Arc::clone(counter))),
            Err(next) => current = next,
        }
    }
}

fn live_status_str(status: TasksLiveStatus) -> &'static str {
    match status {
        TasksLiveStatus::Connecting => "connecting",
        TasksLiveStatus::Live => "live",
        TasksLiveStatus::Polling => "polling",
    }
}

fn format_sse_event(event: &str, data: &Value) -> Vec<u8> {
    let payload = serde_json::to_string(data).unwrap_or_else(|_| "null".to_owned());
    format!("event: {event}\ndata: {payload}\n\n").into_bytes()
}

async fn write_sse_with_timeout(
    write_half: &mut tokio::net::tcp::WriteHalf<'_>,
    bytes: &[u8],
) -> Result<(), ()> {
    match tokio::time::timeout(SSE_WRITE_TIMEOUT, write_half.write_all(bytes)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(()),
    }
}

enum ServerStreamMsg {
    Event(&'static str, Value),
    /// A forwarded `conn-client` stream ended unexpectedly (for example, on WS reconnect), so the
    /// SSE response should close and let the panel's `EventSource` reconnect and re-subscribe.
    Ended,
}

struct ActiveServerStreams {
    connection: Option<Connection>,
    stream_ids: Vec<StreamId>,
    forward_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ActiveServerStreams {
    fn empty() -> Self {
        Self {
            connection: None,
            stream_ids: Vec::new(),
            forward_tasks: Vec::new(),
        }
    }

    fn has_active(&self) -> bool {
        !self.forward_tasks.is_empty()
    }

    fn cancel_all(&mut self) {
        for task in self.forward_tasks.drain(..) {
            task.abort();
        }
        if let Some(conn) = self.connection.take() {
            for id in self.stream_ids.drain(..) {
                conn.cancel_stream(id);
            }
        } else {
            self.stream_ids.clear();
        }
    }

    fn open_for(
        &mut self,
        conn: Option<Connection>,
        capabilities: &HashSet<String>,
        out_tx: &mpsc::Sender<ServerStreamMsg>,
    ) {
        self.cancel_all();
        let Some(conn) = conn else {
            return;
        };
        if !bridge_enabled(capabilities) {
            return;
        }
        let subs: [(&'static str, &'static str); 3] = [
            (
                "pullRequests.subscribeLinkedThreadRefreshes",
                "pullRequests.linkedThreadRefresh",
            ),
            ("pullRequests.subscribeRefreshes", "pullRequests.refresh"),
            ("orchestration.subscribeShell", "orchestration.shell"),
        ];
        for (rpc_tag, sse_event) in subs {
            let (stream_id, mut rx) = conn.stream_json(rpc_tag, json!({}));
            self.stream_ids.push(stream_id);
            let tx = out_tx.clone();
            let handle = tokio::spawn(async move {
                while let Some(item) = rx.recv().await {
                    if tx
                        .send(ServerStreamMsg::Event(sse_event, item))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // Only reached when `conn-client` drops the stream (e.g., WS disconnect/reconnect),
                // not when `cancel_all()` aborts this task.
                let _ = tx.send(ServerStreamMsg::Ended).await;
            });
            self.forward_tasks.push(handle);
        }
        self.connection = Some(conn);
    }
}

impl Drop for ActiveServerStreams {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

/// Streams SSE events for `GET /conn/events`, handling auth/origin/capability checks, live
/// `Connection` swaps, Orbit Tasks NATS updates, and clean cancellation on disconnect or shutdown.
pub async fn handle_conn_events_sse(
    stream: &mut TcpStream,
    origin: Option<&str>,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    mut shutdown_rx: watch::Receiver<bool>,
    cors: &str,
) {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        let resp = build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
        let _ = stream.write_all(&resp).await;
        let _ = stream.shutdown().await;
        return;
    }
    if !bridge_enabled(capabilities) {
        let resp = build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing capability: api.send"),
        );
        let _ = stream.write_all(&resp).await;
        let _ = stream.shutdown().await;
        return;
    }
    let Some(_sse_guard) = try_acquire_sse_slot(&host.active_sse) else {
        let resp = build_http_response(
            429,
            "Too Many Requests",
            json_ct,
            cors,
            &json_error_body("Too many concurrent event streams"),
        );
        let _ = stream.write_all(&resp).await;
        let _ = stream.shutdown().await;
        return;
    };

    let (mut read_half, mut write_half) = stream.split();

    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache, no-transform\r\n\
         Connection: close\r\n\
         {cors}\r\n"
    );
    if write_sse_with_timeout(&mut write_half, head.as_bytes())
        .await
        .is_err()
    {
        return;
    }

    // The bridge switch subscribes to every stream: the owner's server refreshes and shell
    // updates, and the app's Orbit Tasks feed.
    let (mut server_tx, mut server_rx) = mpsc::channel::<ServerStreamMsg>(128);
    let mut server_streams = ActiveServerStreams::empty();
    let mut conn_rx = host.runtime.connection.clone();
    let initial_conn = conn_rx
        .as_mut()
        .and_then(|rx| rx.borrow_and_update().clone());
    let connected = initial_conn.is_some();
    if write_sse_with_timeout(
        &mut write_half,
        &format_sse_event("connection", &json!({ "connected": connected })),
    )
    .await
    .is_err()
    {
        return;
    }
    server_streams.open_for(initial_conn, capabilities, &server_tx);

    let mut orbit_status_rx = host
        .runtime
        .orbit_tasks
        .as_ref()
        .and_then(|rt| rt.live_status());
    let mut orbit_inv_rx = host
        .runtime
        .orbit_tasks
        .as_ref()
        .and_then(|rt| rt.subscribe_task_invalidations());
    let mut orbit_events_rx = host
        .runtime
        .orbit_tasks
        .as_ref()
        .and_then(|rt| rt.subscribe_orbit_events());
    let initial_status = orbit_status_rx
        .as_mut()
        .map_or("polling", |rx| live_status_str(*rx.borrow_and_update()));
    if write_sse_with_timeout(
        &mut write_half,
        &format_sse_event("orbit.tasks.status", &json!({ "status": initial_status })),
    )
    .await
    .is_err()
    {
        return;
    }

    let mut keepalive = tokio::time::interval(SSE_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick so we don't emit a redundant keepalive on connect.
    keepalive.tick().await;
    let mut eof_buf = [0u8; 64];

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            read_res = read_half.read(&mut eof_buf) => {
                if matches!(read_res, Ok(0) | Err(_)) {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if write_sse_with_timeout(&mut write_half, b": keepalive\n\n").await.is_err() {
                    break;
                }
            }
            Some(msg) = server_rx.recv() => {
                match msg {
                    ServerStreamMsg::Event(event_name, item) => {
                        if write_sse_with_timeout(&mut write_half, &format_sse_event(event_name, &item))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ServerStreamMsg::Ended => {
                        if server_streams.has_active() {
                            break;
                        }
                    }
                }
            }
            changed = async {
                match conn_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if !changed {
                    conn_rx = None;
                    continue;
                }
                let next_conn = conn_rx
                    .as_mut()
                    .and_then(|rx| rx.borrow_and_update().clone());
                server_streams.cancel_all();
                let (next_tx, next_rx) = mpsc::channel::<ServerStreamMsg>(128);
                server_tx = next_tx;
                server_rx = next_rx;
                let connected = next_conn.is_some();
                if write_sse_with_timeout(
                    &mut write_half,
                    &format_sse_event("connection", &json!({ "connected": connected })),
                )
                .await
                .is_err()
                {
                    break;
                }
                server_streams.open_for(next_conn, capabilities, &server_tx);
            }
            status_changed = async {
                match orbit_status_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if !status_changed {
                    orbit_status_rx = None;
                    continue;
                }
                if let Some(rx) = orbit_status_rx.as_mut() {
                    let status = live_status_str(*rx.borrow_and_update());
                    if write_sse_with_timeout(
                        &mut write_half,
                        &format_sse_event("orbit.tasks.status", &json!({ "status": status })),
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
            }
            inv = async {
                match orbit_inv_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let target = match inv {
                    Ok(target) => target,
                    Err(broadcast::error::RecvError::Lagged(_)) => TasksInvalidation::List,
                    Err(broadcast::error::RecvError::Closed) => {
                        orbit_inv_rx = None;
                        continue;
                    }
                };
                let data = match target {
                    TasksInvalidation::List => json!({ "kind": "list" }),
                    TasksInvalidation::Task(task_id) => json!({ "kind": "task", "taskId": task_id }),
                };
                if write_sse_with_timeout(
                    &mut write_half,
                    &format_sse_event("orbit.tasks.invalidation", &data),
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            orbit_ev = async {
                match orbit_events_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let invalidate_prs = match orbit_ev {
                    Ok(OrbitRealtimeEvent::PullRequestsInvalidated)
                    | Err(broadcast::error::RecvError::Lagged(_)) => true,
                    Ok(_) => false,
                    Err(broadcast::error::RecvError::Closed) => {
                        orbit_events_rx = None;
                        false
                    }
                };
                if invalidate_prs
                    && write_sse_with_timeout(
                        &mut write_half,
                        &format_sse_event(
                            "orbit.pull_requests.invalidation",
                            &json!({ "kind": "list" }),
                        ),
                    )
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    server_streams.cancel_all();
    let _ = write_half.shutdown().await;
}

#[cfg(test)]
mod tests {
    use conn_desktop::orbit::client::OrbitTasksClient;
    use conn_desktop::orbit::fixtures::{FixtureScenario, FixtureTransport};

    use super::*;
    use crate::web_bridge::{WebBridge, WebBridgeConfig};

    /// Ceiling (not a sleep) for SSE reads in tests: generous enough for heavily parallel
    /// test runs, while EOF and deadline-expiry assertions still fail fast on real bugs.
    const SSE_TEST_DEADLINE: Duration = Duration::from_secs(15);

    fn bridged() -> HashSet<String> {
        HashSet::from([CAPABILITY_API_SEND.to_owned()])
    }

    /// The older capability names a registration may still carry. They grant nothing.
    fn older_names() -> HashSet<String> {
        [
            "conn.rpc.linked_items",
            "conn.rpc.pull_requests",
            "conn.events.linked_items",
            "conn.events.orbit_tasks",
            "conn.events.pull_requests",
            "conn.host.actions",
            "mcp.servers",
            "mcp.connect",
            "mcp.call",
            "mcp.configure",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    #[test]
    fn the_switch_alone_enables_the_bridge() {
        assert!(bridge_enabled(&bridged()));
        assert!(!bridge_enabled(&older_names()));
        assert!(!bridge_enabled(&HashSet::new()));
        let mut both = older_names();
        both.extend(bridged());
        assert!(bridge_enabled(&both));
    }

    #[test]
    fn conn_rpc_allowlist_is_one_list_for_every_bridged_panel() {
        let bridged = bridged();
        for method in LINKED_ITEMS_RPC_METHODS
            .iter()
            .chain(PULL_REQUESTS_RPC_METHODS)
        {
            assert!(
                is_conn_rpc_allowed(&bridged, method, &json!({})),
                "{method}"
            );
            assert!(
                !is_conn_rpc_allowed(&older_names(), method, &json!({})),
                "older names alone: {method}"
            );
        }
        for command in LINKED_ITEMS_DISPATCH_COMMANDS {
            assert!(is_conn_rpc_allowed(
                &bridged,
                "orchestration.dispatchCommand",
                &json!({ "type": command })
            ));
        }
        // The safety checks still refuse what they refused before: other commands, a missing
        // command type, and calls outside the list.
        for payload in [
            json!({ "type": "thread.turn.start" }),
            json!({ "type": "thread.delete" }),
            json!({}),
            json!({ "type": 7 }),
        ] {
            assert!(
                !is_conn_rpc_allowed(&bridged, "orchestration.dispatchCommand", &payload),
                "{payload}"
            );
        }
        for method in [
            "testLogins.reveal",
            "orchestration.dispatchCommands",
            "server.setConfig",
            "",
        ] {
            assert!(
                !is_conn_rpc_allowed(&bridged, method, &json!({})),
                "{method}"
            );
        }
    }

    #[test]
    fn any_bridged_panel_may_call_any_host_action_with_the_same_validation() {
        let bridged = bridged();
        let valid = [
            HostPanelAction::OpenPullRequest {
                project_id: Some("p1".to_owned()),
                host: "github.com".to_owned(),
                repository: "nckrtl/conn".to_owned(),
                number: 1,
                url: "https://github.com/nckrtl/conn/pull/1".to_owned(),
            },
            HostPanelAction::OpenPullRequestsInbox,
            HostPanelAction::OpenIssue {
                project_id: "p1".to_owned(),
                tracker: "github".to_owned(),
                host: "github.com".to_owned(),
                scope: "nckrtl/conn".to_owned(),
                key: "1".to_owned(),
                display_key: "#1".to_owned(),
                url: "https://github.com/nckrtl/conn/issues/1".to_owned(),
            },
            HostPanelAction::OpenExternal {
                url: "https://github.com/nckrtl/conn/pull/1".to_owned(),
            },
            HostPanelAction::SendPrompt {
                prompt: "Fix CI".to_owned(),
            },
            HostPanelAction::OpenTaskAgent {
                environment_id: "e1".to_owned(),
                thread_id: "t1".to_owned(),
                task_id: Some(7),
                agent_label: None,
                agent_role: None,
            },
            HostPanelAction::CloseTaskAgent,
            HostPanelAction::OpenTab {
                url: "https://example.com".to_owned(),
                background: true,
            },
            HostPanelAction::OpenFleetInstance { instance_id: 42 },
        ];
        for action in &valid {
            assert_eq!(validate_host_action(&bridged, action), Ok(()), "{action:?}");
            assert_eq!(
                validate_host_action(&older_names(), action),
                Err((403, "Missing capability: api.send")),
                "older names alone: {action:?}"
            );
        }

        // URL validation and payload limits refuse what they refused before.
        let refused = [
            HostPanelAction::OpenExternal {
                url: "javascript:alert(1)".to_owned(),
            },
            HostPanelAction::OpenTab {
                url: "file:///etc/passwd".to_owned(),
                background: false,
            },
            HostPanelAction::OpenIssue {
                project_id: "p1".to_owned(),
                tracker: "github".to_owned(),
                host: "github.com".to_owned(),
                scope: "nckrtl/conn".to_owned(),
                key: "1".to_owned(),
                display_key: "#1".to_owned(),
                url: "file:///etc/passwd".to_owned(),
            },
            HostPanelAction::OpenPullRequest {
                project_id: None,
                host: "github.com".to_owned(),
                repository: "nckrtl/conn".to_owned(),
                number: 0,
                url: "https://github.com/nckrtl/conn/pull/1".to_owned(),
            },
            HostPanelAction::SendPrompt {
                prompt: "   ".to_owned(),
            },
            HostPanelAction::OpenTaskAgent {
                environment_id: " ".to_owned(),
                thread_id: "t1".to_owned(),
                task_id: None,
                agent_label: None,
                agent_role: None,
            },
            HostPanelAction::OpenFleetInstance { instance_id: 0 },
            HostPanelAction::OpenFleetInstance { instance_id: -3 },
        ];
        for action in &refused {
            assert!(
                matches!(validate_host_action(&bridged, action), Err((400, _))),
                "{action:?}"
            );
        }
    }

    async fn raw_http(
        port: u16,
        method: &str,
        path: &str,
        token: &str,
        origin: Option<&str>,
        body: Option<&str>,
    ) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let payload = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n"
        );
        if let Some(o) = origin {
            req.push_str(&format!("Origin: {o}\r\n"));
        }
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(payload);
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read");
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test]
    async fn bridge_enforces_origin_allowlist_host_actions_and_orbit_sse() {
        let client =
            OrbitTasksClient::new(Arc::new(FixtureTransport::new(FixtureScenario::Default)));
        let orbit_tasks = Arc::new(OrbitTasksRuntime::for_test_client(client.clone()));
        let (_conn_tx, conn_rx) = watch::channel(None);
        let (action_tx, mut action_rx) = mpsc::channel(8);

        let capabilities = bridged();

        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            capabilities,
            host_runtime: Some(HostBridgeRuntime {
                connection: Some(conn_rx),
                orbit_tasks: Some(orbit_tasks),
                host_action_tx: Some(action_tx),
            }),
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");

        let port = bridge.port();
        let token = bridge.token().to_owned();
        let good_origin = bridge.url();

        // Foreign origin is rejected on /conn/rpc.
        let resp = raw_http(
            port,
            "POST",
            "/conn/rpc",
            &token,
            Some("http://127.0.0.1:9999"),
            Some(r#"{"method":"server.getConfig","payload":{}}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "foreign origin: {resp}");

        // Disallowed RPC method is rejected with 403.
        let resp = raw_http(
            port,
            "POST",
            "/conn/rpc",
            &token,
            Some(&good_origin),
            Some(r#"{"method":"testLogins.reveal","payload":{}}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "disallowed rpc: {resp}");

        // Allowed RPC without an active Connection returns 503 no_connection.
        let resp = raw_http(
            port,
            "POST",
            "/conn/rpc",
            &token,
            Some(&good_origin),
            Some(r#"{"method":"server.getConfig","payload":{}}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 503"), "no connection: {resp}");
        assert!(resp.contains("no_connection"), "body: {resp}");

        // Valid host action reaches host_action_rx.
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(r#"{"action":"openExternal","url":"https://github.com/nckrtl/conn/pull/702"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "host action: {resp}");
        assert_eq!(
            action_rx.try_recv().ok(),
            Some(HostPanelAction::OpenExternal {
                url: "https://github.com/nckrtl/conn/pull/702".to_owned(),
            })
        );

        // openFleetInstance reaches host_action_rx; a non-positive id never does.
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(r#"{"action":"openFleetInstance","instanceId":42}"#),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 200"),
            "open fleet instance: {resp}"
        );
        assert_eq!(
            action_rx.try_recv().ok(),
            Some(HostPanelAction::OpenFleetInstance { instance_id: 42 })
        );
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(r#"{"action":"openFleetInstance","instanceId":0}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 400"), "zero instance id: {resp}");
        assert!(
            action_rx.try_recv().is_err(),
            "a refused action is not queued"
        );

        // SSE stream delivers initial status and subsequent Orbit task invalidations.
        let mut sse = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect sse");
        let req = format!(
            "GET /conn/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nOrigin: {good_origin}\r\n\r\n"
        );
        sse.write_all(req.as_bytes()).await.expect("write sse");

        async fn read_until_contains(stream: &mut TcpStream, accum: &mut String, needle: &str) {
            let mut chunk = [0u8; 4096];
            let deadline = tokio::time::Instant::now() + SSE_TEST_DEADLINE;
            while !accum.contains(needle) {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for `{needle}` in `{accum}`"
                );
                let n = tokio::time::timeout(remaining, stream.read(&mut chunk))
                    .await
                    .expect("sse read timeout")
                    .expect("read sse");
                assert!(n > 0, "sse closed before `{needle}` in `{accum}`");
                accum.push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
        }

        let mut sse_buf = String::new();
        read_until_contains(&mut sse, &mut sse_buf, "event: orbit.tasks.status").await;
        assert!(
            sse_buf.contains("text/event-stream"),
            "initial SSE head: {sse_buf}"
        );

        client.invalidate(TasksInvalidation::Task(42));
        read_until_contains(&mut sse, &mut sse_buf, "\"taskId\":42").await;
        assert!(
            sse_buf.contains("event: orbit.tasks.invalidation"),
            "invalidation SSE frame: {sse_buf}"
        );

        drop(bridge);
    }

    #[test]
    fn open_fleet_instance_wire_shape_takes_a_positive_hub_instance_id() {
        let action: HostPanelAction =
            serde_json::from_str(r#"{"action":"openFleetInstance","instanceId":42}"#)
                .expect("decodes");
        assert_eq!(
            action,
            HostPanelAction::OpenFleetInstance { instance_id: 42 }
        );
        assert_eq!(
            serde_json::to_value(&action).expect("encodes"),
            serde_json::json!({"action": "openFleetInstance", "instanceId": 42})
        );
        assert_eq!(validate_host_action(&bridged(), &action), Ok(()));
        assert_eq!(
            validate_host_action(&older_names(), &action),
            Err((403, "Missing capability: api.send"))
        );

        // Only a whole-number Hub id decodes: no missing, string, fractional or snake_case id.
        for raw in [
            r#"{"action":"openFleetInstance"}"#,
            r#"{"action":"openFleetInstance","instanceId":"42"}"#,
            r#"{"action":"openFleetInstance","instanceId":4.5}"#,
            r#"{"action":"openFleetInstance","instanceId":null}"#,
            r#"{"action":"openFleetInstance","instance_id":42}"#,
        ] {
            assert!(
                serde_json::from_str::<HostPanelAction>(raw).is_err(),
                "refused: {raw}"
            );
        }
        for instance_id in [0, -1, i64::MIN] {
            assert_eq!(
                validate_host_action(
                    &bridged(),
                    &HostPanelAction::OpenFleetInstance { instance_id }
                ),
                Err((400, "instanceId must be a positive Hub Instance id")),
                "{instance_id}"
            );
        }
    }

    fn pull_request_code_body() -> Value {
        json!({
            "action": "openPullRequestCode",
            "environmentId": "env-a",
            "projectId": "proj-1",
            "host": "github.com",
            "expectedAccountId": "acct-1",
            "repository": "nckrtl/conn",
            "number": 715,
            "baseSha": "a".repeat(40),
            "headSha": "B".repeat(64),
            "file": {
                "changeType": "rename-changed",
                "oldPath": "src/old.rs",
                "newPath": "src/new.rs",
            },
            "line": 12,
            "scrollTop": 480,
        })
    }

    fn with(edit: impl FnOnce(&mut Value)) -> Value {
        let mut body = pull_request_code_body();
        edit(&mut body);
        body
    }

    #[test]
    fn open_pull_request_code_wire_shape_is_one_self_contained_target() {
        let action: HostPanelAction =
            serde_json::from_value(pull_request_code_body()).expect("decodes");
        let HostPanelAction::OpenPullRequestCode(target) = &action else {
            panic!("openPullRequestCode decodes to its own action: {action:?}");
        };
        assert_eq!(target.environment_id, "env-a");
        assert_eq!(target.project_id, "proj-1");
        assert_eq!(target.expected_account_id.as_deref(), Some("acct-1"));
        assert_eq!(
            target.file.change_type,
            conn_contract::ReviewDiffChangeType::RenameChanged
        );
        assert_eq!(target.file.selected_path(), "src/new.rs");
        assert_eq!((target.line, target.scroll_top), (Some(12), Some(480)));
        assert!(!target.file.binary);
        // It encodes back to the same canonical shape, `binary` and `null`s aside.
        let encoded = serde_json::to_value(&action).expect("encodes");
        assert_eq!(encoded["action"], "openPullRequestCode");
        assert_eq!(encoded["file"]["newPath"], "src/new.rs");
        assert_eq!(encoded["baseSha"], "a".repeat(40));
        assert_eq!(validate_host_action(&bridged(), &action), Ok(()));
        assert_eq!(
            validate_host_action(&older_names(), &action),
            Err((403, "Missing capability: api.send"))
        );

        // Optional fields may be left out; nothing else may be.
        let minimal = with(|b| {
            let o = b.as_object_mut().expect("object");
            o.remove("expectedAccountId");
            o.remove("line");
            o.remove("scrollTop");
        });
        let action: HostPanelAction = serde_json::from_value(minimal).expect("minimal decodes");
        assert_eq!(validate_host_action(&bridged(), &action), Ok(()));
        for field in [
            "environmentId",
            "projectId",
            "host",
            "repository",
            "number",
            "baseSha",
            "headSha",
            "file",
        ] {
            let body = with(|b| {
                b.as_object_mut().expect("object").remove(field);
            });
            assert!(
                serde_json::from_value::<HostPanelAction>(body).is_err(),
                "missing {field} is refused"
            );
        }
        // Unknown or misspelled fields are refused rather than ignored.
        for body in [
            with(|b| b["threadId"] = json!("thread-1")),
            with(|b| b["base_sha"] = json!("a".repeat(40))),
            with(|b| b["file"]["path"] = json!("src/new.rs")),
            with(|b| b["number"] = json!("715")),
            with(|b| b["file"]["changeType"] = json!("modified")),
            with(|b| b["line"] = json!(-1)),
        ] {
            assert!(
                serde_json::from_value::<HostPanelAction>(body.clone()).is_err(),
                "refused: {body}"
            );
        }
    }

    #[test]
    fn open_pull_request_code_validation_requires_full_revisions_and_consistent_paths() {
        let check = |body: Value| {
            let action: HostPanelAction = serde_json::from_value(body).expect("decodes");
            validate_host_action(&bridged(), &action)
        };
        let full_pair = "baseSha and headSha must be full 40- or 64-character commit hashes";
        for (body, expected) in [
            (with(|b| b["headSha"] = json!("abc1234")), full_pair),
            (with(|b| b["baseSha"] = json!("")), full_pair),
            (with(|b| b["baseSha"] = json!("g".repeat(40))), full_pair),
            (with(|b| b["headSha"] = json!("a".repeat(41))), full_pair),
            (
                with(|b| b["number"] = json!(0)),
                "number must be a positive pull request number",
            ),
            (
                with(|b| b["number"] = json!(-4)),
                "number must be a positive pull request number",
            ),
            (
                with(|b| b["repository"] = json!("conn")),
                "repository must be owner/name",
            ),
            (
                with(|b| b["repository"] = json!("a/b/c")),
                "repository must be owner/name",
            ),
            (
                with(|b| b["repository"] = json!("a/ b")),
                "repository must be owner/name",
            ),
            (
                with(|b| b["projectId"] = json!(" ")),
                "environmentId and projectId are required",
            ),
            (
                with(|b| b["environmentId"] = json!("")),
                "environmentId and projectId are required",
            ),
            (
                with(|b| b["host"] = json!("github.com\n")),
                "Invalid pull request host",
            ),
            (
                with(|b| b["expectedAccountId"] = json!("")),
                "Invalid expectedAccountId",
            ),
            (with(|b| b["line"] = json!(0)), "line is 1-based"),
            (
                with(|b| b["file"]["newPath"] = json!("src/old.rs")),
                "file paths do not match the change type",
            ),
            (
                with(|b| b["file"]["oldPath"] = json!("../etc/passwd")),
                "file paths do not match the change type",
            ),
            (
                with(|b| b["file"]["newPath"] = json!("/abs/new.rs")),
                "file paths do not match the change type",
            ),
            (
                with(|b| {
                    b["file"] = json!({"changeType": "deleted", "oldPath": "a", "newPath": "b"})
                }),
                "file paths do not match the change type",
            ),
            (
                with(|b| b["file"] = json!({"changeType": "new", "oldPath": "a", "newPath": "b"})),
                "file paths do not match the change type",
            ),
        ] {
            assert_eq!(check(body.clone()), Err((400, expected)), "{body}");
        }
        for file in [
            json!({"changeType": "change", "oldPath": "a.rs", "newPath": "a.rs"}),
            json!({"changeType": "rename-pure", "oldPath": "a.rs", "newPath": "b.rs"}),
            json!({"changeType": "new", "newPath": "b.rs"}),
            json!({"changeType": "deleted", "oldPath": "a.rs"}),
            json!({"changeType": "change", "oldPath": "img.png", "newPath": "img.png", "binary": true}),
        ] {
            assert_eq!(check(with(|b| b["file"] = file.clone())), Ok(()), "{file}");
        }
    }

    #[tokio::test]
    async fn open_pull_request_code_reaches_the_host_only_when_valid_from_the_mounted_origin() {
        let (action_tx, mut action_rx) = mpsc::channel(8);
        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            capabilities: bridged(),
            host_runtime: Some(HostBridgeRuntime {
                connection: None,
                orbit_tasks: None,
                host_action_tx: Some(action_tx),
            }),
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");
        let port = bridge.port();
        let token = bridge.token().to_owned();
        let good_origin = bridge.url();
        let body = pull_request_code_body().to_string();
        let abbreviated = with(|b| b["headSha"] = json!("abc1234")).to_string();

        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some("http://127.0.0.1:9999"),
            Some(&body),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "foreign origin: {resp}");
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            "wrong",
            Some(&good_origin),
            Some(&body),
        )
        .await;
        assert!(!resp.starts_with("HTTP/1.1 200"), "bad token: {resp}");
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(&abbreviated),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 400"), "abbreviated head: {resp}");
        assert!(action_rx.try_recv().is_err(), "nothing refused is queued");

        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(&body),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "mounted origin: {resp}");
        let Some(HostPanelAction::OpenPullRequestCode(target)) = action_rx.recv().await else {
            panic!("the valid request is queued");
        };
        assert_eq!(
            (target.repository.as_str(), target.number),
            ("nckrtl/conn", 715)
        );
        drop(bridge);
    }

    #[tokio::test]
    async fn open_fleet_instance_reaches_the_host_only_from_the_mounted_origin() {
        let (action_tx, mut action_rx) = mpsc::channel(8);
        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            capabilities: bridged(),
            host_runtime: Some(HostBridgeRuntime {
                connection: None,
                orbit_tasks: None,
                host_action_tx: Some(action_tx),
            }),
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");
        let port = bridge.port();
        let token = bridge.token().to_owned();
        let good_origin = bridge.url();
        let body = Some(r#"{"action":"openFleetInstance","instanceId":7}"#);

        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some("http://127.0.0.1:9999"),
            body,
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "foreign origin: {resp}");
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            "wrong",
            Some(&good_origin),
            body,
        )
        .await;
        assert!(!resp.starts_with("HTTP/1.1 200"), "bad token: {resp}");
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(r#"{"action":"openFleetInstance","instanceId":-7}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 400"), "negative id: {resp}");
        assert!(action_rx.try_recv().is_err(), "nothing refused is queued");

        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            body,
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "mounted origin: {resp}");
        assert_eq!(
            action_rx.try_recv().ok(),
            Some(HostPanelAction::OpenFleetInstance { instance_id: 7 })
        );
    }

    #[test]
    fn url_validation_rejects_whitespace_and_control_chars_and_empty_project_id() {
        assert!(is_http_or_https_url(
            "https://github.com/nckrtl/conn/pull/1"
        ));
        assert!(is_http_or_https_url("http://localhost:3000/test"));
        assert!(!is_http_or_https_url(" https://github.com/nckrtl/conn"));
        assert!(!is_http_or_https_url("https://github.com/nckrtl/conn "));
        assert!(!is_http_or_https_url("ht\ttp://example.com"));
        assert!(!is_http_or_https_url("https://example.com/a\nb"));
        assert!(!is_http_or_https_url("https://example.com/a\rb"));
        assert!(!is_http_or_https_url("file:///etc/passwd"));
        assert!(!is_http_or_https_url("javascript:alert(1)"));

        let pr_caps = bridged();
        assert_eq!(
            validate_host_action(
                &pr_caps,
                &HostPanelAction::OpenPullRequest {
                    project_id: Some("   ".to_owned()),
                    host: "github.com".to_owned(),
                    repository: "nckrtl/conn".to_owned(),
                    number: 1,
                    url: "https://github.com/nckrtl/conn/pull/1".to_owned(),
                },
            ),
            Err((400, "Invalid pull request projectId"))
        );
        assert_eq!(
            validate_host_action(
                &pr_caps,
                &HostPanelAction::SendPrompt {
                    prompt: "a".repeat(MAX_PROMPT_BYTES + 1),
                },
            ),
            Err((400, "Invalid prompt payload"))
        );
    }

    #[tokio::test]
    async fn pull_request_diff_auth_limits_and_sse_capacity_and_connection_watch() {
        // Pre-seed the watch channel with a send so its version is > 0 before the SSE client
        // subscribes; borrow_and_update() must prevent duplicate initial `connection` frames.
        let (conn_tx, conn_rx) = watch::channel(None);
        let _ = conn_tx.send(None);

        let capabilities = bridged();

        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            capabilities,
            host_runtime: Some(HostBridgeRuntime {
                connection: Some(conn_rx),
                orbit_tasks: None,
                host_action_tx: None,
            }),
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");

        let port = bridge.port();
        let token = bridge.token().to_owned();
        let good_origin = bridge.url();

        // Missing/wrong bearer token returns 401 on /conn/*.
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            "wrong-token",
            Some(&good_origin),
            Some("{}"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401"), "wrong bearer: {resp}");

        // Foreign origin is rejected on /conn/pull-requests/diff.
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            &token,
            Some("http://127.0.0.1:9999"),
            Some("{}"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "foreign origin: {resp}");

        // A host action is parsed as its type: anything else is refused.
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some("not-even-json"),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 400"),
            "untyped host action: {resp}"
        );

        // Invalid diff payload returns 400.
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            &token,
            Some(&good_origin),
            Some(r#"{"bad":true}"#),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 400"),
            "invalid diff input: {resp}"
        );

        // Valid diff payload without Connection returns 503 no_connection.
        let diff_req = json!({
            "projectId": "p1",
            "host": "github.com",
            "repository": "nckrtl/conn",
            "number": 715,
            "page": 0,
            "pageSize": 25
        })
        .to_string();
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            &token,
            Some(&good_origin),
            Some(&diff_req),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 503"),
            "diff no_connection: {resp}"
        );
        assert!(resp.contains("no_connection"), "body: {resp}");

        async fn read_sse_until(stream: &mut TcpStream, buf: &mut String, needle: &str) {
            let deadline = tokio::time::Instant::now() + SSE_TEST_DEADLINE;
            let mut chunk = [0u8; 1024];
            while !buf.contains(needle) {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for `{needle}` in SSE stream: {buf}"
                );
                let n = tokio::time::timeout(remaining, stream.read(&mut chunk))
                    .await
                    .expect("sse read timeout")
                    .expect("sse read");
                assert!(n > 0, "unexpected EOF waiting for `{needle}`: {buf}");
                buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
        }

        // Open MAX_SSE_CLIENTS concurrent SSE streams; verify each gets exactly ONE initial
        // `connection` frame (no duplicate from the pre-bumped watch version).
        let mut streams = Vec::with_capacity(MAX_SSE_CLIENTS);
        let sse_req = format!(
            "GET /conn/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nOrigin: {good_origin}\r\n\r\n"
        );
        for _ in 0..MAX_SSE_CLIENTS {
            let mut s = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect sse");
            s.write_all(sse_req.as_bytes()).await.expect("write sse");
            let mut text = String::new();
            read_sse_until(&mut s, &mut text, "event: connection\n").await;
            let mut extra = [0u8; 512];
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(30), s.read(&mut extra)).await
            {
                text.push_str(&String::from_utf8_lossy(&extra[..n]));
            }
            assert_eq!(
                text.matches("event: connection").count(),
                1,
                "must not emit duplicate initial connection event: {text}"
            );
            streams.push(s);
        }

        // 9th concurrent stream hits 429 Too Many Requests.
        let overflow = raw_http(
            port,
            "GET",
            "/conn/events",
            &token,
            Some(&good_origin),
            None,
        )
        .await;
        assert!(
            overflow.starts_with("HTTP/1.1 429"),
            "9th SSE stream must return 429: {overflow}"
        );

        // Dropping one client releases its slot immediately via read_half EOF detection.
        drop(streams.pop());
        let mut reacquired = false;
        for _ in 0..20 {
            let mut s = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect sse after drop");
            s.write_all(sse_req.as_bytes()).await.expect("write sse");
            let mut text = String::new();
            read_sse_until(&mut s, &mut text, "\r\n\r\n").await;
            if text.starts_with("HTTP/1.1 200") {
                read_sse_until(&mut s, &mut text, "event: connection\n").await;
                // Verify live watch update delivers a fresh `connection` frame.
                let _ = conn_tx.send(None);
                let mut next = String::new();
                read_sse_until(&mut s, &mut next, "event: connection\n").await;
                reacquired = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            reacquired,
            "closing a peer SSE socket must promptly release its slot"
        );

        drop(streams);
        drop(bridge);
    }
}
