//! The relays' wire types: forwarded Conn calls and host actions, their outcomes and HTTP
//! envelopes, the `/conn/events` stream's events and observed `/api/send` responses.
//!
//! The validators here are the rules of `conn-panel-browser`'s `web_host_bridge.rs`, so the
//! service refuses what the in-process bridge refuses before anything reaches the shell.

use crate::session::SessionCapabilities;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A request the service forwarded to the shell, unique for the life of one service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ForwardedRequestId(pub u64);

/// Maximum UTF-8 byte length of a prompt submitted through [`HostPanelAction::SendPrompt`] or
/// [`HostPanelAction::StartOrchestratorThread`].
pub const MAX_PROMPT_BYTES: usize = 256 * 1024;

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

/// Whether a bridged panel may call `method` (and for `orchestration.dispatchCommand`, its
/// `payload.type`): the same list for every panel holding the bridge switch.
#[must_use]
pub fn is_conn_rpc_allowed(
    capabilities: &SessionCapabilities,
    method: &str,
    payload: &Value,
) -> bool {
    if !capabilities.api_send {
        return false;
    }
    if method == "orchestration.dispatchCommand" {
        return payload
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|command| LINKED_ITEMS_DISPATCH_COMMANDS.contains(&command));
    }
    LINKED_ITEMS_RPC_METHODS.contains(&method) || PULL_REQUESTS_RPC_METHODS.contains(&method)
}

/// The body of `POST /conn/pull-requests/diff` (Conn Server's `PullRequestDiffInput`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDiffInput {
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_stale: Option<bool>,
    pub repository: String,
    pub number: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The comparison the caller shows; both or neither, refused when the PR moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

/// A desktop shell intent a bridged panel dispatches through `POST /conn/host-action`.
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
    /// The pull request page holds a comment or an edit that is not sent, or no longer does. While
    /// it does, it refuses to follow its tab or to close with it, and Conn asks again after `false`.
    /// That is all this does: it can be late or lost, so it permits nothing. Never says what the text
    /// is.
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
    /// Starts a new General thread on the orchestrator Node with `prompt` as its first message.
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
    ConnectGitHub,
    #[serde(rename_all = "camelCase")]
    OpenTab {
        url: String,
        #[serde(default)]
        background: bool,
    },
    OpenPullRequestCode(PullRequestCodeTarget),
}

/// How a provider reports one changed file (Conn Server's `ReviewDiffChangeType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReviewDiffChangeType {
    #[serde(rename = "change")]
    Change,
    #[serde(rename = "rename-pure")]
    RenamePure,
    #[serde(rename = "rename-changed")]
    RenameChanged,
    #[serde(rename = "new")]
    New,
    #[serde(rename = "deleted")]
    Deleted,
}

/// The `openPullRequestCode` payload: one self-contained, revision-bound pull request file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PullRequestCodeTarget {
    pub environment_id: String,
    pub project_id: String,
    pub host: String,
    #[serde(default)]
    pub expected_account_id: Option<String>,
    pub repository: String,
    pub number: i64,
    pub base_sha: String,
    pub head_sha: String,
    pub file: PullRequestCodeFile,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub scroll_top: Option<u32>,
}

/// One changed file of a [`PullRequestCodeTarget`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PullRequestCodeFile {
    pub change_type: ReviewDiffChangeType,
    #[serde(default)]
    pub old_path: String,
    #[serde(default)]
    pub new_path: String,
    #[serde(default)]
    pub binary: bool,
}

