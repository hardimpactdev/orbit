//! The relay routes of one bridge, after the token and the origin rule passed:
//! `POST /api/send`, `GET`/`POST /api/requests`, `GET /conn/events` and the forwarded
//! `POST /conn/rpc`, `/conn/pull-requests/diff` and `/conn/host-action`.

use crate::http::{JSON, Served, SessionShared, json_error, response};
use crate::mcp::{self, Refusal};
use crate::nodes::{self, Relay};
use crate::relay::{Capture, ForwardFailure, ForwardResult, RelayEvent};
use crate::sse;
use conn_api_client::store::{ApiProjectRequests, read_project_from_file, write_project_to_file};
use conn_orbit::panels::bridge_guard::{Screening, is_routing_header, screen_destination};
use conn_panel_service_proto::{
    ApiHeader, ApiResponse, BodyEncoding, ForwardKind, HostPanelAction, PullRequestDiffInput,
    is_conn_rpc_allowed, validate_host_action,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tokio::net::TcpStream;
use tokio::sync::oneshot;

/// Cap on a forwarded request's body.
pub(crate) const MAX_FORWARD_BODY_BYTES: usize = 4 * 1024 * 1024;
const MISSING_SWITCH: &str = "Missing capability: api.send";
/// The refusal of a legacy assignment no shell can confirm.
pub(crate) const ASSIGN_DETACHED: &str =
    "Reopen the MCP panel: no window holds it, so the assignment was not run.";

/// One admitted request: its session, what the session serves, its `Origin` and CORS headers.
pub(crate) struct Request<'a> {
    pub(crate) shared: &'a SessionShared,
    pub(crate) served: &'a Served,
    pub(crate) origin: Option<&'a str>,
    pub(crate) cors: &'a str,
}

impl Request<'_> {
    fn json(&self, status: u16, body: &Value) -> Vec<u8> {
        let bytes =
            serde_json::to_vec(body).unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
        response(status, Some(JSON), self.cors, &bytes)
    }

    fn error(&self, status: u16, message: &str) -> Vec<u8> {
        json_error(status, self.cors, message)
    }

    fn api_send_enabled(&self) -> bool {
        self.served.config.capabilities.api_send
    }
}

/// `POST /api/send`: relays the page's request as it wrote it, never following a redirect,
/// after the Hub guard. The response always goes back to the page; the shell sees it only if
/// the session still observes responses for the same page when it completes.
pub(crate) async fn api_send(request: &Request<'_>, body: &[u8]) -> Vec<u8> {
    if !request.api_send_enabled() {
        return request.error(403, MISSING_SWITCH);
    }
    let mut api_request = match serde_json::from_slice::<conn_api_client::ApiRequest>(body) {
        Ok(api_request) => api_request,
        Err(err) => return request.error(400, &format!("Invalid request payload: {err}")),
    };
    let relay = &request.shared.relay;
    let screening = {
        let headers = api_request
            .headers
            .iter()
            .map(|header| (header.name.as_str(), header.value.as_str()));
        screen_destination(&api_request.url, headers, &relay.hub).await
    };
    if let Screening::Hub(verdict) = screening {
        api_request
            .headers
            .retain(|header| !is_routing_header(&header.name));
        if let Err(refusal) = verdict {
            return request.error(403, &refusal.to_string());
        }
    }
    // Who asked, as it is now: a page or context that changed by the end gets no observation.
    let config = &request.served.config;
    let capture = Capture {
        upstream_key: config.upstream_key.clone(),
        context_key: config.context_key.clone(),
        registration_id: config.registration_id.clone(),
        request_origin: request.origin.map(str::to_owned),
    };
    let api_response = match relay.api_client() {
        Ok(client) => client.send(&api_request).await,
        Err(err) => conn_api_client::ApiResponse::failure(&api_request.url, err, 0.0),
    };
    if config.observe_api_responses
        && request.served.requests.is_some()
        && carries_toolbar_metadata(&api_response)
    {
        // Never waits: a busy core drops the observation, never the response.
        let _ = relay.events.try_send(RelayEvent::ApiObserved {
            session_id: request.shared.session_id,
            capture,
            method: api_request.method.clone(),
            url: api_request.url.clone(),
            response: observed(&api_response),
        });
    }
    match serde_json::to_vec(&api_response) {
        Ok(bytes) => response(200, Some(JSON), request.cors, &bytes),
        Err(_) => request.error(500, "Failed to serialize response"),
    }
}

/// Whether the toolbar can use this response: a success carrying `x-toolbar` or
/// `x-toolbar-summary`. Nothing else is observed.
fn carries_toolbar_metadata(response: &conn_api_client::ApiResponse) -> bool {
    response.error.is_none()
        && response.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("x-toolbar")
                || header.name.eq_ignore_ascii_case("x-toolbar-summary")
        })
}

