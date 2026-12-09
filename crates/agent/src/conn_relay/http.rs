use std::io;
use std::time::Duration;

use futures::{Stream, StreamExt as _, TryStreamExt as _};
use orbit_proto::conn::{LineDiff, Usage};
use orbit_proto::rpc::{TaskMetricsReply, TaskTurn, TaskTurnReply, TaskTurnTarget};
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
            .map_err(|_| EventError::Disconnected)?;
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

    pub(super) async fn metrics(
        &self,
        http: &Client,
        thread: &str,
        timeout: Duration,
    ) -> TaskMetricsReply {
        let (usage, line_diff) = tokio::join!(
            self.metric::<Usage>(http, thread, "usage", timeout),
            self.metric::<LineDiff>(http, thread, "line-diff", timeout),
        );
        TaskMetricsReply { usage, line_diff }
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
        let mut body = Vec::new();
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|_| invalid)?;
            // The final reply, including both metrics, must fit in one NATS message.
            if body.len() + chunk.len() > MAX_METRIC_BYTES {
                return Err(invalid.into());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| invalid.into())
    }
}

#[derive(Debug)]
pub(super) enum EventError {
    Auth,
    Disconnected,
    InvalidResponse(StatusCode),
}

impl std::fmt::Display for EventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth => f.write_str("Conn rejected the relay session"),
            Self::Disconnected => f.write_str("Conn event stream disconnected"),
            Self::InvalidResponse(status) => write!(f, "Conn event stream returned HTTP {status}"),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    thread_id: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Projects {
    projects: Vec<Project>,
    next_cursor: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    id: String,
    workspace_root: String,
}

const MCP_INVALID: &str = "conn.response_invalid: Conn returned an unreadable MCP answer";

async fn prompt(
    mcp: &RequestBuilder,
    workspace: &str,
    call: TaskTurn,
) -> Result<TaskTurnReply, String> {
    let thread_id = match call.target {
        TaskTurnTarget::Existing { thread_id } => thread_id,
        TaskTurnTarget::New { title, model } => {
            let project_id = workspace_project(mcp, workspace).await?;
            tool::<Thread>(
                mcp,
                "conn_thread_launch",
                json!({
                    "projectId": project_id,
                    "title": title,
                    "runtimeMode": "full-access",
                    "modelSelection": {
                        "instanceId": model.instance_id,
                        "model": model.model,
                        "options": model.options
                    },
                    "clientRequestId": call.request_id
                }),
            )
            .await?
            .thread_id
        }
    };
    if !super::file_id(&thread_id) {
        return Err(MCP_INVALID.into());
    }
    // Conn assigns its own run ID. Give the agent its thread ID so it can read the
    // run ID of this prompt, including on the first turn.
    let prompt = format!(
        "{}\n\nFor the receipt, read the runId of this prompt with conn_thread_read on thread {}. Pass that runId to ~/.orbit/orbit-receipt.",
        call.prompt, thread_id
    );
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Sent {
        thread_id: String,
        run_id: String,
    }

    let sent: Sent = tool(
        mcp,
        "conn_thread_send",
        json!({
            "threadId": thread_id,
            "message": prompt,
            "mode": "queue",
            "clientRequestId": call.request_id
        }),
    )
    .await?;
    if sent.thread_id != thread_id || sent.run_id.is_empty() {
        return Err(MCP_INVALID.into());
    }
    Ok(TaskTurnReply {
        thread_id,
        run_id: sent.run_id,
    })
}

async fn workspace_project(mcp: &RequestBuilder, workspace: &str) -> Result<String, String> {
    let mut cursor = 0;
    loop {
        let page: Projects = tool(
            mcp,
            "conn_project_list",
            json!({"limit": 100, "cursor": cursor}),
        )
        .await?;
        if let Some(project) = page
            .projects
            .into_iter()
            .find(|p| p.workspace_root == workspace)
        {
            return Ok(project.id);
        }
        cursor = page
            .next_cursor
            .filter(|&next| next > cursor)
            .ok_or("conn.project_missing: Conn has no task checkout project")?;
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
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| MCP_INVALID)?;
        if body.len() + chunk.len() > MAX_MCP_REPLY {
            return Err(MCP_INVALID.into());
        }
        body.extend_from_slice(&chunk);
    }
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
    let result = reply
        .result
        .filter(|r| !r.is_error)
        .ok_or_else(|| format!("conn.prompt_refused: Conn refused {name}"))?;
    serde_json::from_str(result.structured_content.ok_or(MCP_INVALID)?.get())
        .map_err(|_| MCP_INVALID.into())
}