fn is_full_commit_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_repository_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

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
        use ReviewDiffChangeType as Change;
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
        if !is_full_commit_sha(&self.base_sha) || !is_full_commit_sha(&self.head_sha) {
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

/// A clean `http://` or `https://` URL with a host: no surrounding whitespace and no ASCII
/// control characters, so URL parsing cannot diverge from the OS launcher.
#[must_use]
pub fn is_http_or_https_url(raw: &str) -> bool {
    if raw.is_empty() || raw != raw.trim() || raw.bytes().any(|b| b.is_ascii_control()) {
        return false;
    }
    // Exactly `web_host_bridge.rs`: the WHATWG parse decides, as the OS launcher's would.
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(|h| !h.is_empty())
}

/// Checks the bridge switch and the payload of a host action. Any bridged panel may call any
/// host action; URLs, prompts and ids keep their checks.
///
/// # Errors
///
/// `(403, _)` without the switch, `(400, _)` for an invalid payload.
pub fn validate_host_action(
    capabilities: &SessionCapabilities,
    action: &HostPanelAction,
) -> Result<(), (u16, &'static str)> {
    if !capabilities.api_send {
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
            if is_http_or_https_url(url) {
                Ok(())
            } else {
                Err((400, "Invalid issue URL"))
            }
        }
        HostPanelAction::OpenExternal { url } => {
            if is_http_or_https_url(url) {
                Ok(())
            } else {
                Err((400, "Only http:// and https:// URLs may be opened"))
            }
        }
        HostPanelAction::SendPrompt { prompt }
        | HostPanelAction::StartOrchestratorThread { prompt } => {
            if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
                Err((400, "Invalid prompt payload"))
            } else {
                Ok(())
            }
        }
        HostPanelAction::OpenTaskAgent {
            environment_id,
            thread_id,
            ..
        } => {
            if environment_id.trim().is_empty() || thread_id.trim().is_empty() {
                Err((400, "environmentId and threadId are required"))
            } else {
                Ok(())
            }
        }
        HostPanelAction::OpenTab { url, .. } => {
            if is_http_or_https_url(url) {
                Ok(())
            } else {
                Err((400, "Only http:// and https:// URLs may be opened in a tab"))
            }
        }
        HostPanelAction::OpenPullRequestCode(target) => target.validate().map_err(|msg| (400, msg)),
    }
}

/// What the service forwards to the shell, already validated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ForwardKind {
    /// `POST /conn/rpc`: one allowed Conn call; `payload` is `{}` when the page sent none.
    Rpc { method: String, payload: Value },
    /// `POST /conn/pull-requests/diff`.
    PullRequestDiff { input: PullRequestDiffInput },
    /// `POST /conn/host-action`.
    HostAction { action: HostPanelAction },
}

impl ForwardKind {
    /// Whether this is a host action, whose success envelope carries no result.
    #[must_use]
    pub fn is_host_action(&self) -> bool {
        matches!(self, Self::HostAction { .. })
    }
}

/// The shell's answer to a forwarded request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ForwardOutcome {
    /// The call succeeded (`result` is ignored for a host action).
    Ok {
        #[serde(default)]
        result: Value,
    },
    /// The Conn server answered with a domain error.
    RpcDomainError { error: Value },
    /// The connection to the Conn server failed.
    UpstreamConnectionError { error: String },
    /// The panel's thread has no Conn server connection.
    NoConnection,
    /// The host action queue is full.
    HostActionFull,
    /// The host action receiver is gone.
    HostActionClosed,
    /// The shell refused the request as malformed.
    BadRequest { message: String },
    /// The shell refused the request.
    Forbidden { message: String },
}

/// The text of [`ForwardOutcome::NoConnection`].
pub const NO_CONNECTION_ERROR: &str = "Not connected to a Conn server";

impl ForwardOutcome {
    /// The HTTP status and JSON body the page receives, exactly as the in-process bridge sends
    /// them (`web_host_bridge.rs`, `bridge.ts`).
    #[must_use]
    pub fn envelope(&self, host_action: bool) -> (u16, Value) {
        match self {
            Self::Ok { .. } if host_action => (200, json!({ "ok": true })),
            Self::Ok { result } => (200, json!({ "ok": true, "result": result })),
            Self::RpcDomainError { error } => {
                (200, json!({ "ok": false, "kind": "rpc", "error": error }))
            }
            Self::UpstreamConnectionError { error } => (
                502,
                json!({ "ok": false, "kind": "connection", "error": error }),
            ),
            Self::NoConnection => (
                503,
                json!({ "ok": false, "kind": "no_connection", "error": NO_CONNECTION_ERROR }),
            ),
            Self::HostActionFull => (429, json!({ "error": "Host action queue is full" })),
            Self::HostActionClosed => (503, json!({ "error": "Host action receiver closed" })),
            Self::BadRequest { message } => (400, json!({ "error": message })),
            Self::Forbidden { message } => (403, json!({ "error": message })),
        }
    }
}

