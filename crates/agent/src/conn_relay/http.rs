use std::io;
use std::time::Duration;

use futures::{Stream, TryStreamExt as _};
use orbit_proto::ActionError;
use orbit_proto::conn::{
    LineDiff, MAX_WORK_BYTES, RunState, TaskDelivery, ThreadActivity, Usage, Work,
    workspace_project_id,
};
use orbit_proto::rpc::{
    AnnotationDeliver, AnnotationDeliverReply, ModelCatalogDeliver, ModelCatalogReply,
    TaskDeliverReply, TaskMetricsReply, TaskOwnerThread, TaskOwnerThreadReply, TaskTurn,
    TaskTurnModel, TaskTurnReply, TaskTurnTarget,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::io::StreamReader;
use zeroize::Zeroizing;

const MAX_LINE: usize = 32 * 1024;
const MAX_MCP_REPLY: usize = 512 * 1024;
const MAX_METRIC_BYTES: usize = 256 * 1024;
const MCP_VERSION: &str = "2025-06-18";
/// The longest `conn_thread_wait` Conn Server holds open (`MAX_WAIT_MS`, one hour). A wait that
/// reaches it answers `timedOut` and is asked again.
const WAIT_MS: u64 = 60 * 60 * 1000;
/// The HTTP limit of one wait: Conn's own limit, and room for its answer.
const WAIT_REQUEST: Duration = Duration::from_millis(WAIT_MS + 60_000);
/// The longest refusal text passed on to the task.
const MAX_REFUSAL: usize = 500;

#[derive(Clone)]
pub struct Session {
    origin: String,
    token: Zeroizing<String>,
}

impl Session {
    pub fn new(origin: String, token: Zeroizing<String>) -> Self {
        Self { origin, token }
    }

    fn mcp(&self, http: &Client) -> RequestBuilder {
        http.post(format!("{}/mcp", self.origin))
            .bearer_auth(self.token.as_str())
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", MCP_VERSION)
    }

    /// A `GET` of the Orbit route `path` (from `/api/orbit/`), with this session's token.
    pub(super) fn orbit_get(&self, http: &Client, path: &str) -> RequestBuilder {
        http.get(format!("{}/api/orbit/{path}", self.origin))
            .bearer_auth(self.token.as_str())
            .header("accept", "application/json")
    }

    pub(super) async fn verify_environment(
        &self,
        http: &Client,
        expected: &str,
        unavailable: &'static str,
    ) -> Result<(), &'static str> {
        use crate::conn_guest::{self, ENVIRONMENT_PATH};

        // Check the live server before sending it either the session or the delivery.
        let document = http
            .get(format!("{}{ENVIRONMENT_PATH}", self.origin))
            .send()
            .await
            .map_err(|_| unavailable)?;
        let status = document.status().as_u16();
        let body = orbit_http::read_bounded_bytes(document, conn_guest::MAX_ANSWER as usize)
            .await
            .map_err(|_| unavailable)?;
        let document = std::str::from_utf8(&body).map_err(|_| unavailable)?;
        let environment =
            conn_guest::parse_environment(status, document).map_err(|_| unavailable)?;
        if environment.id != expected {
            return Err(super::ENVIRONMENT_MISMATCH);
        }

        Ok(())
    }

    pub(super) async fn model_catalog(
        &self,
        http: &Client,
        call: &ModelCatalogDeliver,
    ) -> Result<ModelCatalogReply, &'static str> {
        use super::CATALOG_UNAVAILABLE;

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Delivery<'a> {
            environment_id: &'a str,
            revision: u64,
            catalog: &'a orbit_proto::rpc::ModelCatalog,
        }
        let response = http
            .post(format!("{}/api/orbit/model-catalog", self.origin))
            .bearer_auth(self.token.as_str())
            .json(&Delivery {
                environment_id: &call.environment_id,
                revision: call.catalog.revision,
                catalog: &call.catalog,
            })
            .send()
            .await
            .map_err(|_| CATALOG_UNAVAILABLE)?;
        // Never forward a receiver's error page, credentials or other untrusted text.
        if response.status() != StatusCode::OK {
            return Err(CATALOG_UNAVAILABLE);
        }
        let body = orbit_http::read_bounded_bytes(response, 1024)
            .await
            .map_err(|_| CATALOG_UNAVAILABLE)?;
        if !body.trim_ascii_start().starts_with(b"{") {
            return Err(CATALOG_UNAVAILABLE);
        }
        let ack: ModelCatalogReply =
            serde_json::from_slice(&body).map_err(|_| CATALOG_UNAVAILABLE)?;
        if ack.revision != call.catalog.revision {
            return Err(CATALOG_UNAVAILABLE);
        }
        Ok(ack)
    }

    /// Has the Conn Server's CLI for `driver` send one message to `model`, and waits for the reply.
    ///
    /// # Errors
    /// [`MESSAGE_UNAVAILABLE`] when nothing was sent, [`MESSAGE_FAILED`] when no answer came back.
    pub async fn message(
        &self,
        http: &Client,
        environment: &str,
        driver: &str,
        model: &str,
        router: &str,
    ) -> Result<(), ActionError> {
        use orbit_proto::conn::{MESSAGE_FAILED, MESSAGE_UNAVAILABLE};
        let unavailable = |text| ActionError::coded(MESSAGE_UNAVAILABLE, text);
        let failed = |text: &str| ActionError::coded(MESSAGE_FAILED, text);
        let response = http
            .post(format!("{}/api/orbit/message", self.origin))
            .bearer_auth(self.token.as_str())
            .json(&json!({
                "environmentId": environment, "driver": driver, "model": model, "router": router,
            }))
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() {
                    unavailable("Conn Server is not reachable")
                } else {
                    failed("Conn Server did not answer in time")
                }
            })?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
                return Err(unavailable("Conn Server is too old to send a message"));
            }
            StatusCode::CONFLICT => {
                return Err(unavailable("the machine runs another Conn Server"));
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(unavailable("Conn Server refused the session"));
            }
            status => return Err(failed(&format!("Conn Server answered HTTP {status}"))),
        }
        let reply: serde_json::Value = orbit_http::read_bounded_json(response, 4096)
            .await
            .map_err(|_| failed("Conn Server's answer cannot be read"))?;
        if reply["answered"] == true {
            return Ok(());
        }
        let reason = orbit_redact::redact_credentials(
            reply["reason"]
                .as_str()
                .unwrap_or("the model did not answer"),
        );
        // Only Conn Server's own word proves that nothing went out.
        Err(if reply["sent"] == false {
            ActionError::coded(MESSAGE_UNAVAILABLE, reason)
        } else {
            failed(&reason)
        })
    }

    pub(super) async fn deliver(
        &self,
        http: &Client,
        call: &AnnotationDeliver,
    ) -> Result<AnnotationDeliverReply, &'static str> {
        use super::{DELIVERY_UNAVAILABLE, ENVIRONMENT_MISMATCH};
        const MAX_REPLY: usize = 64 * 1024;
        let response = http
            .post(format!("{}/api/orbit/annotations/deliver", self.origin))
            .bearer_auth(self.token.as_str())
            .json(&json!({
                "environmentId": call.environment_id,
                "threadId": call.thread_id,
                "annotationId": call.annotation_id,
                "revision": call.revision,
            }))
            .send()
            .await
            .map_err(|_| DELIVERY_UNAVAILABLE)?;
        let status = response.status();
        let reply: serde_json::Value = orbit_http::read_bounded_json(response, MAX_REPLY)
            .await
            .map_err(|_| DELIVERY_UNAVAILABLE)?;
        // Only a top-level reason with the matching status can make a failure permanent.
        match (status, reply["reason"].as_str()) {
            (StatusCode::OK, _) => reply["posted"]
                .as_bool()
                .map(|posted| AnnotationDeliverReply { posted })
                .ok_or(DELIVERY_UNAVAILABLE),
            (StatusCode::NOT_FOUND, Some("thread_not_found")) => {
                Err("conn.thread_missing: Conn could not find the thread")
            }
            (StatusCode::NOT_FOUND, Some("annotation_not_found")) => {
                Err("conn.annotation_missing: Conn could not find the annotation")
            }
            (StatusCode::CONFLICT, Some("environment_mismatch")) => Err(ENVIRONMENT_MISMATCH),
            _ => Err(DELIVERY_UNAVAILABLE),
        }
    }

    pub(super) async fn create_owner_thread(
        &self,
        http: &Client,
        call: &TaskOwnerThread,
    ) -> TaskOwnerThreadReply {
        use super::{ENVIRONMENT_MISMATCH, OWNER_THREAD_UNAVAILABLE, owner_failure};
        use orbit_proto::rpc::{TASK_EFFORT_REFUSED, TASK_MODEL_REFUSED};

        let unavailable = || owner_failure(OWNER_THREAD_UNAVAILABLE);
        let Ok(response) = http
            .post(format!("{}/api/orbit/tasks/owner-thread", self.origin))
            .bearer_auth(self.token.as_str())
            .json(&json!({
                "environmentId": call.environment_id, "requestId": call.request_id,
                "title": call.title, "model": task_model_body(&call.model),
            }))
            .send()
            .await
        else {
            return unavailable();
        };
        let status = response.status();
        let reply =
            match orbit_http::read_bounded_json::<serde_json::Value>(response, 64 * 1024).await {
                Ok(reply) => reply,
                // Axum can refuse malformed input with plain text. Never relay that text.
                Err(orbit_http::BodyError::Decode(_)) => serde_json::Value::Null,
                Err(_) => return unavailable(),
            };
        let permanent = |code: &str, message: &str| TaskOwnerThreadReply::Permanent {
            code: code.to_owned(),
            message: message.to_owned(),
        };
        let expected_id = format!("orbit-task-owner:{}", call.request_id.hyphenated());
        match (status, reply["reason"].as_str()) {
            (StatusCode::OK, _) => match (reply["threadId"].as_str(), reply["created"].as_bool()) {
                (Some(id), Some(created)) if id == expected_id => TaskOwnerThreadReply::Created {
                    thread_id: id.to_owned(),
                    created,
                },
                _ => unavailable(),
            },
            (StatusCode::CONFLICT, Some("environment_mismatch")) => {
                owner_failure(ENVIRONMENT_MISMATCH)
            }
            (StatusCode::CONFLICT, Some("thread_archived")) => permanent(
                orbit_proto::rpc::THREAD_ARCHIVED,
                "The task owner thread is archived",
            ),
            (StatusCode::BAD_REQUEST, Some("model_refused")) => {
                permanent(TASK_MODEL_REFUSED, "Conn refused the task owner model")
            }
            (StatusCode::BAD_REQUEST, Some("effort_refused")) => {
                permanent(TASK_EFFORT_REFUSED, "Conn refused the task owner effort")
            }
            (StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY, _) => permanent(
                "conn.invalid_request",
                "Conn refused the task owner request",
            ),
            _ => unavailable(),
        }
    }

    /// Hands one task event to the owner thread's Conn Server. Only a refusal the same event meets again is permanent.
    pub(super) async fn deliver_task(
        &self,
        http: &Client,
        event: &TaskDelivery,
    ) -> TaskDeliverReply {
        use super::{ENVIRONMENT_MISMATCH, TASK_UNAVAILABLE, permanent, retryable};
        const MAX_REPLY: usize = 64 * 1024;
        let Ok(response) = http
            .post(format!("{}/api/orbit/tasks/deliver", self.origin))
            .bearer_auth(self.token.as_str())
            .json(event)
            .send()
            .await
        else {
            return retryable(TASK_UNAVAILABLE);
        };
        let status = response.status();
        // A body Conn Server cannot read has no reason: axum refuses it with one of these and its own text.
        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return permanent("conn.invalid_event: Conn refused the task event as invalid");
        }
        let Ok(reply) =
            orbit_http::read_bounded_json::<serde_json::Value>(response, MAX_REPLY).await
        else {
            return retryable(TASK_UNAVAILABLE);
        };
        match (status, reply["reason"].as_str()) {
            (StatusCode::OK, _) => match (reply["posted"].as_bool(), reply["synced"].as_bool()) {
                (Some(posted), Some(synced)) => TaskDeliverReply::Delivered {
                    posted,
                    synced,
                    // A Conn Server from before subagent attachment leaves it out: it attached nothing.
                    attached: reply["attached"].as_bool().unwrap_or(false),
                },
                _ => retryable(TASK_UNAVAILABLE),
            },
            (StatusCode::NOT_FOUND, Some("thread_not_found")) => {
                permanent("conn.thread_missing: Conn could not find the thread")
            }
            (StatusCode::CONFLICT, Some("thread_archived")) => {
                permanent("conn.thread_archived: The thread is archived")
            }
            (StatusCode::CONFLICT, Some("environment_mismatch")) => permanent(ENVIRONMENT_MISMATCH),
            _ => retryable(TASK_UNAVAILABLE),
        }
    }

    pub(super) async fn events(
        &self,
        http: &Client,
    ) -> Result<
        impl Stream<Item = Result<String, tokio_util::codec::LinesCodecError>> + use<>,
        EventError,
    > {
        let response = http
            .get(format!("{}/api/orbit/events", self.origin))
            .bearer_auth(self.token.as_str())
            .header("accept", "text/event-stream")
            .send()
            .await
            .map_err(|_| EventError::Unreachable)?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(EventError::Auth),
            StatusCode::OK
                if response
                    .headers()
                    .get("content-type")
                    .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream")) => {}
            status => return Err(EventError::InvalidResponse(status)),
        }
        let bytes = response.bytes_stream().map_err(io::Error::other);
        Ok(FramedRead::new(
            StreamReader::new(bytes),
            LinesCodec::new_with_max_length(MAX_LINE),
        ))
    }

    pub(super) async fn turn(
        &self,
        http: &Client,
        workspace: &str,
        call: TaskTurn,
    ) -> Result<TaskTurnReply, String> {
        let response = mcp_send(self.mcp(http).json(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": MCP_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "orbit-agent", "version": env!("CARGO_PKG_VERSION")}
            }
        })))
        .await?;
        let session = response
            .headers()
            .get("mcp-session-id")
            .cloned()
            .ok_or(MCP_INVALID)?;
        let mcp = self.mcp(http).header("mcp-session-id", session.clone());
        mcp_send(mcp.try_clone().ok_or(MCP_INVALID)?.json(&json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        })))
        .await?;
        let result = prompt(&mcp, workspace, call).await;
        // Conn keeps transport sessions in memory. An aborted call leaves one to expire.
        let close = http
            .delete(format!("{}/mcp", self.origin))
            .bearer_auth(self.token.as_str())
            .header("mcp-session-id", session)
            .timeout(Duration::from_secs(2));
        // Closing the transport does not stop the run or delay the RPC reply.
        tokio::spawn(async move {
            let _ = close.send().await;
        });
        result
    }

    /// Opens an MCP session for [`Self::wait_settled`]. `Err` is how the call ended.
    pub(super) async fn wait_session(&self, http: &Client) -> Result<WaitMcp, WaitEnd> {
        let response = wait_send(self.mcp(http).json(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": MCP_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "orbit-agent", "version": env!("CARGO_PKG_VERSION")}
            }
        })))
        .await
        .map_err(|end| match end {
            WaitEnd::Evicted => WaitEnd::Refused(refusal("its MCP endpoint answered HTTP 404.")),
            end => end,
        })?;
        let id = response
            .headers()
            .get("mcp-session-id")
            .cloned()
            .ok_or_else(|| WaitEnd::Refused("Conn Server opened no MCP session.".into()))?;
        let mcp = WaitMcp {
            http: http.clone(),
            origin: self.origin.clone(),
            token: self.token.clone(),
            id,
        };
        wait_send(mcp.request(http).json(&json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        })))
        .await?;
        Ok(mcp)
    }

    pub(super) async fn metrics(
        &self,
        http: &Client,
        thread: &str,
        run: Option<&str>,
        base: Option<&str>,
        timeout: Duration,
    ) -> TaskMetricsReply {
        // The caller checked that the base is a commit ID: nothing in it needs escaping.
        let line_diff = base.map_or_else(
            || "line-diff".to_owned(),
            |base| format!("line-diff?base={base}"),
        );
        let (usage, line_diff, activity) = tokio::join!(
            self.metric::<Usage>(http, thread, "usage", timeout),
            self.metric::<LineDiff>(http, thread, &line_diff, timeout),
            tokio::time::timeout(timeout, self.activity(http, thread, run, timeout)),
        );
        TaskMetricsReply {
            usage,
            line_diff,
            activity: activity.ok().flatten(),
        }
    }

    /// Conn Server's unsaved-work snapshot of every checkout it knows (`GET /api/orbit/work`),
    /// passed on as Conn Server sent it. A Conn Server that cannot be reached, answers anything but
    /// HTTP 200, or sends a body that is unreadable or over [`MAX_WORK_BYTES`] is an error, never
    /// clean work.
    pub(super) async fn work(&self, http: &Client, timeout: Duration) -> Result<Work, String> {
        let response = http
            .get(format!("{}/api/orbit/work", self.origin))
            .bearer_auth(self.token.as_str())
            .header("accept", "application/json")
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| "conn.unavailable: Conn did not answer the work request")?;
        if response.status() != StatusCode::OK {
            return Err(format!(
                "conn.request_failed: Conn returned HTTP {}",
                response.status()
            ));
        }
        // The reply must fit in one NATS message.
        orbit_http::read_bounded_json(response, MAX_WORK_BYTES)
            .await
            .map_err(|_| "conn.response_invalid: Conn returned an unreadable work snapshot".into())
    }

    /// The thread's live activity, from the read-only tools every Conn Server serves:
    /// `conn_thread_read` for its runs and items, and `conn_thread_wait` with
    /// `untilDelegatedWorkSettled` and a 1 ms limit for whether its delegated work is settled.
    /// `None` when Conn did not answer the read. With `run`, also the state of exactly that run
    /// ([`Self::run_state`]), read last: a run that ended before the thread was read says so.
    async fn activity(
        &self,
        http: &Client,
        thread: &str,
        run: Option<&str>,
        timeout: Duration,
    ) -> Option<ThreadActivity> {
        // Dropping the session closes it in Conn, also when the metrics deadline cancels the read.
        let mcp = self.wait_session(http).await.ok()?;
        let mut activity = read_activity(&mcp.request(http), thread).await?;
        if let Some(run) = run {
            activity.run = self.run_state(http, thread, run, timeout).await;
        }
        Some(activity)
    }

    /// The state of exactly run `run`. `None` when Conn does not know it, does not serve the route
    /// yet, or answered about another run: the caller must read that as an unknown state.
    async fn run_state(
        &self,
        http: &Client,
        thread: &str,
        run: &str,
        timeout: Duration,
    ) -> Option<RunState> {
        self.metric::<RunState>(http, thread, &format!("runs/{run}"), timeout)
            .await
            .ok()
            .filter(|state| state.run_id == run)
    }

    async fn metric<T: DeserializeOwned>(
        &self,
        http: &Client,
        thread: &str,
        kind: &str,
        timeout: Duration,
    ) -> Result<T, String> {
        let invalid = "conn.response_invalid: Conn returned unreadable thread metrics";
        let response = http
            .get(format!("{}/api/orbit/threads/{thread}/{kind}", self.origin))
            .bearer_auth(self.token.as_str())
            .header("accept", "application/json")
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| "conn.unavailable: Conn did not answer the metrics request")?;
        if response.status() != StatusCode::OK {
            return Err(format!(
                "conn.request_failed: Conn returned HTTP {}",
                response.status()
            ));
        }
        // The final reply, including both metrics, must fit in one NATS message.
        orbit_http::read_bounded_json(response, MAX_METRIC_BYTES)
            .await
            .map_err(|_| invalid.into())
    }
}

