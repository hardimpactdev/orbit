//! Typed HTTP client implementing official `actions/scaleset` v0.5.0 protocol endpoints
//! (`api-version=6.0-preview`, commit `af394d86c0d5024225238b0209043c70193bcfe6`).

use std::collections::HashSet;
use std::time::Duration;

use laravel::http::client::{self, PendingRequest, reqwest::Method};
use orbit_proto::scaleset::JitConfig;
use reqwest::Url;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::auth::ActionsAdminAuth;
use super::{RedactedSecret, ScaleSetError, validate_actions_url};
use crate::github::{BODY_LIMIT, CONNECT_TIMEOUT, READ_TIMEOUT};

/// Official `actions/scaleset` v0.5.0 API version query parameter and header suffix.
pub const API_VERSION: &str = "6.0-preview";

/// Default GitHub organization runner group ID (`Default`).
pub const DEFAULT_RUNNER_GROUP_ID: i64 = 1;

/// Official `actions/scaleset` v0.5.0 header conveying scale set max capacity on message polls
/// (`client.go:39`, `session_client.go:163`).
pub const HEADER_SCALESET_MAX_CAPACITY: &str = "X-ScaleSetMaxCapacity";

pub(crate) const USER_AGENT: &str = "actions-scaleset/0.5.0 orbit-gateway";
const ACCEPT_SCALESET: &str = "application/json; api-version=6.0-preview";
const SCALESET_LONG_POLL_TIMEOUT_CAP: Duration = Duration::from_secs(60);

/// Strips a leading UTF-8 Byte Order Mark (`0xEF 0xBB 0xBF`) returned by Actions Service JSON
/// endpoints (`actions/scaleset` v0.5.0 `client.go:1061-1065`).
pub(crate) fn trim_bom(body: &[u8]) -> &[u8] {
    body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body)
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A runner scale set label (`actions/scaleset` v0.5.0 `types.go:64-67`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleSetLabel {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// Runner scale set settings (`actions/scaleset` v0.5.0 `types.go:143-145`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerSetting {
    pub disable_update: bool,
}

/// A GitHub Actions Runner Scale Set (`actions/scaleset` v0.5.0 `types.go:81-91`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerScaleSet {
    pub id: i64,
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub runner_group_id: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub labels: Vec<ScaleSetLabel>,
}

/// A Scale Set message session (`actions/scaleset` v0.5.0 `types.go:124-131`).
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
/// messages inside `RunnerScaleSetJobMessages` (`actions/scaleset` v0.5.0 `types.go:21-62`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobMessageBase {
    pub message_type: String,
    pub runner_request_id: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub repository_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub owner_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub job_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub job_display_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub workflow_run_id: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub job_workflow_ref: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub event_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub request_labels: Vec<String>,
    #[serde(default)]
    pub acquire_job_url: Option<String>,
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

/// One decoded Scale Set queue message (`actions/scaleset` v0.5.0 `types.go:98-112`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleSetMessage {
    pub message_id: i64,
    pub message_type: String,
    pub jobs: Vec<JobMessage>,
}

/// Ephemeral runner metadata returned by `generatejitconfig`, `GetRunner`, and `GetRunnerByName`
/// (`actions/scaleset` v0.5.0 `types.go:152-156` `RunnerReference`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerInfo {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub runner_scale_set_id: Option<i64>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub busy: Option<bool>,
    #[serde(default)]
    pub assigned_request: Option<Value>,
}

impl RunnerInfo {
    /// Returns whether GitHub currently reports this runner as busy or online.
    #[must_use]
    pub fn is_busy_or_online(&self) -> bool {
        self.busy == Some(true)
            || self.assigned_request.is_some()
            || self
                .status
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("online"))
    }
}

/// Classification of a Scale Set queue poll error distinguishing genuinely transient upstream
/// failures (HTTP 429, 5xx, or transport failures) from fatal protocol/auth/4xx errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollMessageError {
    /// HTTP 429, 5xx, or network/transport failure safe to retry boundedly without advancing the
    /// message cursor.
    Transient(ScaleSetError),
    /// Malformed payload, protocol error, untrusted URL, or non-retryable 4xx failure.
    Fatal(ScaleSetError),
}

