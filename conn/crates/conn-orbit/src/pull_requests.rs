//! Orbit Hub Pull Requests client over any [`HubTransport`].
//!
//! Reads the fleet-wide projected PR inbox (`GET /api/v1/pull-requests`), direct link lookup
//! (`GET /api/v1/pull-requests/lookup`), detail/activity/diff/file-contents views
//! (`GET /api/v1/pull-requests/{project}/{number}`), and manual sync triggers
//! (`POST /api/v1/pull-requests/refresh`).

use std::sync::Arc;

pub use orbit_github_pr::wire::{
    HubPullRequestEntry, HubPullRequestListResponse, HubPullRequestLookupResponse,
    HubPullRequestRefreshResponse, HubPullRequestViewResponse, HubPullRequestsSyncStatus,
    PullRequestActor, PullRequestLabel, PullRequestState,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::client::{TasksError, TasksErrorReason, TasksResult};
use super::hub::{HubError, HubRequest, HubTransport, OrbitHub};
use super::tasks::decode_error_envelope;

/// Filter parameters for `GET /api/v1/pull-requests`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullRequestsListQuery {
    /// Optional state filter (`open`, `closed`, `merged`, `all`).
    pub state: Option<String>,
    /// Optional Orbit project slug or numeric ID filter.
    pub project: Option<String>,
    /// Optional search query matching title, branch, author, repository, or `#number`.
    pub q: Option<String>,
    /// Page size limit (Hub clamps to `1..=200`).
    pub limit: Option<u32>,
    /// Opaque keyset pagination cursor from a previous response.
    pub cursor: Option<String>,
}

/// View selector for `GET /api/v1/pull-requests/{project}/{number}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PullRequestViewKind {
    #[default]
    Detail,
    Activity,
    Diff,
    FileContents,
}

impl PullRequestViewKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Detail => "detail",
            Self::Activity => "activity",
            Self::Diff => "diff",
            Self::FileContents => "file_contents",
        }
    }
}

/// Query parameters for `GET /api/v1/pull-requests/{project}/{number}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullRequestViewQuery {
    pub view: PullRequestViewKind,
    pub commit: Option<String>,
    pub cursor: Option<String>,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub change_type: Option<String>,
}

const ERROR_REASONS: [(u16, &str, TasksErrorReason); 5] = [
    (403, "peer.identity_unknown", TasksErrorReason::NotANode),
    (
        403,
        "node_access.required",
        TasksErrorReason::AccessRequired,
    ),
    (
        409,
        "extension.disabled",
        TasksErrorReason::ExtensionDisabled,
    ),
    (404, "http.404", TasksErrorReason::NotFound),
    (404, "not_found", TasksErrorReason::NotFound),
];

/// Non-secret GitHub auth & write readiness status from `GET /api/v1/github/oauth/status`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubGitHubAuthStatus {
    pub connected: bool,
    pub oauth_connected: bool,
    pub personal_auth_configured: bool,
    pub app_oauth_configured: bool,
    #[serde(default)]
    pub login: Option<String>,
    #[serde(default)]
    pub personal_login: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    pub node: String,
    pub node_write_granted: bool,
    pub can_write: bool,
}

/// Start-OAuth reply from `POST /api/v1/github/oauth/start`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HubGitHubOAuthStart {
    pub authorize_url: String,
    pub expires_at: String,
}

/// Client for Orbit Hub's Pull Requests API.
#[derive(Clone)]
pub struct OrbitPullRequestsClient {
    transport: Arc<dyn HubTransport>,
}

impl std::fmt::Debug for OrbitPullRequestsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitPullRequestsClient")
            .finish_non_exhaustive()
    }
}

impl OrbitPullRequestsClient {
    #[must_use]
    pub fn new(transport: Arc<dyn HubTransport>) -> Self {
        Self { transport }
    }

    /// A client for the live Hub at `https://hub.orbit`.
    pub fn live() -> Result<Self, HubError> {
        Ok(Self::new(Arc::new(OrbitHub::new()?)))
    }