/// The `/conn/events` stream's event names, exactly as pages subscribe to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SseEventName {
    #[serde(rename = "connection")]
    Connection,
    #[serde(rename = "orbit.tasks.status")]
    OrbitTasksStatus,
    #[serde(rename = "orbit.tasks.invalidation")]
    OrbitTasksInvalidation,
    #[serde(rename = "orbit.pull_requests.invalidation")]
    OrbitPullRequestsInvalidation,
    #[serde(rename = "pullRequests.linkedThreadRefresh")]
    PullRequestsLinkedThreadRefresh,
    #[serde(rename = "pullRequests.refresh")]
    PullRequestsRefresh,
    #[serde(rename = "orchestration.shell")]
    OrchestrationShell,
}

impl SseEventName {
    /// Every event name.
    pub const ALL: [Self; 7] = [
        Self::Connection,
        Self::OrbitTasksStatus,
        Self::OrbitTasksInvalidation,
        Self::OrbitPullRequestsInvalidation,
        Self::PullRequestsLinkedThreadRefresh,
        Self::PullRequestsRefresh,
        Self::OrchestrationShell,
    ];

    /// The name on the wire.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connection => "connection",
            Self::OrbitTasksStatus => "orbit.tasks.status",
            Self::OrbitTasksInvalidation => "orbit.tasks.invalidation",
            Self::OrbitPullRequestsInvalidation => "orbit.pull_requests.invalidation",
            Self::PullRequestsLinkedThreadRefresh => "pullRequests.linkedThreadRefresh",
            Self::PullRequestsRefresh => "pullRequests.refresh",
            Self::OrchestrationShell => "orchestration.shell",
        }
    }
}

/// One `/conn/events` event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseEvent {
    /// The event name.
    pub name: SseEventName,
    /// The event's JSON data.
    pub data: Value,
}

impl SseEvent {
    /// `event: <name>\ndata: <json>\n\n`.
    #[must_use]
    pub fn to_wire(&self) -> Vec<u8> {
        let data = serde_json::to_string(&self.data).unwrap_or_else(|_| "null".to_owned());
        format!("event: {}\ndata: {data}\n\n", self.name.as_str()).into_bytes()
    }
}

/// The Orbit Tasks feed's state, as `orbit.tasks.status` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitTasksStatus {
    Connecting,
    Live,
    #[default]
    Polling,
}

impl OrbitTasksStatus {
    /// The status on the wire.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Polling => "polling",
        }
    }
}

/// One response header (`conn_api_client::ApiHeader`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiHeader {
    pub name: String,
    pub value: String,
}

/// How [`ApiResponse::body`] holds the bytes (`conn_api_client::BodyEncoding`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BodyEncoding {
    Text,
    Base64,
}

