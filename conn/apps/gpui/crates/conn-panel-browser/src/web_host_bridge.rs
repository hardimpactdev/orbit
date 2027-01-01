//! The shell's half of a bridged panel's `/conn/*` surface. The persistent panel service serves
//! the endpoints and checks their requests; Conn performs what only it can and streams what
//! only it sees:
//!
//! - **Forwarded requests.** A page's allowed Conn call or pull-request diff runs on the owning
//!   thread's live `conn_client::Connection` (primary or linked environment), so server bearer
//!   tokens never enter CEF or the service; a host action goes to the app. Each answer is a
//!   [`ForwardOutcome`], rendered by the service exactly as the in-process bridge rendered it.
//! - **Events.** The owner's server refreshes and shell updates, and the app's Orbit Tasks feed,
//!   go to the session's `/conn/events` streams ([`upstream_pump`]).
//!
//! The request types and their checks are the wire protocol's (`conn-panel-service-proto`): one
//! definition for the service and the shell.

use std::collections::HashSet;
use std::sync::Arc;

use conn_client::{ClientError, Connection};
use conn_desktop::orbit::OrbitRealtimeEvent;
use conn_desktop::orbit::client::TasksInvalidation;
use conn_desktop::orbit::realtime::TasksLiveStatus;
use conn_panel_service_proto::{
    BridgeSessionId, ForwardOutcome, ShellToService, SseEvent, SseEventName,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};

pub use conn_panel_service_proto::MAX_PROMPT_BYTES;

use super::web_bridge::CAPABILITY_API_SEND;
use crate::orbit_tasks::OrbitTasksRuntime;
use crate::panel_service::ConnectionId;
use crate::panel_session::ServiceTransport;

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
    /// A page's report of text that is not sent. The retired Pull requests panel needed it; Conn
    /// accepts it and does nothing, as it keeps any page with typed text by itself.
    PullRequestDraft {
        unsent: bool,
    },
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
    /// Starts a new General thread on the fleet's orchestrator (primary agent) Node with
    /// `prompt` as its first message, and shows it. Never on another machine, and never in a
    /// parked draft or the open composer. `{"ok":true}` means accepted: a later failure shows
    /// in the app.
    #[serde(rename_all = "camelCase")]
    StartOrchestratorThread {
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
    /// Shows one changed file of a pull request in the native Diff panel at the exact
    /// `(baseSha, headSha)` comparison the caller shows, and remembers where the caller was so
    /// Back returns there. Reads from Conn Server only: the host never provisions an instance,
    /// checkout or worktree for it.
    OpenPullRequestCode(PullRequestCodeTarget),
}

/// The `openPullRequestCode` payload: one self-contained, revision-bound pull request file.
///
/// Every field is explicit, so the hosted PR panel, the iPhone handoff and any later emitter
/// send the same shape. The host never fills a missing field from the selected thread or its
/// project; the request names the Conn Server environment it was read from, and the host refuses it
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
    /// The Conn Server environment the caller read the pull request from.
    pub environment_id: String,
    /// The Conn Server project that owns the repository.
    pub project_id: String,
    /// Provider host, such as `github.com`.
    pub host: String,
    /// The provider account the caller saw; Conn Server refuses the read for any other.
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

/// Why a page in a window of its own gets no answer to [`HostPanelAction::needs_thread`].
pub const NO_THREAD: &str = "This panel is in a window of its own and belongs to no thread.";

impl HostPanelAction {
    /// Whether the action reaches the composer or the Diff of the thread its panel belongs to.
    #[must_use]
    pub fn needs_thread(&self) -> bool {
        matches!(self, Self::SendPrompt { .. } | Self::OpenPullRequestCode(_))
    }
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
        | HostPanelAction::PullRequestDraft { .. }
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
        HostPanelAction::SendPrompt { prompt }
        | HostPanelAction::StartOrchestratorThread { prompt } => {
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
        HostPanelAction::OpenPullRequestCode(target) => target.validate().map_err(|msg| (400, msg)),
    }
}

/// The app's form of a host action the service forwarded: the same JSON on both sides.
#[must_use]
pub fn host_action_from_wire(
    action: &conn_panel_service_proto::HostPanelAction,
) -> Option<HostPanelAction> {
    serde_json::to_value(action)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// The outcome of a forwarded Conn call: its result, the server's domain error, or a failed
/// connection.
#[must_use]
pub fn client_outcome(result: Result<Value, ClientError>) -> ForwardOutcome {
    match result {
        Ok(result) => ForwardOutcome::Ok { result },
        Err(ClientError::Rpc(error)) => ForwardOutcome::RpcDomainError { error },
        Err(other) => ForwardOutcome::UpstreamConnectionError {
            error: other.to_string(),
        },
    }
}

fn live_status_str(status: TasksLiveStatus) -> &'static str {
    match status {
        TasksLiveStatus::Live => "live",
        TasksLiveStatus::Connecting => "connecting",
        _ => "polling",
    }
}