impl PollMessageError {
    #[must_use]
    pub fn into_scale_set_error(self) -> ScaleSetError {
        match self {
            Self::Transient(err) | Self::Fatal(err) => err,
        }
    }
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
    #[serde(default)]
    count: Option<usize>,
    #[serde(default = "Vec::new", deserialize_with = "null_as_default")]
    value: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSession {
    session_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    owner_name: String,
    message_queue_url: String,
    message_queue_access_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMessage {
    message_id: i64,
    message_type: String,
    #[serde(default, deserialize_with = "null_as_default")]
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawJitConfig {
    runner: RunnerInfo,
    #[serde(rename = "encodedJITConfig")]
    encoded_jit_config: String,
}

/// Result of `GET /_apis/runtime/runnerscalesets/{id}?api-version=6.0-preview`
/// (`actions/scaleset` v0.5.0 `client.go:495-517`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScaleSetByIdLookup {
    /// HTTP `200 OK` returning a Runner Scale Set object.
    Found(RunnerScaleSet),
    /// HTTP `404 Not Found`.
    NotFound,
    /// HTTP `200 OK` returning JSON `null`.
    NullBody,
    /// HTTP `204 No Content` with an empty body (never proof of absence on its own).
    NoContent,
}

/// Which teardown lookup stage invoked `GET /_apis/runtime/runnerscalesets/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleSetLookupStage {
    /// Initial ownership lookup before deleting a persisted session or Scale Set.
    Initial,
    /// Post-delete read-back confirming absence after `DELETE`.
    PostDelete,
}

impl ScaleSetLookupStage {
    /// Stable human-readable label included in teardown diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::PostDelete => "post-delete",
        }
    }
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
            .header("Content-Type", "application/json")
            .header("Accept", ACCEPT_SCALESET)
            .user_agent(USER_AGENT)
    }

    /// Finds an existing Scale Set by exact name within `runner_group_id`
    /// (`GET /_apis/runtime/runnerscalesets?runnerGroupId={id}&name={name}&api-version=6.0-preview`,
    /// `actions/scaleset` v0.5.0 `client.go:431-464`).
    pub async fn find_scale_set_by_name(
        &self,
        runner_group_id: i64,
        name: &str,
    ) -> Result<Option<RunnerScaleSet>, ScaleSetError> {
        let mut url = self.endpoint("/_apis/runtime/runnerscalesets")?;
        url.query_pairs_mut()
            .append_pair("runnerGroupId", &runner_group_id.to_string())
            .append_pair("name", name)
            .append_pair("api-version", API_VERSION);
        let (status, body) = send_bounded(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            "list runner scale sets",
        )
        .await?;
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "list runner scale sets failed (HTTP {status})"
            )));
        }
        let listed: ListValue<RunnerScaleSet> =
            serde_json::from_slice(trim_bom(&body)).map_err(|_| {
                ScaleSetError::UpstreamUnavailable("malformed runner scale set list".into())
            })?;
        if listed.count.is_some_and(|c| c != listed.value.len()) {
            return Err(ScaleSetError::UpstreamUnavailable(
                "runner scale set list count did not match value length".into(),
            ));
        }
        let count = listed.count.unwrap_or(listed.value.len());
        match count {
            0 => Ok(None),
            1 => {
                let Some(found) = listed.value.into_iter().next() else {
                    return Err(ScaleSetError::UpstreamUnavailable(
                        "runner scale set list count=1 had empty value".into(),
                    ));
                };
                if found.name != name {
                    return Err(ScaleSetError::UpstreamUnavailable(
                        "runner scale set list returned unexpected name".into(),
                    ));
                }
                Ok(Some(found))
            }
            _ => Err(ScaleSetError::UpstreamUnavailable(format!(
                "multiple runner scale sets found with name {name}"
            ))),
        }
    }

    /// Strict `ListRunnerScaleSets` lookup by runner group only (no `name` filter)
    /// (`GET /_apis/runtime/runnerscalesets?runnerGroupId={id}&api-version=6.0-preview`,
    /// `actions/scaleset` v0.5.0 `client.go:466-493`).
    ///
    /// Requires strict HTTP `200 OK`, zero pagination/truncation headers or JSON fields, explicit
    /// non-null `count` and `value` array matching in length, valid positive `id`/`runnerGroupId`,
    /// non-empty `name`, and zero duplicate IDs or names.
    pub async fn list_scale_sets_strict(
        &self,
        runner_group_id: i64,
    ) -> Result<Vec<RunnerScaleSet>, ScaleSetError> {
        let mut url = self.endpoint("/_apis/runtime/runnerscalesets")?;
        url.query_pairs_mut()
            .append_pair("runnerGroupId", &runner_group_id.to_string())
            .append_pair("api-version", API_VERSION);
        let (status, headers, body) = send_bounded_with_headers(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            "list runner scale sets",
        )
        .await?;
        parse_strict_scale_set_list(status, &headers, &body, "list runner scale sets")
    }

    /// Strict `GetRunnerScaleSet` lookup by runner group and exact name
    /// (`GET /_apis/runtime/runnerscalesets?runnerGroupId={id}&name={name}&api-version=6.0-preview`,
    /// `actions/scaleset` v0.5.0 `client.go:431-464`).
    ///
    /// Applies the exact same strict `200 OK`, anti-pagination, count/value consistency, item
    /// validity, and duplicate checks as [`Self::list_scale_sets_strict`].
    pub async fn find_scale_sets_by_name_strict(
        &self,
        runner_group_id: i64,
        name: &str,
    ) -> Result<Vec<RunnerScaleSet>, ScaleSetError> {
        let mut url = self.endpoint("/_apis/runtime/runnerscalesets")?;
        url.query_pairs_mut()
            .append_pair("runnerGroupId", &runner_group_id.to_string())
            .append_pair("name", name)
            .append_pair("api-version", API_VERSION);
        let (status, headers, body) = send_bounded_with_headers(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            "get runner scale set by name",
        )
        .await?;
        parse_strict_scale_set_list(status, &headers, &body, "get runner scale set by name")
    }

    /// Fetches one Runner Scale Set by exact ID (`GET /_apis/runtime/runnerscalesets/{id}`,
    /// `actions/scaleset` v0.5.0 `client.go:495-517`), preserving HTTP `404` vs `200 null` vs
    /// `204 No Content` and distinguishing initial vs post-delete lookup diagnostics.
    pub async fn get_scale_set_by_id(
        &self,
        scale_set_id: i64,
        stage: ScaleSetLookupStage,
    ) -> Result<ScaleSetByIdLookup, ScaleSetError> {
        let mut url = self.endpoint(&format!("/_apis/runtime/runnerscalesets/{scale_set_id}"))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let op_label = format!("{} get runner scale set by id", stage.as_str());
        let (status, body) = send_bounded(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            &op_label,
        )
        .await?;
        if status == 404 {
            return Ok(ScaleSetByIdLookup::NotFound);
        }
        if status == 204 {
            if !trim_bom(&body).is_empty() {
                return Err(ScaleSetError::UpstreamUnavailable(format!(
                    "{} get runner scale set {scale_set_id} returned HTTP 204 with unexpected body",
                    stage.as_str()
                )));
            }
            return Ok(ScaleSetByIdLookup::NoContent);
        }
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "{} get runner scale set {scale_set_id} failed (HTTP {status})",
                stage.as_str()
            )));
        }
        let found: Option<RunnerScaleSet> =
            serde_json::from_slice(trim_bom(&body)).map_err(|_| {
                ScaleSetError::UpstreamUnavailable(format!(
                    "{} get runner scale set {scale_set_id} returned malformed response",
                    stage.as_str()
                ))
            })?;
        Ok(match found {
            Some(ss) => ScaleSetByIdLookup::Found(ss),
            None => ScaleSetByIdLookup::NullBody,
        })
    }

    /// Creates one unique Runner Scale Set with `RunnerSetting.disableUpdate = true` and its
    /// unique `System` label (`POST /_apis/runtime/runnerscalesets`, `actions/scaleset` v0.5.0
    /// `client.go:576-607`, `types.go:81-91`).
    pub async fn create_scale_set(
        &self,
        name: &str,
        runner_group_id: i64,
    ) -> Result<RunnerScaleSet, ScaleSetError> {
        let mut url = self.endpoint("/_apis/runtime/runnerscalesets")?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        // Official `actions/scaleset` v0.5.0 `types.go:87` serializes `"RunnerSetting"` (PascalCase).
        let payload = json!({
            "name": name,
            "runnerGroupId": runner_group_id,
            "labels": [{ "name": name, "type": "System" }],
            "RunnerSetting": { "disableUpdate": true },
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
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "create runner scale set failed (HTTP {status})"
            )));
        }
        let created: RunnerScaleSet = serde_json::from_slice(trim_bom(&body)).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed create scale set response".into())
        })?;
        if created.id <= 0 || created.name != name {
            return Err(ScaleSetError::UpstreamUnavailable(
                "created scale set returned unexpected identity".into(),
            ));
        }
        Ok(created)
    }

    /// Deletes a Runner Scale Set by exact ID (`204 No Content` or `404 Not Found` counts as
    /// deleted; `actions/scaleset` v0.5.0 `client.go:642-660`).
    pub async fn delete_scale_set(&self, scale_set_id: i64) -> Result<(), ScaleSetError> {
        let mut url = self.endpoint(&format!("/_apis/runtime/runnerscalesets/{scale_set_id}"))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, _) = send_bounded(
            self.admin_request(Method::DELETE, url, READ_TIMEOUT),
            "delete runner scale set",
        )
        .await?;
        if status == 204 || status == 404 {
            Ok(())
        } else {
            Err(ScaleSetError::UpstreamUnavailable(format!(
                "delete runner scale set {scale_set_id} failed (HTTP {status})"
            )))
        }
    }

    /// Opens a Scale Set message session (`POST /_apis/runtime/runnerscalesets/{id}/sessions` with
    /// `{"ownerName": owner_name}`, `actions/scaleset` v0.5.0 `session_client.go:44-71`).
    pub async fn create_session(
        &self,
        scale_set_id: i64,
        owner_name: &str,
    ) -> Result<ScaleSetSession, ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/runtime/runnerscalesets/{scale_set_id}/sessions"
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let payload = json!({ "ownerName": owner_name });
        let (status, body) = send_bounded_secret(
            self.admin_request(Method::POST, url, READ_TIMEOUT)
                .json(payload),
            "create scale set session",
        )
        .await?;
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "create scale set session failed (HTTP {status})"
            )));
        }
        self.parse_session(&body, owner_name)
    }

    /// Refreshes an expired Scale Set message session token
    /// (`PATCH /_apis/runtime/runnerscalesets/{id}/sessions/{session_id}`, `actions/scaleset`
    /// v0.5.0 `session_client.go:79-98`).
    pub async fn refresh_session(
        &self,
        scale_set_id: i64,
        session_id: &str,
        owner_name: &str,
    ) -> Result<ScaleSetSession, ScaleSetError> {
        self.refresh_session_classified(scale_set_id, session_id, owner_name)
            .await
            .map_err(PollMessageError::into_scale_set_error)
    }

    async fn refresh_session_classified(
        &self,
        scale_set_id: i64,
        session_id: &str,
        owner_name: &str,
    ) -> Result<ScaleSetSession, PollMessageError> {
        let mut url = self
            .endpoint(&format!(
                "/_apis/runtime/runnerscalesets/{scale_set_id}/sessions/{session_id}"
            ))
            .map_err(PollMessageError::Fatal)?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, body) = send_bounded_secret_classified(
            self.admin_request(Method::PATCH, url, READ_TIMEOUT),
            "refresh scale set session",
        )
        .await?;
        if status != 200 {
            let err = ScaleSetError::UpstreamUnavailable(format!(
                "refresh scale set session failed (HTTP {status})"
            ));
            return Err(classify_http_status_error(status, err));
        }
        self.parse_session(&body, owner_name)
            .map_err(PollMessageError::Fatal)
    }

    fn parse_session(
        &self,
        body: &[u8],
        fallback_owner: &str,
    ) -> Result<ScaleSetSession, ScaleSetError> {
        let raw: RawSession = serde_json::from_slice(trim_bom(body)).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed scale set session response".into())
        })?;
        let parsed_uuid = Uuid::parse_str(&raw.session_id).map_err(|_| {
            ScaleSetError::UpstreamUnavailable(
                "scale set session returned non-UUID sessionId".into(),
            )
        })?;
        if parsed_uuid.is_nil()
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
                fallback_owner.to_owned()
            } else {
                raw.owner_name
            },
            message_queue_url,
            message_queue_access_token: RedactedSecret::new(raw.message_queue_access_token),
        })
    }

    /// Closes a Scale Set message session (`204 No Content` or `404 Not Found` counts as closed;
    /// `actions/scaleset` v0.5.0 `session_client.go:74-77`).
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
        if status == 204 || status == 404 {
            Ok(())
        } else {
            Err(ScaleSetError::UpstreamUnavailable(format!(
                "delete scale set session failed (HTTP {status})"
            )))
        }
    }

    /// Long-polls the Scale Set message queue (`GET {messageQueueUrl}` with query `lastMessageId`
    /// only when `> 0` and header `X-ScaleSetMaxCapacity: <max_capacity>`, `actions/scaleset`
    /// v0.5.0 `session_client.go:115-192`).
    ///
    /// Refreshes the session once on `401 Unauthorized`. Returns `Ok(None)` on `202 Accepted`.
    pub async fn get_message(
        &self,
        scale_set_id: i64,
        session: &mut ScaleSetSession,
        last_message_id: i64,
        max_capacity: u32,
        timeout: Duration,
    ) -> Result<Option<ScaleSetMessage>, ScaleSetError> {
        self.get_message_classified(
            scale_set_id,
            session,
            last_message_id,
            max_capacity,
            timeout,
        )
        .await
        .map_err(PollMessageError::into_scale_set_error)
    }

    /// Like [`Self::get_message`], preserving whether an upstream failure is genuinely transient
    /// (HTTP 429, 5xx, or transport error) vs fatal (malformed payload, protocol violation, or
    /// non-retryable 4xx).
    pub async fn get_message_classified(
        &self,
        scale_set_id: i64,
        session: &mut ScaleSetSession,
        last_message_id: i64,
        max_capacity: u32,
        timeout: Duration,
    ) -> Result<Option<ScaleSetMessage>, PollMessageError> {
        match self
            .get_message_once(session, last_message_id, max_capacity, timeout)
            .await
        {
            Ok(msg) => Ok(msg),
            Err(PollSessionError::TokenExpired) => {
                *session = self
                    .refresh_session_classified(
                        scale_set_id,
                        &session.session_id,
                        &session.owner_name,
                    )
                    .await?;
                self.get_message_once(session, last_message_id, max_capacity, timeout)
                    .await
                    .map_err(PollSessionError::into_poll_error)
            }
            Err(other) => Err(other.into_poll_error()),
        }
    }

    async fn get_message_once(
        &self,
        session: &ScaleSetSession,
        last_message_id: i64,
        max_capacity: u32,
        timeout: Duration,
    ) -> Result<Option<ScaleSetMessage>, PollSessionError> {
        let mut url = session.message_queue_url.clone();
        if last_message_id > 0 {
            let existing: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(k, _)| k != "lastMessageId")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (k, v) in existing {
                pairs.append_pair(&k, &v);
            }
            pairs.append_pair("lastMessageId", &last_message_id.to_string());
        }
        let bounded = timeout
            .max(Duration::from_secs(1))
            .min(SCALESET_LONG_POLL_TIMEOUT_CAP);
        let req = hardened_request(Method::GET, url, bounded)
            .token(session.message_queue_access_token.expose())
            .header("Accept", ACCEPT_SCALESET)
            .header(HEADER_SCALESET_MAX_CAPACITY, max_capacity.to_string())
            .user_agent(USER_AGENT);
        let (status, body) =
            match send_bounded_allow_timeout_classified(req, "get scale set message")
                .await
                .map_err(PollSessionError::Poll)?
            {
                Some(pair) => pair,
                None => return Ok(None),
            };
        if status == 202 {
            return Ok(None);
        }
        if status == 401 {
            return Err(PollSessionError::TokenExpired);
        }
        if status != 200 {
            let err = ScaleSetError::UpstreamUnavailable(format!(
                "get scale set message failed (HTTP {status})"
            ));
            return Err(PollSessionError::Poll(classify_http_status_error(
                status, err,
            )));
        }
        let raw: RawMessage = serde_json::from_slice(trim_bom(&body)).map_err(|_| {
            PollSessionError::Poll(PollMessageError::Fatal(ScaleSetError::UpstreamUnavailable(
                "malformed scale set message".into(),
            )))
        })?;
        let jobs = parse_job_messages(&raw.message_type, &raw.body)
            .map_err(|err| PollSessionError::Poll(PollMessageError::Fatal(err)))?;
        Ok(Some(ScaleSetMessage {
            message_id: raw.message_id,
            message_type: raw.message_type,
            jobs,
        }))
    }

    /// Deletes (acknowledges) a processed message from the session's message queue
    /// (`DELETE {messageQueueUrl_path}/{messageId}?{query}`, expecting `204 No Content` and
    /// refreshing once on `401 Unauthorized`, `actions/scaleset` v0.5.0 `session_client.go:197-247`).
    pub async fn delete_message(
        &self,
        scale_set_id: i64,
        session: &mut ScaleSetSession,
        message_id: i64,
    ) -> Result<(), ScaleSetError> {
        match self.delete_message_once(session, message_id).await {
            Ok(()) => Ok(()),
            Err(SessionCallError::TokenExpired) => {
                *session = self
                    .refresh_session(scale_set_id, &session.session_id, &session.owner_name)
                    .await?;
                self.delete_message_once(session, message_id)
                    .await
                    .map_err(SessionCallError::into_scale_set_error)
            }
            Err(other) => Err(other.into_scale_set_error()),
        }
    }

    async fn delete_message_once(
        &self,
        session: &ScaleSetSession,
        message_id: i64,
    ) -> Result<(), SessionCallError> {
        let mut url = session.message_queue_url.clone();
        let new_path = format!("{}/{}", url.path().trim_end_matches('/'), message_id);
        url.set_path(&new_path);
        let req = hardened_request(Method::DELETE, url, READ_TIMEOUT)
            .token(session.message_queue_access_token.expose())
            .header("Content-Type", "application/json")
            .user_agent(USER_AGENT);
        let (status, _) = send_bounded(req, "delete scale set message")
            .await
            .map_err(SessionCallError::Other)?;
        if status == 204 {
            Ok(())
        } else if status == 401 {
            Err(SessionCallError::TokenExpired)
        } else {
            Err(SessionCallError::Other(ScaleSetError::UpstreamUnavailable(
                format!("delete scale set message {message_id} failed (HTTP {status})"),
            )))
        }
    }

    /// Acquires the exact single correlated `runner_request_id`
    /// (`POST /_apis/runtime/runnerscalesets/{id}/acquirejobs?api-version=6.0-preview`) using the
    /// session's `messageQueueAccessToken` (`Authorization: Bearer <messageQueueAccessToken>`) and
    /// refreshing once on `401 Unauthorized` (`actions/scaleset` v0.5.0 `session_client.go:258-313`).
    pub async fn acquire_job(
        &self,
        scale_set_id: i64,
        session: &mut ScaleSetSession,
        runner_request_id: i64,
    ) -> Result<(), ScaleSetError> {
        if runner_request_id <= 0 {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "refusing acquirejobs for non-positive runnerRequestId (runnerRequestId={})",
                runner_request_id_category(runner_request_id)
            )));
        }
        match self
            .acquire_job_once(scale_set_id, session, runner_request_id)
            .await
        {
            Ok(()) => Ok(()),
            Err(SessionCallError::TokenExpired) => {
                *session = self
                    .refresh_session(scale_set_id, &session.session_id, &session.owner_name)
                    .await?;
                self.acquire_job_once(scale_set_id, session, runner_request_id)
                    .await
                    .map_err(SessionCallError::into_scale_set_error)
            }
            Err(other) => Err(other.into_scale_set_error()),
        }
    }

    async fn acquire_job_once(
        &self,
        scale_set_id: i64,
        session: &ScaleSetSession,
        runner_request_id: i64,
    ) -> Result<(), SessionCallError> {
        let mut url = self
            .endpoint(&format!(
                "/_apis/runtime/runnerscalesets/{scale_set_id}/acquirejobs"
            ))
            .map_err(SessionCallError::Other)?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let req = hardened_request(Method::POST, url, READ_TIMEOUT)
            .token(session.message_queue_access_token.expose())
            .header("Content-Type", "application/json")
            .header("Accept", ACCEPT_SCALESET)
            .user_agent(USER_AGENT)
            .json(json!([runner_request_id]));
        let (status, body) = send_bounded(req, "acquire scale set job")
            .await
            .map_err(SessionCallError::Other)?;
        if status == 401 {
            return Err(SessionCallError::TokenExpired);
        }
        if status != 200 {
            return Err(SessionCallError::Other(ScaleSetError::UpstreamUnavailable(
                format!("acquire job {runner_request_id} failed (HTTP {status})"),
            )));
        }
        let acquired: ListValue<i64> = serde_json::from_slice(trim_bom(&body)).map_err(|_| {
            SessionCallError::Other(ScaleSetError::UpstreamUnavailable(
                "malformed acquirejobs response".into(),
            ))
        })?;
        if acquired.count.is_some_and(|c| c != acquired.value.len())
            || acquired.value != [runner_request_id]
        {
            return Err(SessionCallError::Other(ScaleSetError::CorrelationMismatch(
                format!(
                    "acquirejobs returned {:?}, expected [{runner_request_id}]",
                    acquired.value
                ),
            )));
        }
        Ok(())
    }

    /// Generates a one-use ephemeral runner JIT configuration
    /// (`POST /_apis/runtime/runnerscalesets/{id}/generatejitconfig?api-version=6.0-preview`,
    /// `actions/scaleset` v0.5.0 `client.go:765-794`, `types.go:93-96, 152-161`).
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
        let (status, body) = send_bounded_secret(
            self.admin_request(Method::POST, url, READ_TIMEOUT)
                .json(payload),
            "generate runner JIT config",
        )
        .await?;
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "generatejitconfig failed (HTTP {status})"
            )));
        }
        let raw: RawJitConfig = serde_json::from_slice(trim_bom(&body)).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed generatejitconfig response".into())
        })?;
        if raw.runner.id <= 0
            || raw.runner.name != runner_name
            || raw
                .runner
                .runner_scale_set_id
                .is_some_and(|sid| sid != scale_set_id)
        {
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

    /// Fetches one Actions runner by ID (`GET /_apis/distributedtask/pools/0/agents/{runner_id}`,
    /// `actions/scaleset` v0.5.0 `client.go:23, 797-821`). Returns `Ok(None)` on `404` or JSON
    /// `null`.
    pub async fn get_runner(&self, runner_id: i64) -> Result<Option<RunnerInfo>, ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/distributedtask/pools/0/agents/{runner_id}"
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, body) = send_bounded(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            "get runner by id",
        )
        .await?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "get runner {runner_id} failed (HTTP {status})"
            )));
        }
        let found: Option<RunnerInfo> = serde_json::from_slice(trim_bom(&body)).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed runner reference response".into())
        })?;
        Ok(found)
    }

    /// Fetches one Actions runner by exact name
    /// (`GET /_apis/distributedtask/pools/0/agents?agentName={name}&api-version=6.0-preview`,
    /// `actions/scaleset` v0.5.0 `client.go:23, 824-854`).
    pub async fn get_runner_by_name(
        &self,
        runner_name: &str,
    ) -> Result<Option<RunnerInfo>, ScaleSetError> {
        let mut url = self.endpoint("/_apis/distributedtask/pools/0/agents")?;
        url.query_pairs_mut()
            .append_pair("agentName", runner_name)
            .append_pair("api-version", API_VERSION);
        let (status, body) = send_bounded(
            self.admin_request(Method::GET, url, READ_TIMEOUT),
            "get runner by name",
        )
        .await?;
        if status != 200 {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "get runner by name failed (HTTP {status})"
            )));
        }
        let listed: ListValue<RunnerInfo> =
            serde_json::from_slice(trim_bom(&body)).map_err(|_| {
                ScaleSetError::UpstreamUnavailable("malformed runner list response".into())
            })?;
        let count = listed.count.unwrap_or(listed.value.len());
        match count {
            0 => Ok(None),
            1 => {
                let Some(found) = listed.value.into_iter().next() else {
                    return Err(ScaleSetError::UpstreamUnavailable(
                        "runner list count=1 had empty value".into(),
                    ));
                };
                if found.name != runner_name {
                    return Err(ScaleSetError::UpstreamUnavailable(
                        "runner list returned unexpected runner name".into(),
                    ));
                }
                Ok(Some(found))
            }
            _ => Err(ScaleSetError::UpstreamUnavailable(format!(
                "multiple runners found with name {runner_name}"
            ))),
        }
    }

    /// Removes an ephemeral runner by ID via the Actions Service endpoint
    /// (`DELETE /_apis/distributedtask/pools/0/agents/{runner_id}?api-version=6.0-preview`,
    /// `actions/scaleset` v0.5.0 `client.go:23, 857-876`). Treats `204` or `404` as removed.
    pub async fn remove_runner(&self, runner_id: i64) -> Result<(), ScaleSetError> {
        let mut url = self.endpoint(&format!(
            "/_apis/distributedtask/pools/0/agents/{runner_id}"
        ))?;
        url.query_pairs_mut()
            .append_pair("api-version", API_VERSION);
        let (status, _) = send_bounded(
            self.admin_request(Method::DELETE, url, READ_TIMEOUT),
            "remove ephemeral runner",
        )
        .await?;
        if status == 204 || status == 404 {
            Ok(())
        } else {
            Err(ScaleSetError::UpstreamUnavailable(format!(
                "remove runner {runner_id} failed (HTTP {status})"
            )))
        }
    }
}