/// An MCP session that asks Conn Server whether a thread's work is settled. Dropping it ends
/// the session in Conn, also when its wait is abandoned with the stream.
pub(super) struct WaitMcp {
    http: Client,
    origin: String,
    token: Zeroizing<String>,
    id: reqwest::header::HeaderValue,
}

/// How a wait ended, other than with a settled result run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WaitEnd {
    /// Conn refused the call for good: the tool, its arguments or the thread. Conn's text.
    Refused(String),
    /// Conn refused the session (HTTP 401 or 403); a new session may be accepted.
    Auth,
    /// Conn no longer knows the MCP session (HTTP 404): it evicts old ones. Open a new one.
    Evicted,
    /// The connection dropped or Conn answered with a server error: ask again with the stream.
    Dropped,
}

impl WaitMcp {
    fn request(&self, http: &Client) -> RequestBuilder {
        http.post(format!("{}/mcp", self.origin))
            .bearer_auth(self.token.as_str())
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", MCP_VERSION)
            .header("mcp-session-id", self.id.clone())
    }

    /// One `conn_thread_wait` with `untilDelegatedWorkSettled`, held up to Conn's limit:
    /// `Ok(Some(run))` with the result run once the work is settled, `Ok(None)` when the wait
    /// reached the limit. Unknown answer fields are ignored.
    pub(super) async fn wait_settled(
        &self,
        http: &Client,
        thread: &str,
    ) -> Result<Option<String>, WaitEnd> {
        let response = wait_send(self.request(http).timeout(WAIT_REQUEST).json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "conn_thread_wait", "arguments": {
                "threadId": thread, "untilDelegatedWorkSettled": true, "timeoutMs": WAIT_MS
            }}
        })))
        .await?;
        let sse = response
            .headers()
            .get("content-type")
            .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
        let body = orbit_http::read_bounded_bytes(response, MAX_MCP_REPLY)
            .await
            .map_err(|_| WaitEnd::Dropped)?;
        let unreadable =
            || WaitEnd::Refused("Conn Server sent an unreadable conn_thread_wait answer.".into());
        let reply: serde_json::Value = if sse {
            std::str::from_utf8(&body)
                .map_err(|_| unreadable())?
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                .find(|reply| reply.get("result").is_some() || reply.get("error").is_some())
                .ok_or_else(unreadable)?
        } else {
            serde_json::from_slice(&body).map_err(|_| unreadable())?
        };
        settled(&reply).ok_or_else(unreadable)?
    }
}

