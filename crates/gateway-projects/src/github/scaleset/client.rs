//! Typed HTTP client implementing official `actions/scaleset` v0.5.0 protocol endpoints
//! (`api-version=6.0-preview`).

use std::time::Duration;

use laravel::http::client::{self, PendingRequest, reqwest::Method};
use orbit_proto::scaleset::JitConfig;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::auth::ActionsAdminAuth;
use super::{RedactedSecret, ScaleSetError, validate_actions_url};
use crate::github::{BODY_LIMIT, CONNECT_TIMEOUT, READ_TIMEOUT, request, send};

/// Official `actions/scaleset` v0.5.0 API version query parameter and header suffix.
pub const API_VERSION: &str = "6.0-preview";

/// Default GitHub organization runner group ID (`Default`).
pub const DEFAULT_RUNNER_GROUP_ID: i64 = 1;

const USER_AGENT: &str = "actions-scaleset/0.5.0 orbit-gateway";
const ACCEPT_SCALESET: &str = "application/json; api-version=6.0-preview";
const SCALESET_LONG_POLL_TIMEOUT_CAP: Duration = Duration::from_secs(60);

/// A runner scale set label (`actions/scaleset` v0.5.0 `Label`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleSetLabel {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// Runner scale set settings (`actions/scaleset` v0.5.0 `RunnerSetting`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerSetting {
    pub disable_update: bool,
}

/// A GitHub Actions Runner Scale Set (`actions/scaleset` v0.5.0 `RunnerScaleSet`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerScaleSet {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub runner_group_id: i64,
    #[serde(default)]
    pub labels: Vec<ScaleSetLabel>,
}

/// A Scale Set message session (`actions/scaleset` v0.5.0 `RunnerScaleSetSession`).
/// `message_queue_access_token` is redacted in `Debug`.
#[derive(Clone)]
pub struct ScaleSetSession {
    pub session_id: String,
    pub owner_name: String,
    pub message_queue_url: Url,
    pub message_queue_access_token: RedactedSecret,
}

impl std::fmt::Debug for ScaleSetSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScaleSetSession")
            .field("session_id", &self.session_id)
            .field("owner_name", &self.owner_name)
            .field("message_queue_url", &self.message_queue_url.as_str())
            .finish_non_exhaustive()
    }
}

/// Common fields carried by `JobAvailable`, `JobAssigned`, `JobStarted`, and `JobCompleted`
/// messages inside `RunnerScaleSetJobMessages` (`actions/scaleset` v0.5.0).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobMessageBase {
    pub message_type: String,
    pub runner_request_id: i64,
    #[serde(default)]
    pub repository_name: String,
    #[serde(default)]
    pub owner_name: String,
    #[serde(default)]
    pub job_id: String,
    #[serde(default)]
    pub job_display_name: String,
    #[serde(default)]
    pub workflow_run_id: i64,
    #[serde(default)]
    pub job_workflow_ref: String,
    #[serde(default)]
    pub event_name: String,
    #[serde(default)]
    pub request_labels: Vec<String>,
    #[serde(default)]
    pub runner_id: Option<i64>,
    #[serde(default)]
    pub runner_name: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
}

/// Parsed typed job event from a `RunnerScaleSetJobMessages` envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobMessage {
    Available(JobMessageBase),
    Assigned(JobMessageBase),
    Started(JobMessageBase),
    Completed(JobMessageBase),
    Unknown(String),
}

impl JobMessage {
    fn from_base(base: JobMessageBase) -> Self {
        match base.message_type.as_str() {
            "JobAvailable" => Self::Available(base),
            "JobAssigned" => Self::Assigned(base),
            "JobStarted" => Self::Started(base),
            "JobCompleted" => Self::Completed(base),
            other => Self::Unknown(other.to_owned()),
        }
    }
}