/// An `/api/send` response (`conn_api_client::ApiResponse`). The body is not part of the JSON
/// metadata: it travels as the message's raw body, unescaped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiResponse {
    pub error: Option<String>,
    pub status: u16,
    pub status_text: String,
    pub url: String,
    pub headers: Vec<ApiHeader>,
    /// Carried as the message body.
    #[serde(skip)]
    pub body: String,
    pub body_encoding: BodyEncoding,
    pub size: u64,
    pub truncated: bool,
    pub duration_ms: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_allow_list_needs_the_switch_and_typed_dispatch() {
        let on = SessionCapabilities { api_send: true };
        let off = SessionCapabilities::default();
        assert!(
            is_conn_rpc_allowed(&on, "pullRequests.list", &json!({})),
            "listed"
        );
        assert!(
            !is_conn_rpc_allowed(&off, "pullRequests.list", &json!({})),
            "switch"
        );
        assert!(
            !is_conn_rpc_allowed(&on, "thread.delete", &json!({})),
            "unlisted"
        );
        assert!(
            is_conn_rpc_allowed(
                &on,
                "orchestration.dispatchCommand",
                &json!({"type": "thread.pull-request.link"})
            ),
            "allowed command"
        );
        assert!(
            !is_conn_rpc_allowed(
                &on,
                "orchestration.dispatchCommand",
                &json!({"type": "thread.delete"})
            ),
            "other command"
        );
    }

    #[test]
    fn host_actions_keep_their_checks() {
        let on = SessionCapabilities { api_send: true };
        let open = |url: &str| HostPanelAction::OpenExternal { url: url.into() };
        assert_eq!(
            validate_host_action(&on, &open("https://github.com/x")),
            Ok(()),
            "ok"
        );
        assert_eq!(
            validate_host_action(&SessionCapabilities::default(), &open("https://x.y")),
            Err((403, "Missing capability: api.send")),
            "switch"
        );
        // The in-process bridge's verdicts, input for input.
        for good in [
            "https:///evil.com",
            "http://localhost:8080/x",
            "https://[::1]/",
        ] {
            assert_eq!(validate_host_action(&on, &open(good)), Ok(()), "{good}");
        }
        for bad in [
            "https://host:99999/",
            "http://x:abc/",
            "https://[",
            "https://exa%20mple.com",
            "https://a<b>.com",
            "https://a^b.com/",
            "javascript:alert(1)",
            " https://x.y",
            "https://",
            "file:///etc",
        ] {
            assert_eq!(
                validate_host_action(&on, &open(bad)).map_err(|e| e.0),
                Err(400),
                "{bad}"
            );
        }
        // A prompt starts a thread under the same rules as it is sent: non-blank, bounded.
        let start: fn(String) -> HostPanelAction =
            |prompt| HostPanelAction::StartOrchestratorThread { prompt };
        let send: fn(String) -> HostPanelAction = |prompt| HostPanelAction::SendPrompt { prompt };
        let parsed: HostPanelAction = serde_json::from_value(json!({
            "action": "startOrchestratorThread", "prompt": "Triage task 42"
        }))
        .expect("startOrchestratorThread parses");
        assert_eq!(parsed, start("Triage task 42".into()), "wire shape");
        assert_eq!(validate_host_action(&on, &parsed), Ok(()), "valid prompt");
        assert_eq!(
            validate_host_action(&SessionCapabilities::default(), &parsed),
            Err((403, "Missing capability: api.send")),
            "start needs the switch"
        );
        for action in [start, send] {
            assert_eq!(
                validate_host_action(&on, &action("x".repeat(MAX_PROMPT_BYTES))),
                Ok(()),
                "at the limit"
            );
            for bad in [
                String::new(),
                " \n\t".into(),
                "x".repeat(MAX_PROMPT_BYTES + 1),
            ] {
                assert_eq!(
                    validate_host_action(&on, &action(bad)),
                    Err((400, "Invalid prompt payload")),
                    "blank or oversized"
                );
            }
        }
        let parsed: Result<HostPanelAction, _> = serde_json::from_value(json!({
            "action": "openPullRequestCode", "environmentId": "e", "projectId": "p",
            "host": "github.com", "repository": "o/n", "number": 1,
            "baseSha": "a".repeat(40), "headSha": "b".repeat(40),
            "file": {"changeType": "change", "oldPath": "a.rs", "newPath": "a.rs"},
            "surprise": true
        }));
        assert!(parsed.is_err(), "unknown fields are refused");
    }

    #[test]
    fn envelopes_match_the_in_process_bridge() {
        let ok = ForwardOutcome::Ok { result: json!([1]) };
        assert_eq!(
            ok.envelope(false),
            (200, json!({"ok": true, "result": [1]})),
            "rpc"
        );
        assert_eq!(ok.envelope(true), (200, json!({"ok": true})), "host action");
        assert_eq!(
            ForwardOutcome::NoConnection.envelope(false),
            (
                503,
                json!({"ok": false, "kind": "no_connection", "error": NO_CONNECTION_ERROR})
            ),
            "no connection"
        );
        let names: Vec<String> = SseEventName::ALL
            .iter()
            .map(|name| {
                serde_json::to_value(name)
                    .expect("name")
                    .as_str()
                    .expect("str")
                    .to_owned()
            })
            .collect();
        let expected: Vec<&str> = SseEventName::ALL.iter().map(|name| name.as_str()).collect();
        assert_eq!(names, expected, "serde and as_str agree");
    }
}