impl Drop for WaitMcp {
    /// Ends the MCP session; Conn keeps transport sessions in memory.
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let close = self
            .http
            .delete(format!("{}/mcp", self.origin))
            .bearer_auth(self.token.as_str())
            .header("mcp-session-id", self.id.clone())
            .timeout(Duration::from_secs(2));
        runtime.spawn(async move {
            let _ = close.send().await;
        });
    }
}

/// A `conn_thread_wait` reply: `Some(Ok(Some(run)))` settled, `Some(Ok(None))` timed out,
/// `Some(Err(Refused))` refused by Conn, `None` unreadable.
fn settled(reply: &serde_json::Value) -> Option<Result<Option<String>, WaitEnd>> {
    if let Some(error) = reply.get("error") {
        let text = error["message"]
            .as_str()
            .unwrap_or("Conn Server refused conn_thread_wait.");
        return Some(Err(WaitEnd::Refused(refusal(text))));
    }
    let result = reply.get("result")?;
    if result["isError"] == true {
        let text = result["content"][0]["text"]
            .as_str()
            .or_else(|| result["structuredContent"]["error"]["message"].as_str())
            .unwrap_or("Conn Server refused conn_thread_wait.");
        return Some(Err(WaitEnd::Refused(refusal(text))));
    }
    let answer = &result["structuredContent"];
    match answer["timedOut"].as_bool()? {
        true => Some(Ok(None)),
        false => {
            let run = answer["resultRun"]["runId"].as_str()?;
            super::file_id(run).then(|| Ok(Some(run.to_owned())))
        }
    }
}