    async fn read_data<T: DeserializeOwned>(&self, request: HubRequest) -> TasksResult<T> {
        let path = request.path.clone();
        let response = self
            .transport
            .send(request)
            .await
            .map_err(|cause| TasksError {
                reason: TasksErrorReason::Unreachable,
                message: format!("The Orbit Hub did not answer: {cause}"),
            })?;
        let body = serde_json::from_str::<Value>(&response.body).unwrap_or(Value::Null);
        if !(200..300).contains(&response.status) {
            let envelope = decode_error_envelope(&body);
            let reason = ERROR_REASONS
                .iter()
                .find(|(status, code, _)| {
                    *status == response.status
                        && envelope.as_ref().is_some_and(|(found, _)| found == code)
                })
                .map_or(TasksErrorReason::Unreachable, |(_, _, reason)| *reason);
            return Err(TasksError {
                reason,
                message: envelope.map_or_else(
                    || format!("The Orbit Hub answered {}.", response.status),
                    |(_, message)| message,
                ),
            });
        }
        let Some(data) = body.get("data") else {
            return Err(TasksError {
                reason: TasksErrorReason::InvalidResponse,
                message: format!("The Orbit Hub sent an unexpected {path} response."),
            });
        };
        serde_path_to_error::deserialize(data).map_err(|detail| TasksError {
            reason: TasksErrorReason::InvalidResponse,
            message: format!("The Orbit Hub sent an unexpected {path} response ({detail})."),
        })
    }