enum SessionCallError {
    TokenExpired,
    Other(ScaleSetError),
}

impl SessionCallError {
    fn into_scale_set_error(self) -> ScaleSetError {
        match self {
            Self::TokenExpired => ScaleSetError::UpstreamUnavailable(
                "scale set session message queue token expired".into(),
            ),
            Self::Other(err) => err,
        }
    }
}

enum PollSessionError {
    TokenExpired,
    Poll(PollMessageError),
}

impl PollSessionError {
    fn into_poll_error(self) -> PollMessageError {
        match self {
            Self::TokenExpired => PollMessageError::Fatal(ScaleSetError::UpstreamUnavailable(
                "scale set session message queue token expired".into(),
            )),
            Self::Poll(err) => err,
        }
    }
}

fn classify_http_status_error(status: u16, err: ScaleSetError) -> PollMessageError {
    if status == 429 || (500..600).contains(&status) {
        PollMessageError::Transient(err)
    } else {
        PollMessageError::Fatal(err)
    }
}

/// Safe static category for an inner Scale Set job `messageType` (never echoes untrusted input).
#[must_use]
pub(crate) fn message_type_category(raw: &str) -> &'static str {
    match raw {
        "JobAvailable" => "JobAvailable",
        "JobAssigned" => "JobAssigned",
        "JobStarted" => "JobStarted",
        "JobCompleted" => "JobCompleted",
        "" => "missing",
        _ => "unknown",
    }
}