/// Conn's refusal text, one line and bounded.
fn refusal(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_REFUSAL)
        .collect();
    format!(
        "Conn Server refused to report when the agent's work settles: {}",
        line.trim()
    )
}

async fn wait_send(request: RequestBuilder) -> Result<Response, WaitEnd> {
    let response = request.send().await.map_err(|_| WaitEnd::Dropped)?;
    match response.status() {
        status if status.is_success() => Ok(response),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(WaitEnd::Auth),
        StatusCode::NOT_FOUND => Err(WaitEnd::Evicted),
        StatusCode::METHOD_NOT_ALLOWED => Err(WaitEnd::Refused(refusal(
            "its MCP endpoint answered HTTP 405.",
        ))),
        _ => Err(WaitEnd::Dropped),
    }
}

#[derive(Debug)]
pub(super) enum EventError {
    Auth,
    /// Nobody answers there.
    Unreachable,
    Disconnected,
    InvalidResponse(StatusCode),
}

impl std::fmt::Display for EventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth => f.write_str("Conn rejected the relay session"),
            Self::Unreachable => f.write_str("Conn Server does not answer"),
            Self::Disconnected => f.write_str("Conn event stream disconnected"),
            Self::InvalidResponse(status) => write!(f, "Conn event stream returned HTTP {status}"),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    thread_id: String,
    model_selection: Option<serde_json::Value>,
}