    /// Lists projected pull requests from `GET /api/v1/pull-requests`.
    pub async fn list_pull_requests(
        &self,
        query: &PullRequestsListQuery,
    ) -> TasksResult<HubPullRequestListResponse> {
        let mut request = HubRequest::get("/pull-requests").at_root();
        if let Some(state) = query.state.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("state", state);
        }
        if let Some(project) = query.project.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("project", project);
        }
        if let Some(q) = query.q.as_deref().filter(|value| !value.trim().is_empty()) {
            request = request.with_query("q", q.trim());
        }
        if let Some(limit) = query.limit {
            request = request.with_query("limit", limit.to_string());
        }
        if let Some(cursor) = query.cursor.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("cursor", cursor);
        }
        self.read_data(request).await
    }

    /// Resolves a pull request by repository + number via `GET /api/v1/pull-requests/lookup`.
    pub async fn lookup_pull_request(
        &self,
        repository: &str,
        number: i64,
        host: Option<&str>,
    ) -> TasksResult<HubPullRequestLookupResponse> {
        let mut request = HubRequest::get("/pull-requests/lookup")
            .at_root()
            .with_query("repository", repository)
            .with_query("number", number.to_string());
        if let Some(host) = host.filter(|value| !value.trim().is_empty()) {
            request = request.with_query("host", host.trim());
        }
        self.read_data(request).await
    }

    /// Reads one view (`detail`, `activity`, `diff`, `file_contents`) of a pull request via
    /// `GET /api/v1/pull-requests/{project}/{number}`.
    pub async fn show_pull_request_view(
        &self,
        project: &str,
        number: i64,
        query: &PullRequestViewQuery,
    ) -> TasksResult<HubPullRequestViewResponse> {
        let encoded_project = orbit_github_pr::normalize::encode_component(project);
        let mut request = HubRequest::get(format!("/pull-requests/{encoded_project}/{number}"))
            .at_root()
            .with_query("view", query.view.as_str());
        if let Some(commit) = query.commit.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("commit", commit);
        }
        if let Some(cursor) = query.cursor.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("cursor", cursor);
        }
        if let Some(old_path) = query.old_path.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("old_path", old_path);
        }
        if let Some(new_path) = query.new_path.as_deref().filter(|value| !value.is_empty()) {
            request = request.with_query("new_path", new_path);
        }
        if let Some(change_type) = query
            .change_type
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            request = request.with_query("change_type", change_type);
        }
        self.read_data(request).await
    }

    /// Requests a background refresh of the Hub pull request projection via
    /// `POST /api/v1/pull-requests/refresh`.
    pub async fn refresh_pull_requests(
        &self,
        project: Option<&str>,
    ) -> TasksResult<HubPullRequestRefreshResponse> {
        let body = match project.filter(|value| !value.trim().is_empty()) {
            Some(project) => json!({ "project": project.trim() }),
            None => json!({}),
        };
        let request = HubRequest::post("/pull-requests/refresh")
            .at_root()
            .with_body(body.to_string());
        self.read_data(request).await
    }

    /// Reads the caller's GitHub OAuth / personal auth & write readiness (`GET /api/v1/github/oauth/status`).
    pub async fn github_auth_status(&self) -> TasksResult<HubGitHubAuthStatus> {
        self.read_data(HubRequest::get("/github/oauth/status").at_root())
            .await
    }

    /// Starts user-to-server GitHub OAuth with PKCE (`POST /api/v1/github/oauth/start`),
    /// returning the browser `authorize_url` (HTTP-only; never relayed through CEF).
    pub async fn start_github_oauth(&self) -> TasksResult<HubGitHubOAuthStart> {
        self.read_data(
            HubRequest::post("/github/oauth/start")
                .at_root()
                .with_body("{}".to_owned()),
        )
        .await
    }

    /// Disconnects the caller profile's GitHub OAuth credentials (`DELETE /api/v1/github/oauth`).
    pub async fn disconnect_github_oauth(&self) -> TasksResult<Value> {
        self.read_data(HubRequest::delete("/github/oauth").at_root())
            .await
    }

    /// Saves encrypted personal GitHub credentials on Hub for non-App projects
    /// (`PUT /api/v1/github/personal-auth`).
    pub async fn set_github_personal_auth(&self, value: &str) -> TasksResult<Value> {
        self.read_data(
            HubRequest::put("/github/personal-auth")
                .at_root()
                .with_body(json!({ "value": value }).to_string()),
        )
        .await
    }

    /// Deletes stored personal GitHub credentials on Hub (`DELETE /api/v1/github/personal-auth`).
    pub async fn delete_github_personal_auth(&self) -> TasksResult<Value> {
        self.read_data(HubRequest::delete("/github/personal-auth").at_root())
            .await
    }

    /// Executes a pull request write mutation (`actions`, `comment`, `review`, `reply`,
    /// `resolution`, `reaction`, `edit`) via `POST /api/v1/pull-requests/{project}/{number}/{endpoint}`.
    pub async fn post_pull_request_write(
        &self,
        project: &str,
        number: i64,
        endpoint: &str,
        payload: &Value,
    ) -> TasksResult<Value> {
        let encoded_project = orbit_github_pr::normalize::encode_component(project);
        let encoded_endpoint = orbit_github_pr::normalize::encode_component(endpoint);
        let request = HubRequest::post(format!(
            "/pull-requests/{encoded_project}/{number}/{encoded_endpoint}"
        ))
        .at_root()
        .with_body(payload.to_string());
        self.read_data(request).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::hub::{BoxFuture, HubMethod, HubResponse};

    struct MockHub {
        status: u16,
        body: Value,
        seen: Mutex<Vec<HubRequest>>,
    }

    impl MockHub {
        fn ok(body: Value) -> Arc<Self> {
            Arc::new(Self {
                status: 200,
                body,
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<HubRequest> {
            self.seen
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    impl HubTransport for MockHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            if let Ok(mut guard) = self.seen.lock() {
                guard.push(request);
            }
            let response = HubResponse {
                status: self.status,
                body: self.body.to_string(),
            };
            Box::pin(async move { Ok(response) })
        }
    }

    fn sample_entry() -> Value {
        json!({
            "projectId": "78",
            "projectSlug": "orbit",
            "projectTitle": "Orbit",
            "projectCode": "OR",
            "repositoryId": 999,
            "host": "github.com",
            "repository": "hardimpactdev/orbit",
            "number": 388,
            "title": "Hub-backed Pull Requests",
            "url": "https://github.com/hardimpactdev/orbit/pull/388",
            "state": "open",
            "isDraft": false,
            "headBranch": "feat/hub-pull-requests",
            "headSha": "0123456789abcdef0123456789abcdef01234567",
            "baseBranch": "main",
            "author": { "login": "nckrtl" },
            "labels": [],
            "requestedReviewers": [],
            "requestedTeams": [],
            "reviewDecision": "approved",
            "checksState": "passing",
            "mergeability": "mergeable",
            "additions": 42,
            "deletions": 7,
            "changedFiles": 3,
            "commentCount": 1,
            "viewerReviewRequested": false,
            "createdAt": "2026-12-17T10:00:00Z",
            "updatedAt": "2026-12-17T12:00:00Z",
            "syncedAt": "2026-12-17T12:01:00Z"
        })
    }

    /// An older Hub sends none of these fields, and a newer one leaves out what it does not know.
    #[tokio::test]
    async fn lists_entries_with_and_without_check_counts_and_task() {
        let mut full = sample_entry();
        full["checkCounts"] = json!({"passed": 4, "total": 7});
        full["isInMergeQueue"] = json!(true);
        full["mergeQueuePosition"] = json!(2);
        full["task"] = json!({"id": 1238, "number": 12, "projectCode": "OR", "tokens": 1237});
        let hub = MockHub::ok(json!({"data": {
            "entries": [sample_entry(), full],
            "truncated": false,
            "canWrite": false,
            "sync": {"trackedProjects": 1, "syncedProjects": 1, "degraded": false}
        }}));
        let list = OrbitPullRequestsClient::new(hub)
            .list_pull_requests(&PullRequestsListQuery::default())
            .await
            .unwrap_or_else(|err| panic!("list failed: {err}"));
        let [plain, full] = &list.entries[..] else {
            panic!("expected two entries: {:?}", list.entries);
        };
        assert_eq!((plain.check_counts, &plain.task), (None, &None));
        let place =
            |entry: &HubPullRequestEntry| (entry.is_in_merge_queue, entry.merge_queue_position);
        assert_eq!(
            (place(plain), place(full)),
            ((None, None), (Some(true), Some(2)))
        );
        assert_eq!(
            full.check_counts
                .map(|counts| (counts.passed, counts.total)),
            Some((4, 7))
        );
        assert_eq!(full.task.as_ref().and_then(|task| task.tokens), Some(1237));
    }

    #[tokio::test]
    async fn lists_looks_up_views_and_refreshes_pull_requests() {
        let list_gw = MockHub::ok(json!({
            "data": {
                "entries": [sample_entry()],
                "truncated": false,
                "nextCursor": null,
                "viewerLogin": null,
                "canWrite": false,
                "sync": {
                    "trackedProjects": 1,
                    "syncedProjects": 1,
                    "lastSyncedAt": "2026-12-17T12:01:00Z",
                    "degraded": false
                }
            }
        }));
        let list = OrbitPullRequestsClient::new(list_gw.clone())
            .list_pull_requests(&PullRequestsListQuery {
                state: Some("open".to_owned()),
                project: Some("orbit".to_owned()),
                q: Some("hub".to_owned()),
                limit: Some(25),
                cursor: None,
            })
            .await
            .unwrap_or_else(|err| panic!("list failed: {err}"));
        assert_eq!(list.entries.len(), 1, "expected one entry");
        assert_eq!(list.entries[0].number, 388, "expected PR #388");
        let req = &list_gw.seen()[0];
        assert!(req.root, "must hit /api/v1/pull-requests at root");
        assert_eq!(req.path, "/pull-requests", "path mismatch");
        assert_eq!(req.query.get("state").map(String::as_str), Some("open"));
        assert_eq!(req.query.get("project").map(String::as_str), Some("orbit"));
        assert_eq!(req.query.get("q").map(String::as_str), Some("hub"));
        assert_eq!(req.query.get("limit").map(String::as_str), Some("25"));

        let lookup_gw = MockHub::ok(json!({ "data": { "entry": sample_entry() } }));
        let lookup = OrbitPullRequestsClient::new(lookup_gw.clone())
            .lookup_pull_request("hardimpactdev/orbit", 388, Some("github.com"))
            .await
            .unwrap_or_else(|err| panic!("lookup failed: {err}"));
        assert_eq!(lookup.entry.project_slug, "orbit", "project slug mismatch");
        assert_eq!(lookup_gw.seen()[0].path, "/pull-requests/lookup");

        let view_gw = MockHub::ok(json!({
            "data": {
                "projectSlug": "orbit",
                "projectId": "78",
                "host": "github.com",
                "repository": "hardimpactdev/orbit",
                "number": 388,
                "view": "diff",
                "canWrite": false,
                "data": { "files": [] }
            }
        }));
        let view = OrbitPullRequestsClient::new(view_gw.clone())
            .show_pull_request_view(
                "orbit",
                388,
                &PullRequestViewQuery {
                    view: PullRequestViewKind::Diff,
                    cursor: Some("10".to_owned()),
                    ..PullRequestViewQuery::default()
                },
            )
            .await
            .unwrap_or_else(|err| panic!("view failed: {err}"));
        assert_eq!(view.view, "diff", "view mismatch");
        assert_eq!(view_gw.seen()[0].path, "/pull-requests/orbit/388");
        assert_eq!(
            view_gw.seen()[0].query.get("view").map(String::as_str),
            Some("diff")
        );

        let refresh_gw = MockHub::ok(json!({
            "data": {
                "queued": true,
                "sync": {
                    "trackedProjects": 1,
                    "syncedProjects": 1,
                    "lastSyncedAt": null,
                    "degraded": false
                }
            }
        }));
        let refreshed = OrbitPullRequestsClient::new(refresh_gw.clone())
            .refresh_pull_requests(Some("orbit"))
            .await
            .unwrap_or_else(|err| panic!("refresh failed: {err}"));
        assert!(refreshed.queued, "expected queued = true");
        assert_eq!(refresh_gw.seen()[0].method, HubMethod::Post);
        assert_eq!(refresh_gw.seen()[0].path, "/pull-requests/refresh");
    }
}