/// The response's metadata for the shell. The body stays with the page: the toolbar reads
/// only headers, so no response body crosses the service's IPC.
fn observed(response: &conn_api_client::ApiResponse) -> ApiResponse {
    ApiResponse {
        error: response.error.clone(),
        status: response.status,
        status_text: response.status_text.clone(),
        url: response.url.clone(),
        headers: response
            .headers
            .iter()
            .map(|header| ApiHeader {
                name: header.name.clone(),
                value: header.value.clone(),
            })
            .collect(),
        body: String::new(),
        body_encoding: match response.body_encoding {
            conn_api_client::BodyEncoding::Text => BodyEncoding::Text,
            conn_api_client::BodyEncoding::Base64 => BodyEncoding::Base64,
        },
        size: response.size,
        truncated: response.truncated,
        duration_ms: response.duration_ms,
    }
}

/// The body of `POST /api/requests`: the scope the page read, and that project's requests.
#[derive(Deserialize)]
struct SaveRequests {
    scope: String,
    /// What the page last read or saved for this scope; edits merge against it by request id.
    #[serde(default)]
    base: Option<ApiProjectRequests>,
    project: ApiProjectRequests,
}

/// `GET` answers `{ scope, project }` for the current project (`scope: null` without one).
/// `POST` merges one held project's requests and answers `{ ok, project }`.
pub(crate) async fn requests(request: &Request<'_>, get: bool, body: &[u8]) -> Vec<u8> {
    let Some((access, allowed_origin)) = &request.served.requests else {
        return request.error(404, "Not found");
    };
    // Only the authorized page: another origin holding a leaked token gets nothing.
    if request
        .origin
        .is_some_and(|origin| origin != allowed_origin)
    {
        return request.error(403, "Origin not allowed");
    }
    access.used.store(true, Ordering::Release);
    let stores = &request.shared.relay.stores;
    let path = access.path.clone();
    if get {
        stores
            .wait_for_closes(&path, request.shared.session_id)
            .await;
        let (current, key) = access.current();
        let file = path.clone();
        let read = stores
            .run(&path, move || {
                key.and_then(|key| read_project_from_file(&file, &key))
            })
            .await;
        return match read {
            Some(project) => request.json(200, &json!({ "scope": current, "project": project })),
            None => request.error(500, "Could not read requests"),
        };
    }
    let save = match serde_json::from_slice::<SaveRequests>(body) {
        Ok(save) => save,
        Err(err) => return request.error(400, &format!("Invalid requests payload: {err}")),
    };
    let Some(key) = access.held_key(&save.scope) else {
        return request.error(409, "Requests scope is not this panel's project");
    };
    let file = path.clone();
    let written = stores
        .run(&path, move || {
            write_project_to_file(&file, &key, save.base.as_ref(), save.project)
        })
        .await;
    match written {
        Some(Ok(merged)) => request.json(200, &json!({ "ok": true, "project": merged })),
        Some(Err(err)) => request.error(500, &format!("Could not save requests: {err}")),
        None => request.error(500, "Could not save requests"),
    }
}

/// `GET /conn/events`: `None` once the stream was served and closed, or the refusal.
pub(crate) async fn events(stream: &mut TcpStream, request: &Request<'_>) -> Option<Vec<u8>> {
    if !request.api_send_enabled() {
        return Some(request.error(403, MISSING_SWITCH));
    }
    let shared = request.shared;
    let Some(registration) = shared.sse.register(request.origin.map(str::to_owned)) else {
        return Some(request.error(429, "Too many concurrent event streams"));
    };
    // An update that revoked the page between the check and the registration ended no stream
    // of it yet: look again.
    let served = shared.served();
    if !served.admits_events(request.origin) {
        return Some(request.error(403, MISSING_SWITCH));
    }
    let initial = [
        sse::connection_event(served.config.upstream_connected),
        sse::status_event(served.config.orbit_tasks_status),
    ];
    sse::serve(stream, request.cors, &initial, registration).await;
    None
}

/// The forwarded routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForwardRoute {
    Rpc,
    PullRequestDiff,
    HostAction,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnRpcRequest {
    method: String,
    #[serde(default)]
    payload: Value,
}

/// Checks and parses a forwarded request; the refusal is the page's answer.
fn parse_forward(
    request: &Request<'_>,
    route: ForwardRoute,
    body: &[u8],
) -> Result<ForwardKind, Vec<u8>> {
    let capabilities = &request.served.config.capabilities;
    if !capabilities.api_send {
        return Err(request.error(403, MISSING_SWITCH));
    }
    if body.len() > MAX_FORWARD_BODY_BYTES {
        return Err(request.error(413, "Request payload too large"));
    }
    match route {
        ForwardRoute::Rpc => {
            let rpc = serde_json::from_slice::<ConnRpcRequest>(body)
                .map_err(|err| request.error(400, &format!("Invalid RPC payload: {err}")))?;
            let payload = if rpc.payload.is_null() {
                json!({})
            } else {
                rpc.payload
            };
            if !is_conn_rpc_allowed(capabilities, &rpc.method, &payload) {
                return Err(request.error(403, "Method not allowed for panels"));
            }
            Ok(ForwardKind::Rpc {
                method: rpc.method,
                payload,
            })
        }
        ForwardRoute::PullRequestDiff => {
            let input = serde_json::from_slice::<PullRequestDiffInput>(body).map_err(|err| {
                request.error(400, &format!("Invalid pull request diff input: {err}"))
            })?;
            Ok(ForwardKind::PullRequestDiff { input })
        }
        ForwardRoute::HostAction => {
            let action = serde_json::from_slice::<HostPanelAction>(body)
                .map_err(|err| request.error(400, &format!("Invalid host action: {err}")))?;
            validate_host_action(capabilities, &action)
                .map_err(|(status, message)| request.error(status, message))?;
            Ok(ForwardKind::HostAction { action })
        }
    }
}