const MCP_INVALID: &str = "conn.response_invalid: Conn returned an unreadable MCP answer";

/// Reads [`ThreadActivity`] on an open MCP session. Unknown answer fields are ignored.
async fn read_activity(mcp: &RequestBuilder, thread: &str) -> Option<ThreadActivity> {
    #[derive(serde::Deserialize)]
    struct Read {
        thread: ReadThread,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ReadThread {
        thread_id: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        active_run_id: Option<String>,
        #[serde(default)]
        latest_run_id: Option<String>,
        #[serde(default)]
        run_count: u64,
        #[serde(default)]
        item_count: u64,
        #[serde(default)]
        updated_at: Option<String>,
        #[serde(default, rename = "lastWorkProgressAt")]
        last_work_progress_at: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Wait {
        timed_out: bool,
    }

    let read: Read = tool(
        mcp,
        "conn_thread_read",
        json!({"threadId": thread, "limit": 1, "runLimit": 1, "maxCharsPerItem": 1}),
    )
    .await
    .ok()?;
    if read.thread.thread_id != thread {
        return None;
    }
    // A wait that times out at once means Conn still holds a run or delegated work open.
    let wait = tool::<Wait>(
        mcp,
        "conn_thread_wait",
        json!({"threadId": thread, "untilDelegatedWorkSettled": true, "timeoutMs": 1}),
    )
    .await
    .ok();
    Some(ThreadActivity {
        status: read.thread.status,
        active_run_id: read.thread.active_run_id,
        run_count: read.thread.run_count,
        item_count: read.thread.item_count,
        updated_at: read.thread.updated_at,
        last_work_progress_at: read.thread.last_work_progress_at,
        work_settled: wait.map(|wait| !wait.timed_out),
        latest_run_id: read.thread.latest_run_id,
        run: None,
    })
}

fn review_unavailable() -> String {
    refuse(
        orbit_proto::rpc::REVIEW_UNAVAILABLE,
        "Check Conn Server read-only review support, the selected provider and checkout HEAD, then use task:start.",
    )
}

/// Sends `call`'s prompt, on its thread or on one launched for it.
async fn prompt(
    mcp: &RequestBuilder,
    workspace: &str,
    call: TaskTurn,
) -> Result<TaskTurnReply, String> {
    let (target, review) = match call.target {
        TaskTurnTarget::Review {
            target,
            commit,
            base,
            round,
            repair,
            target_branch,
            evidence,
            supersedes,
        } => (
            *target,
            Some((
                commit,
                base,
                round,
                repair,
                target_branch,
                evidence,
                supersedes,
            )),
        ),
        target => (target, None),
    };
    let restricted = review.is_some();
    let thread_id = match target {
        TaskTurnTarget::Review { .. } => return Err(MCP_INVALID.into()),
        TaskTurnTarget::Existing { thread_id } => thread_id,
        TaskTurnTarget::New { title, model } => {
            let selection = model_selection(&model);
            // The thread runs in the bound task checkout itself: Conn Server needs no project row for it,
            // only the project id an MCP client outside a Conn thread must name.
            let launched = tool::<Thread>(
                mcp,
                if restricted {
                    "orbit_review_launch"
                } else {
                    "conn_thread_launch"
                },
                json!({
                    "projectId": workspace_project_id(workspace),
                    "workspaceStrategy": {"type": "existing_folder", "folderPath": workspace},
                    "title": title,
                    "runtimeMode": if restricted {"approval-required"} else {"full-access"},
                    "modelSelection": selection,
                    "clientRequestId": call.request_id
                }),
            )
            .await?;
            match launched.model_selection.as_ref() {
                // A retried launch replays the first one: its idle thread keeps the selection it launched with
                // when that launch's first send was refused. A corrected selection is configured on it before
                // the prompt goes out.
                Some(saved) if saved.get("exact").is_none() && !selection_saved(&model, saved) => {
                    configure(mcp, &launched.thread_id, &model).await?;
                }
                saved => selection_applied(&model, saved)?,
            }
            launched.thread_id
        }
        TaskTurnTarget::Configure { thread_id, model } => {
            configure(mcp, &thread_id, &model).await?;
            thread_id
        }
    };
    if restricted != thread_id.starts_with(orbit_proto::rpc::REVIEW_THREAD)
        || !super::file_id(&thread_id)
    {
        return Err(MCP_INVALID.into());
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Sent {
        thread_id: String,
        run_id: String,
    }

    let mut args = json!({
        "threadId": thread_id,
        "message": call.prompt,
        "mode": "queue",
        "clientRequestId": call.request_id
    });
    let send =
        if let Some((commit, base, round, repair, target_branch, evidence, supersedes)) = review {
            let ready: serde_json::Value = tool(
            mcp,
            "orbit_review_ready",
            json!({"threadId":thread_id,"supersedes":supersedes,"clientRequestId":call.request_id}),
        )
        .await?;
            if ready["readOnly"] != true || ready["threadId"] != thread_id {
                return Err(review_unavailable());
            }
            args["commit"] = json!(commit);
            args["base"] = json!(base);
            args["round"] = json!(round);
            args["repair"] = json!(repair);
            args["targetBranch"] = json!(target_branch);
            if let Some(evidence) = evidence {
                args["evidence"] = json!(evidence);
            }
            "orbit_review_send"
        } else {
            "conn_thread_send"
        };
    let sent: Sent = tool(mcp, send, args).await?;
    if sent.thread_id != thread_id || sent.run_id.is_empty() {
        return Err(MCP_INVALID.into());
    }
    Ok(TaskTurnReply {
        thread_id,
        run_id: sent.run_id,
    })
}

/// Selects `model` on the thread, then reads back what the Conn Server saved: it shows whether the selection was
/// checked.
async fn configure(
    mcp: &RequestBuilder,
    thread_id: &str,
    model: &TaskTurnModel,
) -> Result<(), String> {
    tool::<serde::de::IgnoredAny>(
        mcp,
        "conn_thread_configure",
        json!({"threadId": thread_id, "modelSelection": model_selection(model)}),
    )
    .await?;
    let saved =
        tool::<Thread>(mcp, "conn_thread_configure", json!({"threadId": thread_id})).await?;
    selection_applied(model, saved.model_selection.as_ref())
}

/// Whether a thread's saved selection is `model`: the same instance and model, and the effort as the value of the
/// option the Conn Server turned it into, or no option when `model` has no effort. Option IDs stay the driver's.
fn selection_saved(model: &TaskTurnModel, saved: &serde_json::Value) -> bool {
    let values: Vec<&serde_json::Value> = match saved.get("options") {
        Some(serde_json::Value::Array(options)) => {
            options.iter().filter_map(|o| o.get("value")).collect()
        }
        Some(serde_json::Value::Object(options)) => options.values().collect(),
        _ => Vec::new(),
    };
    let effort = match &model.effort {
        Some(effort) => values
            .iter()
            .any(|value| value.as_str() == Some(effort.as_str())),
        None => values.is_empty(),
    };
    saved.get("instanceId").and_then(serde_json::Value::as_str) == Some(model.instance_id.as_str())
        && saved.get("model").and_then(serde_json::Value::as_str) == Some(model.model.as_str())
        && effort
}

/// The text for an effort an older Conn Server accepted and did not apply.
const EFFORT_NOT_APPLIED_TEXT: &str =
    "The Conn Server did not apply the task's reasoning effort. Update the Conn Server.";

/// The coded task error for a refusal made on the Conn Server side.
fn refuse(code: &str, text: &str) -> String {
    orbit_proto::ActionError::coded(code, text)
        .message()
        .to_owned()
}

/// The text for a selection an older Conn Server accepted and did not check.
const SELECTION_NOT_CHECKED_TEXT: &str =
    "The Conn Server did not check the task's model. Update the Conn Server.";

/// The `modelSelection` that `conn_thread_launch` and `conn_thread_configure` take. `exact`
/// asks the Conn Server to check the instance and the model against what it lists, with or
/// without an effort. The reasoning effort goes on as the neutral `effort`: the Conn Server
/// maps it to the option its model advertises and refuses a model or effort it does not list.
/// Nothing here knows a driver's option IDs or models.
fn model_selection(model: &TaskTurnModel) -> serde_json::Value {
    let mut selection = task_model_body(model);
    selection["exact"] = json!(true);
    selection
}

fn task_model_body(model: &TaskTurnModel) -> serde_json::Value {
    let mut selection = json!({
        "instanceId": model.instance_id,
        "model": model.model
    });
    if let Some(effort) = &model.effort {
        selection["effort"] = json!(effort);
    }
    selection
}

/// Refuses a thread whose saved selection shows that the Conn Server did not check or apply the
/// task's selection. A Conn Server that takes `exact` and the neutral `effort` checks the
/// selection, turns the effort into the model's option and leaves neither key behind. An older
/// one stores the unknown keys and ignores them, so the thread would run on any model and on the
/// model's default effort without a word.
fn selection_applied(
    model: &TaskTurnModel,
    saved: Option<&serde_json::Value>,
) -> Result<(), String> {
    if model.effort.is_some() {
        let applied = saved.is_some_and(|saved| {
            saved.get("effort").is_none()
                && match saved.get("options") {
                    Some(serde_json::Value::Array(options)) => !options.is_empty(),
                    Some(serde_json::Value::Object(options)) => !options.is_empty(),
                    _ => false,
                }
        });
        if !applied {
            return Err(refuse(
                orbit_proto::rpc::TASK_EFFORT_REFUSED,
                EFFORT_NOT_APPLIED_TEXT,
            ));
        }
    }
    match saved {
        Some(saved) if saved.get("exact").is_none() => Ok(()),
        _ => Err(refuse(
            orbit_proto::rpc::TASK_MODEL_REFUSED,
            SELECTION_NOT_CHECKED_TEXT,
        )),
    }
}

async fn mcp_send(request: RequestBuilder) -> Result<Response, String> {
    let response = request
        .send()
        .await
        .map_err(|_| "conn.unavailable: Conn did not answer the prompt request")?;
    if !response.status().is_success() {
        return Err(format!(
            "conn.request_failed: Conn returned HTTP {}",
            response.status()
        ));
    }
    Ok(response)
}

async fn tool<T: DeserializeOwned>(
    mcp: &RequestBuilder,
    name: &'static str,
    arguments: impl Serialize,
) -> Result<T, String> {
    #[derive(serde::Deserialize)]
    struct Rpc {
        result: Option<Tool>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Tool {
        is_error: bool,
        // On refusal it has a different shape. Decode only after success.
        structured_content: Option<Box<serde_json::value::RawValue>>,
        // Read only on refusal, for a marked model or effort refusal or the failure's code.
        content: Option<Box<serde_json::value::RawValue>>,
    }

    let response = mcp_send(mcp.try_clone().ok_or(MCP_INVALID)?.json(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })))
    .await?;
    let sse = response
        .headers()
        .get("content-type")
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
    let body = orbit_http::read_bounded_bytes(response, MAX_MCP_REPLY)
        .await
        .map_err(|_| MCP_INVALID)?;
    let reply: Rpc = if sse {
        // Conn can precede the answer with a tools/list_changed notification.
        std::str::from_utf8(&body)
            .map_err(|_| MCP_INVALID)?
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|data| serde_json::from_str::<Rpc>(data).ok())
            .find(|reply| reply.result.is_some())
            .ok_or(MCP_INVALID)?
    } else {
        serde_json::from_slice(&body).map_err(|_| MCP_INVALID)?
    };
    // Only a refusal releases the frozen selection. A lost send reply must replay unchanged.
    let refused = |code: Option<String>| {
        if name.starts_with("orbit_review_") {
            review_unavailable()
        } else {
            let code = code.map(|code| format!(" ({code})")).unwrap_or_default();
            format!("conn.prompt_refused: Conn refused {name}{code}")
        }
    };
    let result = reply.result.ok_or_else(|| refused(None))?;
    if result.is_error {
        let failure = result.content.as_deref().and_then(mcp_failure);
        let marked = matches!(
            name,
            "conn_thread_launch"
                | "conn_thread_configure"
                | "conn_thread_send"
                | "orbit_review_launch"
                | "orbit_review_send"
        )
        .then(|| failure.as_ref().and_then(task_refusal))
        .flatten();
        return Err(marked.unwrap_or_else(|| refused(failure.as_ref().and_then(refusal_code))));
    }
    serde_json::from_str(result.structured_content.ok_or(MCP_INVALID)?.get())
        .map_err(|_| MCP_INVALID.into())
}

/// The longest `task_refusal.message` relayed, in UTF-8 bytes, counted before the code is added.
const MAX_TASK_REFUSAL: usize = 512;

/// An `OrchestratorMcpFailure`. Its `message` is free text and is left out, so nothing can forward it.
#[derive(serde::Deserialize)]
struct McpFailure {
    #[serde(rename = "_tag")]
    tag: String,
    code: Option<serde_json::Value>,
    task_refusal: Option<TaskRefusal>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskRefusal {
    code: String,
    message: String,
}

/// The failure in a refused tool result's `content`: exactly one text item holding an
/// `OrchestratorMcpFailure`. `None` for anything else, a malformed `task_refusal` too.
fn mcp_failure(content: &serde_json::value::RawValue) -> Option<McpFailure> {
    #[derive(serde::Deserialize)]
    struct Text<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        text: std::borrow::Cow<'a, str>,
    }

    let [item]: [Text; 1] = serde_json::from_str(content.get()).ok()?;
    if item.kind != "text" {
        return None;
    }
    serde_json::from_str(&item.text)
        .ok()
        .filter(|failure: &McpFailure| failure.tag == "OrchestratorMcpFailure")
}

/// The code of an unmarked failure, for the generic refusal: one plain ASCII word that no redaction
/// rule touches, exactly as Conn sent it. `invalid_request` is left out, because Conn answers it for
/// any refused request and it names no cause.
fn refusal_code(failure: &McpFailure) -> Option<String> {
    if failure.task_refusal.is_some() {
        return None;
    }
    let code = failure.code.as_ref()?.as_str()?;
    orbit_redact::plain_word(code).filter(|word| word == code && word != "invalid_request")
}

/// A launch's or first send's marked model or effort refusal as the coded task error
/// `tasks.model_refused: <text>` or `tasks.effort_refused: <text>`, with the Conn Server's text
/// unchanged. `None` for a failure without a known, safe `task_refusal`, which takes the generic
/// refusal.
fn task_refusal(failure: &McpFailure) -> Option<String> {
    let marker = failure.task_refusal.as_ref()?;
    let code = match marker.code.as_str() {
        "model_refused" => orbit_proto::rpc::TASK_MODEL_REFUSED,
        "effort_refused" => orbit_proto::rpc::TASK_EFFORT_REFUSED,
        "repair_scope_refused" => orbit_proto::rpc::REVIEW_UNAVAILABLE,
        _ => return None,
    };
    safe_refusal(&marker.message).then(|| {
        orbit_proto::ActionError::coded(code, &marker.message)
            .message()
            .to_owned()
    })
}

/// Whether `text` may be relayed as a refusal: one nonblank line of printable characters of at
/// most [`MAX_TASK_REFUSAL`] UTF-8 bytes. Nothing is trimmed, replaced or shortened to fit.
fn safe_refusal(text: &str) -> bool {
    text.len() <= MAX_TASK_REFUSAL
        && !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        body::Body,
        extract::State,
        http::{HeaderMap, StatusCode as Status},
        response::{IntoResponse as _, Response as Reply},
        routing::post,
    };
    use serde_json::Value;

    use super::*;

    /// Each tool call the Conn Server answered, as `(name, arguments)`.
    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// A Conn Server with no project rows. As Conn Server does for an MCP client outside a Conn thread, it refuses a launch
    /// without `projectId` (`target_required`); it refuses `conn_project_list` and launches a thread bound to a folder.
    async fn conn_server(
        State(calls): State<Calls>,
        headers: HeaderMap,
        Json(request): Json<Value>,
    ) -> Reply {
        assert_eq!(headers["authorization"], "Bearer turn-session");
        let name = match request["params"]["name"].as_str() {
            None if request["method"] == "initialize" => {
                return Reply::builder()
                    .header("mcp-session-id", "turn-mcp")
                    .body(Body::empty())
                    .unwrap();
            }
            None => return Status::ACCEPTED.into_response(),
            Some(name) => name.to_owned(),
        };
        let arguments = request["params"]["arguments"].clone();
        calls
            .lock()
            .unwrap()
            .push((name.clone(), arguments.clone()));
        let structured = match name.as_str() {
            "conn_thread_launch"
                if arguments["projectId"].is_string()
                    && arguments["workspaceStrategy"]["type"] == "existing_folder" =>
            {
                json!({
                "threadId": "task-thread",
                    "modelSelection": {"instanceId": "codex", "model": "gpt", "options": []}
                })
            }
            "orbit_review_launch" | "conn_thread_configure" => json!({
                "threadId":"mcp:review:one","modelSelection":{"instanceId":"codex","model":"gpt","options":[]}
            }),
            "orbit_review_ready" => {
                json!({"readOnly": arguments["threadId"]=="mcp:review:one","threadId":arguments["threadId"],"detail":"synthetic-secret"})
            }
            "orbit_review_send" if arguments["message"] == "lost reply" => json!({}),
            "orbit_review_send" => json!({"threadId":"mcp:review:one","runId":"run-review"}),
            "conn_thread_send" => {
                json!({"threadId": "task-thread", "runId": "run:task-thread:1", "status": "queued"})
            }
            _ => {
                let reply = json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                    "content": [{"type": "text", "text": "No project rows"}]}});
                return Json(reply).into_response();
            }
        };
        Json(json!({"jsonrpc": "2.0", "id": 1,
            "result": {"isError": false, "structuredContent": structured}}))
        .into_response()
    }

    #[tokio::test]
    async fn task_review_boundary_implementer_launch_on_bound_workspace() {
        let calls = Calls::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/mcp",
                post(conn_server).delete(|| async { Status::NO_CONTENT }),
            )
            .with_state(calls.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let session = Session::new(origin, Zeroizing::new("turn-session".into()));
        let request_id = uuid::Uuid::new_v4();

        let reply = session
            .turn(
                &orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(45))
                    .build()
                    .unwrap(),
                "/Users/Shared/srv/workspace",
                TaskTurn {
                    instance_id: 7,
                    request_id,
                    target: TaskTurnTarget::New {
                        title: "Task".into(),
                        model: TaskTurnModel {
                            instance_id: "codex".into(),
                            model: "gpt".into(),
                            effort: None,
                        },
                    },
                    prompt: "Do it".into(),
                    agent_home_files: Vec::new(),
                },
            )
            .await
            .unwrap();
        server.abort();

        assert_eq!(
            (reply.thread_id.as_str(), reply.run_id.as_str()),
            ("task-thread", "run:task-thread:1")
        );
        let calls = calls.lock().unwrap().clone();
        let names: Vec<&str> = calls.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["conn_thread_launch", "conn_thread_send"]);
        let launch = &calls[0].1;
        assert_eq!(
            launch["workspaceStrategy"],
            json!({"type": "existing_folder", "folderPath": "/Users/Shared/srv/workspace"})
        );
        assert_eq!(launch["runtimeMode"], "full-access");
        assert_eq!(launch["projectId"], "project:50f7c518676ca542");
        assert_eq!(launch["clientRequestId"], request_id.to_string());
    }

    #[tokio::test]
    async fn task_review_boundary_launch_reuse_configure_and_refusal() {
        use orbit_proto::instance_check::Commit;
        let calls = Calls::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let session = Session::new(
            format!("http://{}", listener.local_addr().unwrap()),
            Zeroizing::new("turn-session".into()),
        );
        let app = Router::new()
            .route(
                "/mcp",
                post(conn_server).delete(|| async { Status::NO_CONTENT }),
            )
            .with_state(calls.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(45))
            .build()
            .unwrap();
        let request_id = uuid::Uuid::new_v4();
        let delivery = uuid::Uuid::new_v4();
        let turn = |target| TaskTurn {
            instance_id: 7,
            request_id,
            target: TaskTurnTarget::Review {
                target: Box::new(target),
                commit: Commit::parse(&"1".repeat(40)).unwrap(),
                base: Commit::parse(&"2".repeat(40)),
                round: Commit::parse(&"3".repeat(40)),
                repair: Commit::parse(&"4".repeat(40)),
                target_branch: Some("main".into()),
                evidence: Some(orbit_proto::rpc::DeliveryEvidence {
                    delivery,
                    digest: "5".repeat(64),
                }),
                supersedes: Some("old".into()),
            },
            prompt: "Review".into(),
            agent_home_files: Vec::new(),
        };
        let model = || TaskTurnModel {
            instance_id: "codex".into(),
            model: "gpt".into(),
            effort: None,
        };
        let launch = || TaskTurnTarget::New {
            title: "Review".into(),
            model: model(),
        };
        let id = "mcp:review:one";
        for target in [
            launch(),
            launch(),
            TaskTurnTarget::Existing {
                thread_id: id.into(),
            },
            TaskTurnTarget::Configure {
                thread_id: id.into(),
                model: model(),
            },
        ] {
            assert_eq!(
                session
                    .turn(&http, "/work", turn(target))
                    .await
                    .unwrap()
                    .thread_id,
                id
            );
        }
        let mut lost = turn(TaskTurnTarget::Existing {
            thread_id: id.into(),
        });
        lost.prompt = "lost reply".into();
        assert_eq!(
            session.turn(&http, "/work", lost).await.unwrap_err(),
            MCP_INVALID
        );
        let err = session
            .turn(
                &http,
                "/work",
                turn(TaskTurnTarget::Existing {
                    thread_id: "mcp:review:unsupported".into(),
                }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("tasks.review_unavailable") && !err.contains("synthetic-secret"));
        server.abort();
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(name, _)| name == "orbit_review_send")
                .count(),
            5
        );
        for (i, (name, args)) in calls.iter().enumerate() {
            match name.as_str() {
                "orbit_review_send" => {
                    assert_eq!(calls[i - 1].0, "orbit_review_ready");
                    assert_eq!(args["commit"], "1".repeat(40));
                    assert_eq!(args["base"], "2".repeat(40));
                    assert_eq!(args["round"], "3".repeat(40));
                    assert_eq!(args["repair"], "4".repeat(40));
                    assert_eq!(args["targetBranch"], "main");
                    assert_eq!(
                        args["evidence"],
                        json!({"delivery": delivery, "digest": "5".repeat(64)})
                    );
                    assert_eq!(args["clientRequestId"], request_id.to_string());
                }
                "orbit_review_launch" => assert_eq!(args["runtimeMode"], "approval-required"),
                "orbit_review_ready" => assert_eq!(args["supersedes"], "old"),
                "conn_thread_configure" => {}
                _ => panic!("unexpected call {name}"),
            }
        }
        assert_eq!(calls.last().unwrap().0, "orbit_review_ready");
    }
}