/// One decoded Scale Set queue message (`actions/scaleset` v0.5.0 `RunnerScaleSetMessage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleSetMessage {
    pub message_id: i64,
    pub message_type: String,
    pub jobs: Vec<JobMessage>,
}

/// Ephemeral runner metadata returned by `generatejitconfig`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RunnerInfo {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub ephemeral: bool,
}

/// Result of `generatejitconfig`: runner metadata plus redacted one-use [`JitConfig`].
#[derive(Debug, Clone)]
pub struct GeneratedJitConfig {
    pub runner: RunnerInfo,
    pub jit_config: JitConfig,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: serde::Deserialize<'de>"))]
struct ListValue<T> {
    #[serde(default = "Vec::new")]
    value: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSession {
    session_id: String,
    #[serde(default)]
    owner_name: String,
    message_queue_url: String,
    message_queue_access_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMessage {
    message_id: i64,
    message_type: String,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawJitConfig {
    runner: RunnerInfo,
    #[serde(rename = "encodedJITConfig")]
    encoded_jit_config: String,
}

/// Hardened HTTP client for the Actions Service Scale Set API.
pub struct ScaleSetClient {
    github_api: String,
    actions_url: Url,
    admin_token: RedactedSecret,
}

impl ScaleSetClient {
    /// Creates a client bound to a validated [`ActionsAdminAuth`].
    #[must_use]
    pub fn new(github_api: String, auth: ActionsAdminAuth) -> Self {
        Self {
            github_api,
            actions_url: auth.actions_url,
            admin_token: auth.token,
        }
    }

    fn endpoint(&self, suffix: &str) -> Result<Url, ScaleSetError> {
        let mut base = self.actions_url.as_str().trim_end_matches('/').to_owned();
        base.push_str(suffix);
        Url::parse(&base).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("could not construct Actions Service URL".into())
        })
    }

    fn admin_request(&self, method: Method, url: Url, timeout: Duration) -> PendingRequest {
        hardened_request(method, url, timeout)
            .token(self.admin_token.expose())
            .header("Accept", ACCEPT_SCALESET)
            .user_agent(USER_AGENT)
    }

    /// Finds an existing Scale Set by exact name (`GET /_apis/runtime/runnerscalesets?name=...`).
    pub async fn find_scale_set_by_name(
        &self,
        name: &str,
    ) -> Result<Option<RunnerScaleSet>, ScaleSetError> {
        let mut url = self.endpoint("/_apis/runtime/runnerscalesets")?;
        url.query_pairs_mut()
            .append_pair("name", name)
            .append_pair("api-version", API_VERSION);
        let (status, body) = send_bounded(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            "list runner scale sets",
        )
        .await?;
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "list runner scale sets failed (HTTP {status})"
            )));
        }
        let listed: ListValue<RunnerScaleSet> = serde_json::from_slice(&body).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed runner scale set list".into())
        })?;
        Ok(listed.value.into_iter().find(|s| s.name == name))
    }

    /// Creates one unique Runner Scale Set with `disableUpdate: true` and its unique label.
    pub async fn create_scale_set(
        &self,
        name: &str,
        runner_group_id: i64,
    ) -> Result<RunnerScaleSet, ScaleSetError> {
        let mut url = self.endpoint("/_apis/runtime/runnerscalesets")?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let payload = json!({
            "name": name,
            "runnerGroupId": runner_group_id,
            "labels": [{ "name": name, "type": "System" }],
            "runnerSetting": { "disableUpdate": true },
        });
        let (status, body) = send_bounded(
            self.admin_request(Method::POST, url, READ_TIMEOUT)
                .json(payload),
            "create runner scale set",
        )
        .await?;
        if status == 409 {
            return Err(ScaleSetError::ScaleSetExists(format!(
                "Scale Set {name} already exists"
            )));
        }
        if !(200..300).contains(&status) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "create runner scale set failed (HTTP {status})"
            )));
        }
        let created: RunnerScaleSet = serde_json::from_slice(&body).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed create scale set response".into())
        })?;
        if created.id <= 0 || created.name != name {
            return Err(ScaleSetError::UpstreamUnavailable(
                "created scale set returned unexpected identity".into(),
            ));
        }
        Ok(created)
    }

    /// Deletes a Runner Scale Set by exact ID (`204` or `404` counts as deleted).
    pub async fn delete_scale_set(&self, scale_set_id: i64) -> Result<(), ScaleSetError> {
        let mut url = self.endpoint(&format!("/_apis/runtime/runnerscalesets/{scale_set_id}"))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, _) = send_bounded(
            self.admin_request(Method::DELETE, url, READ_TIMEOUT),
            "delete runner scale set",
        )
        .await?;
        if (200..300).contains(&status) || status == 404 {
            Ok(())
        } else {
            Err(ScaleSetError::UpstreamUnavailable(format!(
                "delete runner scale set {scale_set_id} failed (HTTP {status})"
            )))
        }
    }

    /// Opens a Scale Set message session (`POST /_apis/runtime/runnerscalesets/{id}/sessions`).
    pub async fn create_session(
        &self,
        scale_set: &RunnerScaleSet,
        owner_name: &str,
    ) -> Result<ScaleSetSession, ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/runtime/runnerscalesets/{}/sessions",
            scale_set.id
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let payload = json!({
            "ownerName": owner_name,
            "runnerScaleSet": {
                "id": scale_set.id,
                "name": scale_set.name,
            }
        });
        let (status, body) = send_bounded(
            self.admin_request(Method::POST, url, READ_TIMEOUT)
                .json(payload),
            "create scale set session",
        )
        .await?;
        if !(200..300).contains(&status) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "create scale set session failed (HTTP {status})"
            )));
        }
        let raw: RawSession = serde_json::from_slice(&body).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed scale set session response".into())
        })?;
        if raw.session_id.is_empty()
            || raw.message_queue_access_token.is_empty()
            || raw.message_queue_access_token.len() > 16_384
        {
            return Err(ScaleSetError::UpstreamUnavailable(
                "scale set session response missing session_id or token".into(),
            ));
        }
        let message_queue_url = validate_actions_url(&self.github_api, &raw.message_queue_url)?;
        Ok(ScaleSetSession {
            session_id: raw.session_id,
            owner_name: if raw.owner_name.is_empty() {
                owner_name.to_owned()
            } else {
                raw.owner_name
            },
            message_queue_url,
            message_queue_access_token: RedactedSecret::new(raw.message_queue_access_token),
        })
    }

    /// Closes a Scale Set message session (`204` or `404` counts as closed).
    pub async fn delete_session(
        &self,
        scale_set_id: i64,
        session_id: &str,
    ) -> Result<(), ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/runtime/runnerscalesets/{scale_set_id}/sessions/{session_id}"
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, _) = send_bounded(
            self.admin_request(Method::DELETE, url, READ_TIMEOUT),
            "delete scale set session",
        )
        .await?;
        if (200..300).contains(&status) || status == 404 {
            Ok(())
        } else {
            Err(ScaleSetError::UpstreamUnavailable(format!(
                "delete scale set session failed (HTTP {status})"
            )))
        }
    }

    /// Long-polls the Scale Set message queue (`GET {messageQueueUrl}` with `lastMessageId` and
    /// `maxCapacity`). Returns `Ok(None)` on `202 Accepted` / `204 No Content` / empty body.
    pub async fn get_message(
        &self,
        session: &ScaleSetSession,
        last_message_id: i64,
        max_capacity: u32,
        timeout: Duration,
    ) -> Result<Option<ScaleSetMessage>, ScaleSetError> {
        let mut url = session.message_queue_url.clone();
        {
            let mut pairs = url.query_pairs_mut();
            if last_message_id > 0 {
                pairs.append_pair("lastMessageId", &last_message_id.to_string());
            }
            pairs.append_pair("maxCapacity", &max_capacity.to_string());
        }
        let bounded = timeout
            .max(Duration::from_secs(1))
            .min(SCALESET_LONG_POLL_TIMEOUT_CAP);
        let req = hardened_request(Method::GET, url, bounded)
            .token(session.message_queue_access_token.expose())
            .header("Accept", ACCEPT_SCALESET)
            .user_agent(USER_AGENT);
        let (status, body) = match send_bounded_allow_timeout(req, "get scale set message").await? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        if status == 202 || status == 204 || (status == 200 && body.is_empty()) {
            return Ok(None);
        }
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "get scale set message failed (HTTP {status})"
            )));
        }
        let raw: RawMessage = serde_json::from_slice(&body).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed scale set message".into())
        })?;
        let jobs = parse_job_messages(&raw.message_type, &raw.body)?;
        Ok(Some(ScaleSetMessage {
            message_id: raw.message_id,
            message_type: raw.message_type,
            jobs,
        }))
    }

    /// Deletes (acknowledges) a processed message from the session's message queue
    /// (`DELETE {messageQueueUrl_path}/{messageId}?{query}`), matching `actions/scaleset` v0.5.0.
    pub async fn delete_message(
        &self,
        session: &ScaleSetSession,
        message_id: i64,
    ) -> Result<(), ScaleSetError> {
        let mut url = session.message_queue_url.clone();
        let new_path = format!("{}/{}", url.path().trim_end_matches('/'), message_id);
        url.set_path(&new_path);
        let req = hardened_request(Method::DELETE, url, READ_TIMEOUT)
            .token(session.message_queue_access_token.expose())
            .header("Accept", ACCEPT_SCALESET)
            .user_agent(USER_AGENT);
        let (status, _) = send_bounded(req, "delete scale set message").await?;
        if (200..300).contains(&status) || status == 404 {
            Ok(())
        } else {
            Err(ScaleSetError::UpstreamUnavailable(format!(
                "delete scale set message {message_id} failed (HTTP {status})"
            )))
        }
    }

    /// Acquires the exact single correlated `runner_request_id`
    /// (`POST /_apis/runtime/runnerscalesets/{id}/acquirejobs`).
    pub async fn acquire_job(
        &self,
        scale_set_id: i64,
        runner_request_id: i64,
    ) -> Result<(), ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/runtime/runnerscalesets/{scale_set_id}/acquirejobs"
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, body) = send_bounded(
            self.admin_request(Method::POST, url, READ_TIMEOUT)
                .json(json!([runner_request_id])),
            "acquire scale set job",
        )
        .await?;
        if !(200..300).contains(&status) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "acquire job {runner_request_id} failed (HTTP {status})"
            )));
        }
        let acquired: ListValue<i64> = serde_json::from_slice(&body).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed acquirejobs response".into())
        })?;
        if acquired.value != [runner_request_id] {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "acquirejobs returned {:?}, expected [{runner_request_id}]",
                acquired.value
            )));
        }
        Ok(())
    }

    /// Generates a one-use ephemeral runner JIT configuration
    /// (`POST /_apis/runtime/runnerscalesets/{id}/generatejitconfig`).
    pub async fn generate_jit_config(
        &self,
        scale_set_id: i64,
        runner_name: &str,
    ) -> Result<GeneratedJitConfig, ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/runtime/runnerscalesets/{scale_set_id}/generatejitconfig"
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let payload = json!({
            "name": runner_name,
            "workFolder": "_work",
        });
        let (status, body) = send_bounded(
            self.admin_request(Method::POST, url, READ_TIMEOUT)
                .json(payload),
            "generate runner JIT config",
        )
        .await?;
        if !(200..300).contains(&status) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "generatejitconfig failed (HTTP {status})"
            )));
        }
        let raw: RawJitConfig = serde_json::from_slice(&body).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed generatejitconfig response".into())
        })?;
        if raw.runner.id <= 0 || raw.runner.name != runner_name {
            return Err(ScaleSetError::UpstreamUnavailable(
                "generatejitconfig returned unexpected runner identity".into(),
            ));
        }
        let jit_config = JitConfig::try_new(raw.encoded_jit_config).map_err(|_| {
            ScaleSetError::UpstreamUnavailable(
                "generatejitconfig returned invalid JIT config".into(),
            )
        })?;
        Ok(GeneratedJitConfig {
            runner: raw.runner,
            jit_config,
        })
    }
}