/// Safe static category for a numeric `runnerRequestId` (never echoes arbitrary upstream values).
#[must_use]
pub(crate) fn runner_request_id_category(id: i64) -> &'static str {
    match id.cmp(&0) {
        std::cmp::Ordering::Less => "negative",
        std::cmp::Ordering::Equal => "zero",
        std::cmp::Ordering::Greater => "positive",
    }
}

/// Parses a canonical hyphenated non-nil UUID from a queue `jobId` string.
#[must_use]
pub(crate) fn parse_non_nil_queue_uuid(raw: &str) -> Option<Uuid> {
    if raw.is_empty() || raw != raw.trim() {
        return None;
    }
    let parsed = Uuid::parse_str(raw).ok()?;
    if parsed.is_nil() {
        return None;
    }
    if parsed.hyphenated().to_string().eq_ignore_ascii_case(raw) {
        Some(parsed)
    } else {
        None
    }
}

/// Safe static category for a queue `jobId` string (never echoes untrusted raw values).
#[must_use]
pub(crate) fn queue_job_id_category(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "missing";
    }
    if raw != trimmed {
        return "malformed";
    }
    match Uuid::parse_str(raw) {
        Ok(uuid) if uuid.is_nil() => "nil_uuid",
        Ok(uuid) if uuid.hyphenated().to_string().eq_ignore_ascii_case(raw) => "valid_uuid",
        Ok(_) | Err(_) => "non_uuid",
    }
}