/// The server streams a bridged page subscribes to, with their event names.
const SERVER_STREAMS: [(&str, SseEventName); 3] = [
    (
        "pullRequests.subscribeLinkedThreadRefreshes",
        SseEventName::PullRequestsLinkedThreadRefresh,
    ),
    (
        "pullRequests.subscribeRefreshes",
        SseEventName::PullRequestsRefresh,
    ),
    (
        "orchestration.subscribeShell",
        SseEventName::OrchestrationShell,
    ),
];

/// Relays the owner's server streams and the Orbit Tasks feed to `session_id`'s `/conn/events`
/// streams, on the service connection `link` only, until `stop` fires or its sender goes. A new
/// connection (or none) re-subscribes the server streams; the `connection` event itself comes
/// from the session's configuration. Stopping is cooperative: the server streams are cancelled
/// and their forwards end before it returns.
pub async fn upstream_pump(
    session_id: BridgeSessionId,
    link: ConnectionId,
    transport: std::sync::Weak<dyn ServiceTransport>,
    mut connection: watch::Receiver<Option<Connection>>,
    orbit_tasks: Option<Arc<OrbitTasksRuntime>>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    // Held weakly: the app owns the transport, and this task never outlives it by holding it.
    // Pushed on `link` only: after it ended the session id may name another service's session.
    let push = |name: SseEventName, data: Value| {
        if let Some(transport) = transport.upgrade() {
            let _ = transport.send_on(
                link,
                ShellToService::PushSseEvent {
                    session_id,
                    event: SseEvent { name, data },
                },
            );
        }
    };
    let mut orbit_status = orbit_tasks.as_ref().and_then(|rt| rt.live_status());
    let mut invalidations = orbit_tasks
        .as_ref()
        .and_then(|rt| rt.subscribe_task_invalidations());
    let mut orbit_events = orbit_tasks
        .as_ref()
        .and_then(|rt| rt.subscribe_orbit_events());
    if let Some(rx) = orbit_status.as_mut() {
        let status = live_status_str(*rx.borrow_and_update());
        push(SseEventName::OrbitTasksStatus, json!({ "status": status }));
    }
    loop {
        let current = connection.borrow_and_update().clone();
        let (tx, mut rx) = mpsc::channel::<(SseEventName, Value)>(128);
        let mut forwards = Vec::new();
        let mut streams = Vec::new();
        if let Some(conn) = &current {
            for (tag, name) in SERVER_STREAMS {
                let (stream_id, mut items) = conn.stream_json(tag, json!({}));
                streams.push(stream_id);
                let tx = tx.clone();
                forwards.push(tokio::spawn(async move {
                    while let Some(item) = items.recv().await {
                        if tx.send((name, item)).await.is_err() {
                            return;
                        }
                    }
                }));
            }
        }
        drop(tx);
        let reconnect = loop {
            tokio::select! {
                _ = &mut stop => break false,
                changed = connection.changed() => {
                    if changed.is_err() {
                        break false;
                    }
                    break true;
                }
                Some((name, item)) = rx.recv() => push(name, item),
                status = async {
                    match orbit_status.as_mut() {
                        Some(rx) => rx.changed().await.is_ok(),
                        None => std::future::pending::<bool>().await,
                    }
                } => {
                    if !status {
                        orbit_status = None;
                        continue;
                    }
                    if let Some(rx) = orbit_status.as_mut() {
                        let status = live_status_str(*rx.borrow_and_update());
                        push(SseEventName::OrbitTasksStatus, json!({ "status": status }));
                    }
                }
                invalidation = async {
                    match invalidations.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let target = match invalidation {
                        Ok(target) => target,
                        Err(broadcast::error::RecvError::Lagged(_)) => TasksInvalidation::List,
                        Err(broadcast::error::RecvError::Closed) => {
                            invalidations = None;
                            continue;
                        }
                    };
                    let data = match target {
                        TasksInvalidation::List => json!({ "kind": "list" }),
                        TasksInvalidation::Task(task_id) => {
                            json!({ "kind": "task", "taskId": task_id })
                        }
                    };
                    push(SseEventName::OrbitTasksInvalidation, data);
                }
                event = async {
                    match orbit_events.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let invalidate = match event {
                        Ok(OrbitRealtimeEvent::PullRequestsInvalidated)
                        | Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Ok(_) => false,
                        Err(broadcast::error::RecvError::Closed) => {
                            orbit_events = None;
                            false
                        }
                    };
                    if invalidate {
                        push(
                            SseEventName::OrbitPullRequestsInvalidation,
                            json!({ "kind": "list" }),
                        );
                    }
                }
            }
        };
        for forward in forwards {
            forward.abort();
        }
        if let Some(conn) = &current {
            for id in streams {
                conn.cancel_stream(id);
            }
        }
        if !reconnect {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridged() -> HashSet<String> {
        HashSet::from([CAPABILITY_API_SEND.to_owned()])
    }

    /// The page says only whether it holds a draft: anything else in the message is dropped before
    /// it reaches the app, and only a bridged page may say it.
    #[test]
    fn a_draft_is_told_without_its_text() {
        let sent =
            json!({"action": "pullRequestDraft", "unsent": true, "text": "synthetic-marker"});
        let wire = serde_json::from_value(sent).expect("the service takes it");
        let action = host_action_from_wire(&wire).expect("the app takes it");
        assert_eq!(action, HostPanelAction::PullRequestDraft { unsent: true });
        assert_eq!(validate_host_action(&bridged(), &action), Ok(()));
        let refused = validate_host_action(&HashSet::new(), &action);
        assert_eq!(refused.map_err(|(status, _)| status), Err(403));
    }

    #[test]
    fn the_switch_alone_grants_conn_calls_and_host_actions() {
        let payload = json!({});
        assert!(is_conn_rpc_allowed(
            &bridged(),
            "pullRequests.list",
            &payload
        ));
        assert!(!is_conn_rpc_allowed(
            &HashSet::new(),
            "pullRequests.list",
            &payload
        ));
        assert!(!is_conn_rpc_allowed(
            &HashSet::from(["conn.rpc.pull_requests".to_owned()]),
            "pullRequests.list",
            &payload
        ));
        assert!(!is_conn_rpc_allowed(&bridged(), "threads.delete", &payload));
        let action = HostPanelAction::OpenExternal {
            url: "https://example.test/".into(),
        };
        assert_eq!(validate_host_action(&bridged(), &action), Ok(()));
        assert_eq!(
            validate_host_action(&HashSet::new(), &action).map_err(|(status, _)| status),
            Err(403)
        );
        let bad = HostPanelAction::OpenExternal {
            url: "javascript:alert(1)".into(),
        };
        assert_eq!(
            validate_host_action(&bridged(), &bad).map_err(|(status, _)| status),
            Err(400)
        );
    }

    /// The service's copy and this one agree on `startOrchestratorThread`: it crosses the relay
    /// unchanged and keeps the prompt checks of `sendPrompt`.
    #[test]
    fn start_orchestrator_thread_crosses_the_relay_with_the_prompt_checks() {
        let wire = conn_panel_service_proto::HostPanelAction::StartOrchestratorThread {
            prompt: "Triage task 42".into(),
        };
        let action = host_action_from_wire(&wire).expect("both copies know the action");
        assert_eq!(
            action,
            HostPanelAction::StartOrchestratorThread {
                prompt: "Triage task 42".into()
            }
        );
        assert_eq!(validate_host_action(&bridged(), &action), Ok(()));
        assert_eq!(
            validate_host_action(&HashSet::new(), &action).map_err(|(status, _)| status),
            Err(403)
        );
        for bad in [" \n".to_owned(), "x".repeat(MAX_PROMPT_BYTES + 1)] {
            let refused = HostPanelAction::StartOrchestratorThread { prompt: bad };
            assert_eq!(
                validate_host_action(&bridged(), &refused),
                Err((400, "Invalid prompt payload"))
            );
        }
        // The existing prompt action keeps its own name on the wire.
        let send = conn_panel_service_proto::HostPanelAction::SendPrompt {
            prompt: "fix".into(),
        };
        assert_eq!(
            host_action_from_wire(&send),
            Some(HostPanelAction::SendPrompt {
                prompt: "fix".into()
            })
        );
    }

    #[test]
    fn forwarded_call_errors_keep_the_in_process_envelopes() {
        assert_eq!(
            client_outcome(Ok(json!({"a": 1}))),
            ForwardOutcome::Ok {
                result: json!({"a": 1})
            }
        );
        assert_eq!(
            client_outcome(Err(ClientError::Rpc(json!({"_tag": "NotFound"})))),
            ForwardOutcome::RpcDomainError {
                error: json!({"_tag": "NotFound"})
            }
        );
        assert!(matches!(
            client_outcome(Err(ClientError::Connection("down".into()))),
            ForwardOutcome::UpstreamConnectionError { .. }
        ));
    }
}