/// The page's answer for a request the service ended.
pub(crate) fn failure_body(failure: ForwardFailure) -> (u16, Value) {
    let (status, kind, error) = failure.describe();
    (status, json!({ "ok": false, "kind": kind, "error": error }))
}

/// `POST /conn/rpc`, `/conn/pull-requests/diff`, `/conn/host-action`: checked here, performed
/// by the shell, answered with the in-process bridge's status and envelope.
pub(crate) async fn forward(request: &Request<'_>, route: ForwardRoute, body: &[u8]) -> Vec<u8> {
    let kind = match parse_forward(request, route, body) {
        Ok(kind) => kind,
        Err(refusal) => return refusal,
    };
    let host_action = kind.is_host_action();
    let config = &request.served.config;
    let (reply, answer) = oneshot::channel();
    let sent = request
        .shared
        .relay
        .events
        .send(RelayEvent::Forward {
            session_id: request.shared.session_id,
            upstream_key: config.upstream_key.clone(),
            context_key: config.context_key.clone(),
            origin: request.origin.map(str::to_owned),
            request: kind,
            reply,
        })
        .await;
    let result = match sent {
        Ok(()) => answer
            .await
            .unwrap_or(ForwardResult::Failed(ForwardFailure::SessionClosed)),
        Err(_) => ForwardResult::Failed(ForwardFailure::SessionClosed),
    };
    let (status, body) = match result {
        ForwardResult::Outcome(outcome) => outcome.envelope(host_action),
        ForwardResult::Failed(failure) => failure_body(failure),
    };
    request.json(status, &body)
}

/// `POST /mcp`: one [`conn_mcp_client::bridge::McpBridgeAction`], answered with its reply.
/// `403` without the bridge switch, `400` for an action that does not parse, `410` when the
/// session's host is torn down while the action runs. A legacy assignment needs a shell to hold
/// the session: the user confirms it in that shell's window.
pub(crate) async fn mcp(request: &Request<'_>, body: &[u8]) -> Vec<u8> {
    let host = request.shared.mcp().filter(|_| request.api_send_enabled());
    let Some(host) = host else {
        return request.error(403, MISSING_SWITCH);
    };
    let Ok(action) = serde_json::from_slice::<conn_mcp_client::bridge::McpBridgeAction>(body)
    else {
        return request.error(400, "Invalid MCP action");
    };
    let reply = if matches!(
        action,
        conn_mcp_client::bridge::McpBridgeAction::AssignLegacyServers { .. }
    ) && !request.shared.attached()
    {
        mcp::failed(ASSIGN_DETACHED)
    } else {
        match host.dispatch(action).await {
            Ok(reply) => reply,
            Err(Refusal::Revoked) => return request.error(410, "The MCP host was closed"),
        }
    };
    match serde_json::to_vec(&reply) {
        Ok(bytes) => response(200, Some(JSON), request.cors, &bytes),
        Err(_) => request.error(500, "Failed to serialize response"),
    }
}

/// The Nodes relay's gate: the relay a trusted route started, and a page at exactly the
/// mounted origin. Stricter than the bridge-wide rule, it refuses a request with no `Origin`.
pub(crate) fn nodes_gate(
    shared: &SessionShared,
    served: &Served,
    origin: Option<&str>,
) -> Result<Relay, nodes::Rejection> {
    let relay = shared
        .nodes()
        .filter(|_| served.config.capabilities.api_send)
        .ok_or((403, "Nodes relay grant required"))?;
    if origin != Some(served.mounted_origin.as_str()) {
        return Err((403, "Mounted panel origin required"));
    }
    Ok(relay)
}

/// `GET /api/desktop-nodes/status` and `POST /api/desktop-nodes/{detach,select,pair}` past
/// [`nodes_gate`]; a control body is at most 512 bytes.
pub(crate) fn nodes(
    request: &Request<'_>,
    method: &str,
    path: &str,
    content_length: usize,
    gate: Result<Relay, nodes::Rejection>,
    body: &[u8],
) -> Vec<u8> {
    let result = gate.and_then(|relay| match (method, path) {
        ("GET", "/api/desktop-nodes/status") => Ok(relay.status()),
        ("POST", _) if content_length <= nodes::MAX_CONTROL_BYTES => relay.command(path, body),
        ("POST", _) => Err((413, "Request too large")),
        _ => Err((404, "Unknown Nodes relay control")),
    });
    match result {
        Ok(status) => match serde_json::to_vec(&status) {
            Ok(bytes) => response(200, Some("application/json"), request.cors, &bytes),
            Err(_) => request.error(500, "Failed to serialize status"),
        },
        Err((status, message)) => request.error(status, message),
    }
}