/// Best-effort removal of an ephemeral org runner created by this proof run if it failed before
/// self-deregistering (`DELETE /orgs/{org}/actions/runners/{runner_id}`).
pub async fn remove_org_runner(
    github_api: &str,
    organization: &str,
    org_runner_token: &RedactedSecret,
    runner_id: i64,
) -> Result<(), ScaleSetError> {
    let path = format!("/orgs/{organization}/actions/runners/{runner_id}");
    let response =
        send(request(Method::DELETE, github_api, &path).token(org_runner_token.expose()))
            .await
            .map_err(|_| {
                ScaleSetError::UpstreamUnavailable("failed to remove ephemeral org runner".into())
            })?;
    if matches!(response.status().as_u16(), 200..=299 | 404) {
        Ok(())
    } else {
        Err(ScaleSetError::UpstreamUnavailable(format!(
            "remove org runner {runner_id} failed (HTTP {})",
            response.status().as_u16()
        )))
    }
}

fn parse_job_messages(message_type: &str, body: &str) -> Result<Vec<JobMessage>, ScaleSetError> {
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    if message_type != "RunnerScaleSetJobMessages" {
        return Ok(vec![JobMessage::Unknown(message_type.to_owned())]);
    }
    let items: Vec<Value> = serde_json::from_str(body).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed RunnerScaleSetJobMessages body".into())
    })?;
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let base: JobMessageBase = serde_json::from_value(item).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed job message entry".into())
        })?;
        parsed.push(JobMessage::from_base(base));
    }
    Ok(parsed)
}