fn message_type_json_category(item: &Value) -> &'static str {
    match item.get("messageType") {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::String(s)) => message_type_category(s),
        Some(_) => "non_string",
    }
}

fn runner_request_id_json_category(item: &Value) -> &'static str {
    match item.get("runnerRequestId") {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Number(n)) => match n.as_i64() {
            Some(id) => runner_request_id_category(id),
            None => "non_integer",
        },
        Some(_) => "non_numeric",
    }
}

fn job_id_json_category(item: &Value) -> &'static str {
    match item.get("jobId") {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::String(s)) => queue_job_id_category(s),
        Some(_) => "non_string",
    }
}

fn parse_job_messages(message_type: &str, body: &str) -> Result<Vec<JobMessage>, ScaleSetError> {
    if message_type != "RunnerScaleSetJobMessages" {
        let envelope_cat = if message_type.trim().is_empty() {
            "missing"
        } else {
            "unknown"
        };
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "unsupported scale set envelope messageType (messageType={envelope_cat})"
        )));
    }
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<Value> = serde_json::from_str(body).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed RunnerScaleSetJobMessages body".into())
    })?;
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let msg_type_cat = message_type_json_category(&item);
        let req_id_cat = runner_request_id_json_category(&item);
        let job_id_cat = job_id_json_category(&item);
        let base: JobMessageBase = serde_json::from_value(item).map_err(|_| {
            ScaleSetError::UpstreamUnavailable(format!(
                "malformed job message entry (messageType={msg_type_cat}, runnerRequestId={req_id_cat}, jobId={job_id_cat})"
            ))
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

pub(crate) async fn send_bounded_secret(
    req: PendingRequest,
    label: &str,
) -> Result<(u16, Zeroizing<Vec<u8>>), ScaleSetError> {
    let (status, body) = send_bounded(req, label).await?;
    Ok((status, Zeroizing::new(body)))
}

fn parse_strict_scale_set_list(
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
    label: &str,
) -> Result<Vec<RunnerScaleSet>, ScaleSetError> {
    if status != 200 {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "{label} failed (HTTP {status})"
        )));
    }

    let mut header_total_count: Option<usize> = None;
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        match lower.as_str() {
            "x-ms-continuationtoken"
            | "continuationtoken"
            | "continuation-token"
            | "x-continuation-token"
            | "link"
            | "x-next-page"
            | "next-page"
            | "x-next-cursor" => {
                let Ok(raw) = value.to_str() else {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} returned non-UTF-8 pagination header {lower}"
                    )));
                };
                if !raw.trim().is_empty() {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} indicated pagination via header {lower}"
                    )));
                }
            }
            "x-truncated" => {
                let Ok(raw) = value.to_str() else {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} returned non-UTF-8 truncation header {lower}"
                    )));
                };
                let trimmed = raw.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("false") {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} indicated truncation via header {lower}"
                    )));
                }
            }
            "x-total-count" => {
                let Ok(raw) = value.to_str() else {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} returned non-UTF-8 header {lower}"
                    )));
                };
                let parsed: usize = raw.trim().parse().map_err(|_| {
                    ScaleSetError::UpstreamUnavailable(format!(
                        "{label} returned invalid numeric header {lower}"
                    ))
                })?;
                if let Some(prev) = header_total_count
                    && prev != parsed
                {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} returned conflicting {lower} headers"
                    )));
                }
                header_total_count = Some(parsed);
            }
            _ => {}
        }
    }

    let trimmed = trim_bom(body);
    if trimmed.is_empty() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "{label} returned empty body"
        )));
    }
    let root: Value = serde_json::from_slice(trimmed).map_err(|_| {
        ScaleSetError::UpstreamUnavailable(format!("{label} returned malformed JSON"))
    })?;
    let Some(obj) = root.as_object() else {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "{label} returned non-object JSON payload"
        )));
    };

    let mut body_total_count: Option<usize> = None;
    for (key, val) in obj {
        let lower = key.to_ascii_lowercase();
        match lower.as_str() {
            "continuationtoken" | "continuation_token" | "nextlink" | "next_link"
            | "@odata.nextlink" | "odata.nextlink" | "nextpage" | "next_page" | "nextcursor"
            | "next_cursor" => {
                let empty_or_null =
                    val.is_null() || val.as_str().is_some_and(|s| s.trim().is_empty());
                if !empty_or_null {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} indicated pagination via field {lower}"
                    )));
                }
            }
            "hasmore" | "has_more" | "truncated" | "istruncated" | "is_truncated"
            | "incomplete_results" | "incompleteresults" => {
                if !val.is_null() && val.as_bool() != Some(false) {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} indicated truncated results via field {lower}"
                    )));
                }
            }
            "totalcount" | "total_count" if !val.is_null() => {
                let parsed = val
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        ScaleSetError::UpstreamUnavailable(format!(
                            "{label} returned invalid {lower} field"
                        ))
                    })?;
                if let Some(prev) = body_total_count
                    && prev != parsed
                {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "{label} returned conflicting {lower} fields"
                    )));
                }
                body_total_count = Some(parsed);
            }
            _ => {}
        }
    }

    let count = obj
        .get("count")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| {
            ScaleSetError::UpstreamUnavailable(format!(
                "{label} missing or invalid integer count field"
            ))
        })?;
    let raw_items = obj.get("value").and_then(Value::as_array).ok_or_else(|| {
        ScaleSetError::UpstreamUnavailable(format!("{label} missing or non-array value field"))
    })?;

    if count != raw_items.len() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "{label} returned contradictory count ({count}) vs value length ({})",
            raw_items.len()
        )));
    }
    if let Some(total) = header_total_count
        && total != raw_items.len()
    {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "{label} returned contradictory x-total-count ({total}) vs value length ({})",
            raw_items.len()
        )));
    }
    if let Some(total) = body_total_count
        && total != raw_items.len()
    {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "{label} returned contradictory totalCount ({total}) vs value length ({})",
            raw_items.len()
        )));
    }

    let mut sets = Vec::with_capacity(raw_items.len());
    let mut seen_ids = HashSet::with_capacity(raw_items.len());
    let mut seen_names = HashSet::with_capacity(raw_items.len());

    for item in raw_items {
        let Some(item_obj) = item.as_object() else {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "{label} returned non-object scale set entry"
            )));
        };
        let id = item_obj
            .get("id")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                ScaleSetError::UpstreamUnavailable(format!(
                    "{label} returned scale set entry with missing or non-positive id"
                ))
            })?;
        let name = item_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.trim() == *s)
            .ok_or_else(|| {
                ScaleSetError::UpstreamUnavailable(format!(
                    "{label} returned scale set entry with missing or invalid name"
                ))
            })?;
        let runner_group_id = item_obj
            .get("runnerGroupId")
            .and_then(Value::as_i64)
            .filter(|&gid| gid > 0)
            .ok_or_else(|| {
                ScaleSetError::UpstreamUnavailable(format!(
                    "{label} returned scale set entry with missing or non-positive runnerGroupId"
                ))
            })?;
        let ss: RunnerScaleSet = serde_json::from_value(item.clone()).map_err(|_| {
            ScaleSetError::UpstreamUnavailable(format!(
                "{label} returned malformed scale set entry"
            ))
        })?;
        if ss.id != id || ss.name != name || ss.runner_group_id != runner_group_id {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "{label} returned inconsistent scale set entry fields"
            )));
        }
        if !seen_ids.insert(ss.id) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "{label} returned duplicate scale set id {}",
                ss.id
            )));
        }
        if !seen_names.insert(ss.name.to_ascii_lowercase()) {
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "{label} returned duplicate scale set name"
            )));
        }
        sets.push(ss);
    }

    Ok(sets)
}