fn hardened_request(method: Method, url: Url, timeout: Duration) -> PendingRequest {
    let read_timeout = timeout.max(READ_TIMEOUT);
    client::request(method, url.to_string())
        .configure_transport(move |transport| {
            orbit_http::HardenedClient::new(CONNECT_TIMEOUT, read_timeout).apply(transport)
        })
        .timeout(timeout)
}

async fn send_bounded(req: PendingRequest, label: &str) -> Result<(u16, Vec<u8>), ScaleSetError> {
    send_bounded_inner(req, label, false)
        .await?
        .ok_or_else(|| ScaleSetError::UpstreamUnavailable(format!("{label}: request timed out")))
}

async fn send_bounded_allow_timeout(
    req: PendingRequest,
    label: &str,
) -> Result<Option<(u16, Vec<u8>)>, ScaleSetError> {
    send_bounded_inner(req, label, true).await
}

async fn send_bounded_inner(
    req: PendingRequest,
    label: &str,
    allow_timeout: bool,
) -> Result<Option<(u16, Vec<u8>)>, ScaleSetError> {
    let response = match req.stream().await {
        Ok(res) => res,
        Err(err) if allow_timeout && err.is_timeout() => return Ok(None),
        Err(err) => {
            tracing::warn!(
                timeout = err.is_timeout(),
                op = label,
                "Scale Set request failed"
            );
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "{label}: request failed"
            )));
        }
    };
    let status = response.status().as_u16();
    let length = response
        .header("content-length")
        .and_then(|v| v.parse().ok());
    let body = orbit_http::read_bounded_stream(length, response.chunks(), BODY_LIMIT)
        .await
        .map_err(|_| ScaleSetError::UpstreamUnavailable(format!("{label}: body exceeded limit")))?;
    Ok(Some((status, body)))
}