async fn send_bounded_secret_classified(
    req: PendingRequest,
    label: &str,
) -> Result<(u16, Zeroizing<Vec<u8>>), PollMessageError> {
    let (status, _headers, body) = send_bounded_inner_classified(req, label, false)
        .await?
        .ok_or_else(|| {
            PollMessageError::Transient(ScaleSetError::UpstreamUnavailable(format!(
                "{label}: request timed out"
            )))
        })?;
    Ok((status, Zeroizing::new(body)))
}

async fn send_bounded_with_headers(
    req: PendingRequest,
    label: &str,
) -> Result<(u16, HeaderMap, Vec<u8>), ScaleSetError> {
    send_bounded_inner_classified(req, label, false)
        .await
        .map_err(PollMessageError::into_scale_set_error)?
        .ok_or_else(|| ScaleSetError::UpstreamUnavailable(format!("{label}: request timed out")))
}

async fn send_bounded(req: PendingRequest, label: &str) -> Result<(u16, Vec<u8>), ScaleSetError> {
    let (status, _headers, body) = send_bounded_with_headers(req, label).await?;
    Ok((status, body))
}

async fn send_bounded_allow_timeout_classified(
    req: PendingRequest,
    label: &str,
) -> Result<Option<(u16, Vec<u8>)>, PollMessageError> {
    Ok(send_bounded_inner_classified(req, label, true)
        .await?
        .map(|(status, _headers, body)| (status, body)))
}

async fn send_bounded_inner_classified(
    req: PendingRequest,
    label: &str,
    allow_timeout: bool,
) -> Result<Option<(u16, HeaderMap, Vec<u8>)>, PollMessageError> {
    let response = match req.stream().await {
        Ok(res) => res,
        Err(err) if allow_timeout && err.is_timeout() => return Ok(None),
        Err(err) => {
            tracing::warn!(
                timeout = err.is_timeout(),
                op = label,
                "Scale Set request failed"
            );
            return Err(PollMessageError::Transient(
                ScaleSetError::UpstreamUnavailable(format!("{label}: request failed")),
            ));
        }
    };
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let length = response
        .header("content-length")
        .and_then(|v| v.parse().ok());
    let body = orbit_http::read_bounded_stream(length, response.chunks(), BODY_LIMIT)
        .await
        .map_err(|_| {
            PollMessageError::Fatal(ScaleSetError::UpstreamUnavailable(format!(
                "{label}: body exceeded limit"
            )))
        })?;
    Ok(Some((status, headers, body)))
}
