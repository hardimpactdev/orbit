//! `conn-server acp-mcp-bridge`: the stdio MCP server an ACP agent starts for the `conn`
//! tools, relaying each JSON-RPC line to this server's `/mcp` over HTTP, as the T3 server's
//! `runAcpMcpStdioBridge` (`apps/server/src/mcp/AcpMcpStdioBridge.ts`) does.
//!
//! - The endpoint comes from `T3_ACP_MCP_ENDPOINT`. The `Authorization` value comes from
//!   `CONN_ACP_MCP_AUTHORIZATION`, else `T3_ACP_MCP_AUTHORIZATION`; the credential is never on
//!   the command line. Conn's name wins because the agent's process sets it for its own thread,
//!   while an MCP entry that agy persisted for another thread can still carry T3's name.
//! - Lines are relayed verbatim. `initialize` and `notifications/initialized` go in order;
//!   other messages wait for a handshake in flight, then run side by side.
//! - Each reply body (JSON, or the `data:` lines of an SSE body) is written to stdout as it
//!   came, an array as one line per entry. The `mcp-session-id` and the negotiated
//!   `mcp-protocol-version` follow on later requests.
//! - A failed request answers its id with T3's error texts; a line that is not JSON gets
//!   `-32700 Parse error`.
//!
//! One thread; the process lives as long as the agent keeps its stdin open.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

/// One agent line may be this long (T3 has no cap; a line past it is answered as a parse
/// error).
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// A reply body may be this long.
const MAX_REPLY_BYTES: usize = 64 * 1024 * 1024;
/// HTTP response header advertising the local multiplexed UDS socket for automatic upgrade.
pub const MCP_UDS_HEADER: &str = "x-conn-mcp-uds";
/// Environment variable naming the local multiplexed UDS socket for `acp-mcp-bridge`.
pub const MCP_UDS_ENV: &str = "CONN_ACP_MCP_UDS";

/// Whether multiplexed UDS transport is enabled (`CONN_MCP_UDS=0` disables for A/B benchmarking).
pub fn uds_enabled() -> bool {
    std::env::var_os("CONN_MCP_UDS").is_none_or(|v| v != "0")
}

/// Deterministic local UDS path for a server's `state_dir`, respecting the 104-byte macOS
/// `sockaddr_un.sun_path` limit by falling back to a short hashed path in `temp_dir` when needed.
pub fn mcp_uds_socket_path(state_dir: &Path) -> PathBuf {
    let direct = state_dir.join("mcp-bridge.sock");
    if direct.as_os_str().len() <= 96 {
        return direct;
    }
    use sha2::{Digest, Sha256};
    let canonical = std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hex = conn_support::hex::hex(&digest);
    let short = hex.get(..16).unwrap_or(&hex);
    std::env::temp_dir().join(format!("conn-mcp-{short}.sock"))
}

/// Multiplexed request frame sent from `acp-mcp-bridge` to `conn-server` over UDS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UdsRequest {
    pub seq: u64,
    pub auth: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ver: Option<String>,
    pub body: String,
}

/// Multiplexed response frame sent from `conn-server` to `acp-mcp-bridge` over UDS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UdsResponse {
    pub seq: u64,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(default)]
    pub ct: String,
    pub body: String,
}

/// Writes one length-prefixed (`u32` big-endian) frame to a stream.
pub(crate) async fn write_uds_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), String> {
    let len =
        u32::try_from(payload.len()).map_err(|_| "UDS frame exceeds u32 length".to_owned())?;
    if payload.len() > MAX_REPLY_BYTES {
        return Err("UDS frame exceeds max reply size".to_owned());
    }
    writer
        .write_all(&len.to_be_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.write_all(payload).await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Reads one length-prefixed (`u32` big-endian) frame from a stream. Returns `Ok(None)` on clean EOF.
pub(crate) async fn read_uds_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, String> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_REPLY_BYTES {
        return Err(format!("UDS frame length {len} exceeds cap"));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(buf))
}

#[derive(Default)]
struct Session {
    session_id: Option<String>,
    protocol_version: Option<String>,
    uds_path: Option<String>,
}

#[cfg(unix)]
enum UdsPostError {
    /// Request was never handed to the UDS writer (connect failed, serialize failed, or writer
    /// closed before enqueue): safe to fall back to HTTP/1.1 without risking double execution.
    NotSent,
    /// Request was already enqueued on the UDS writer and the socket failed mid-flight: do not
    /// replay over HTTP/1.1 because the server may have already executed a non-idempotent tool.
    InFlightLost(String),
}

#[cfg(unix)]
type PendingReplies = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<HttpReply, String>>>>>;

#[cfg(unix)]
struct UdsConn {
    path: String,
    next_seq: AtomicU64,
    write_tx: mpsc::Sender<Vec<u8>>,
    pending: PendingReplies,
}

#[cfg(unix)]
impl UdsConn {
    async fn connect(path: String) -> Result<Arc<Self>, String> {
        let stream = tokio::net::UnixStream::connect(&path)
            .await
            .map_err(|e| e.to_string())?;
        let (mut read_half, mut write_half) = stream.into_split();
        let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(128);
        let pending: PendingReplies = Arc::new(Mutex::new(HashMap::new()));

        let write_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some(frame) = write_rx.recv().await {
                if write_uds_frame(&mut write_half, &frame).await.is_err() {
                    if let Ok(mut map) = write_pending.lock() {
                        for (_, tx) in map.drain() {
                            let _ = tx.send(Err("UDS write failed".to_owned()));
                        }
                    }
                    return;
                }
            }
        });

        let read_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            loop {
                match read_uds_frame(&mut read_half).await {
                    Ok(Some(bytes)) => {
                        let Ok(resp) = serde_json::from_slice::<UdsResponse>(&bytes) else {
                            continue;
                        };
                        let waiter = read_pending
                            .lock()
                            .ok()
                            .and_then(|mut map| map.remove(&resp.seq));
                        if let Some(tx) = waiter {
                            let _ = tx.send(Ok(HttpReply {
                                status: resp.status,
                                session_id: resp.sid,
                                content_type: resp.ct.to_ascii_lowercase(),
                                uds_path: None,
                                body: resp.body.into_bytes(),
                            }));
                        }
                    }
                    Ok(None) | Err(_) => {
                        if let Ok(mut map) = read_pending.lock() {
                            for (_, tx) in map.drain() {
                                let _ = tx.send(Err("UDS connection closed".to_owned()));
                            }
                        }
                        return;
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            path,
            next_seq: AtomicU64::new(1),
            write_tx,
            pending,
        }))
    }

    async fn send(
        &self,
        auth: &str,
        sid: Option<String>,
        ver: Option<String>,
        body: &str,
    ) -> Result<HttpReply, UdsPostError> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let req = UdsRequest {
            seq,
            auth: auth.to_owned(),
            sid,
            ver,
            body: body.to_owned(),
        };
        let payload = serde_json::to_vec(&req).map_err(|_| UdsPostError::NotSent)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().map_err(|_| UdsPostError::NotSent)?;
            map.insert(seq, tx);
        }
        if self.write_tx.send(payload).await.is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&seq);
            }
            return Err(UdsPostError::NotSent);
        }
        rx.await
            .map_err(|_| UdsPostError::InFlightLost("UDS response channel dropped".to_owned()))?
            .map_err(UdsPostError::InFlightLost)
    }
}

struct Bridge {
    endpoint: Endpoint,
    authorization: String,
    session: Mutex<Session>,
    #[cfg(unix)]
    uds: tokio::sync::Mutex<Option<Arc<UdsConn>>>,
    out: mpsc::Sender<String>,
}

/// `http://host:port/path`: the server's own `/mcp` is plain HTTP on a local address.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    authority: String,
    path: String,
}

impl Endpoint {
    fn parse(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("unsupported MCP endpoint {url}"))?;
        let (authority, path) = match rest.find('/') {
            Some(at) => (rest.get(..at).unwrap_or(""), rest.get(at..).unwrap_or("/")),
            None => (rest, "/"),
        };
        if authority.is_empty() {
            return Err(format!("unsupported MCP endpoint {url}"));
        }
        Ok(Self {
            authority: authority.to_owned(),
            path: path.to_owned(),
        })
    }
}

/// An HTTP reply: status, `mcp-session-id`, content-type, optional UDS upgrade hint, body.
struct HttpReply {
    status: u16,
    session_id: Option<String>,
    content_type: String,
    uds_path: Option<String>,
    body: Vec<u8>,
}

fn protocol_version_of(entry: &Value) -> Option<String> {
    entry["result"]["protocolVersion"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Decodes a chunked body.
fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = body.windows(2).position(|w| w == b"\r\n") else {
            return out;
        };
        let size_text = String::from_utf8_lossy(body.get(..line_end).unwrap_or(&[])).to_string();
        let size_hex = size_text.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            return out;
        };
        if size == 0 {
            return out;
        }
        let start = line_end + 2;
        let Some(chunk) = body.get(start..start + size) else {
            out.extend_from_slice(body.get(start..).unwrap_or(&[]));
            return out;
        };
        out.extend_from_slice(chunk);
        body = body.get(start + size + 2..).unwrap_or(&[]);
    }
}

impl Bridge {
    #[cfg(unix)]
    async fn post_uds(
        &self,
        uds_path: &str,
        session_id: Option<String>,
        protocol_version: Option<String>,
        line: &str,
    ) -> Result<HttpReply, UdsPostError> {
        let conn = {
            let mut guard = self.uds.lock().await;
            if let Some(existing) = guard
                .as_ref()
                .filter(|c| c.path == uds_path && !c.write_tx.is_closed())
            {
                Arc::clone(existing)
            } else {
                let fresh = UdsConn::connect(uds_path.to_owned())
                    .await
                    .map_err(|_| UdsPostError::NotSent)?;
                *guard = Some(Arc::clone(&fresh));
                fresh
            }
        };
        match conn
            .send(&self.authorization, session_id, protocol_version, line)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(err) => {
                // Drop broken connection so next call reconnects or falls back cleanly.
                let mut guard = self.uds.lock().await;
                if guard.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
                    *guard = None;
                }
                Err(err)
            }
        }
    }

    /// POSTs one JSON-RPC line: uses the persistent multiplexed UDS when available, otherwise
    /// falls back transparently to HTTP/1.1 (`fetch` with T3's headers).
    async fn post(&self, line: &str) -> Result<HttpReply, String> {
        let (session_id, protocol_version, uds_path) = {
            let session = self.session.lock().map_err(|_| "poisoned")?;
            (
                session.session_id.clone(),
                session.protocol_version.clone(),
                session.uds_path.clone(),
            )
        };
        #[cfg(unix)]
        if uds_enabled()
            && let Some(path) = uds_path.as_deref()
        {
            match self
                .post_uds(path, session_id.clone(), protocol_version.clone(), line)
                .await
            {
                Ok(reply) => return Ok(reply),
                Err(UdsPostError::NotSent) => {
                    // Request was never queued on the UDS writer: safe to fall back to HTTP.
                    if let Ok(mut session) = self.session.lock()
                        && session.uds_path.as_deref() == Some(path)
                    {
                        session.uds_path = None;
                    }
                }
                Err(UdsPostError::InFlightLost(err)) => {
                    // Request was already sent over UDS: clear the broken path for future calls,
                    // but do NOT replay over HTTP to avoid double-executing non-idempotent tools.
                    if let Ok(mut session) = self.session.lock()
                        && session.uds_path.as_deref() == Some(path)
                    {
                        session.uds_path = None;
                    }
                    return Err(err);
                }
            }
        }
        #[cfg(not(unix))]
        let _ = uds_path;
        self.post_http(session_id, protocol_version, line).await
    }

    /// HTTP/1.1 fallback transport (`fetch` with T3's headers).
    async fn post_http(
        &self,
        session_id: Option<String>,
        protocol_version: Option<String>,
        line: &str,
    ) -> Result<HttpReply, String> {
        let mut request = format!(
            "POST {} HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\nauthorization: {}\r\n",
            self.endpoint.path, self.endpoint.authority, self.authorization
        );
        if let Some(id) = session_id {
            request.push_str(&format!("mcp-session-id: {id}\r\n"));
        }
        if let Some(version) = protocol_version {
            request.push_str(&format!("mcp-protocol-version: {version}\r\n"));
        }
        request.push_str(&format!(
            "content-length: {}\r\nconnection: close\r\n\r\n",
            line.len()
        ));
        let mut stream = tokio::net::TcpStream::connect(&self.endpoint.authority)
            .await
            .map_err(|e| e.to_string())?;
        let _ = stream.set_nodelay(true);
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stream
            .write_all(line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        (&mut stream)
            .take(MAX_REPLY_BYTES as u64)
            .read_to_end(&mut raw)
            .await
            .map_err(|e| e.to_string())?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("malformed HTTP reply")?;
        let head = String::from_utf8_lossy(raw.get(..split).unwrap_or(&[])).to_string();
        let body = raw.get(split + 4..).unwrap_or(&[]);
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or("malformed HTTP status line")?;
        let mut reply = HttpReply {
            status,
            session_id: None,
            content_type: String::new(),
            uds_path: None,
            body: body.to_vec(),
        };
        let mut chunked = false;
        for header in lines {
            let Some((name, value)) = header.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "mcp-session-id" => reply.session_id = Some(value.to_owned()),
                "content-type" => reply.content_type = value.to_ascii_lowercase(),
                "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
                MCP_UDS_HEADER if !value.is_empty() => reply.uds_path = Some(value.to_owned()),
                _ => {}
            }
        }
        if chunked {
            reply.body = dechunk(body);
        }
        Ok(reply)
    }

    /// The JSON payloads of a reply body (`responsePayloads`): one JSON body, or SSE events.
    fn payloads(reply: &HttpReply) -> Vec<Value> {
        let text = String::from_utf8_lossy(&reply.body);
        if reply.content_type.starts_with("text/event-stream") {
            return text
                .split("\n\n")
                .filter_map(|event| {
                    let data: Vec<&str> = event
                        .lines()
                        .filter_map(|l| l.strip_prefix("data:"))
                        .map(|d| d.strip_prefix(' ').unwrap_or(d))
                        .collect();
                    (!data.is_empty()).then(|| data.join("\n"))
                })
                .filter_map(|data| serde_json::from_str(&data).ok())
                .collect();
        }
        if text.trim().is_empty() {
            return Vec::new();
        }
        serde_json::from_str(&text).into_iter().collect()
    }

    async fn write(&self, message: &Value) {
        let _ = self.out.send(message.to_string()).await;
    }

    async fn error(&self, id: Value, message: String, code: i64) {
        self.write(
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        )
        .await;
    }

    /// `forward`: one message to the endpoint, its replies to stdout.
    async fn forward(&self, line: String, id: Option<Value>) {
        match self.post(&line).await {
            Ok(reply) => {
                if (reply.session_id.is_some() || reply.uds_path.is_some())
                    && let Ok(mut session) = self.session.lock()
                {
                    if let Some(session_id) = &reply.session_id {
                        session.session_id = Some(session_id.clone());
                    }
                    if let Some(uds_path) = &reply.uds_path
                        && session.uds_path.is_none()
                    {
                        session.uds_path = Some(uds_path.clone());
                    }
                }
                if !(200..300).contains(&reply.status) {
                    if let Some(id) = id {
                        self.error(
                            id,
                            format!("Conn MCP endpoint responded with HTTP {}.", reply.status),
                            -32603,
                        )
                        .await;
                    }
                    return;
                }
                for payload in Self::payloads(&reply) {
                    let entries = match payload {
                        Value::Array(entries) => entries,
                        other => vec![other],
                    };
                    for entry in entries {
                        if let Some(version) = protocol_version_of(&entry)
                            && let Ok(mut session) = self.session.lock()
                        {
                            session.protocol_version = Some(version);
                        }
                        self.write(&entry).await;
                    }
                }
            }
            Err(error) => {
                if let Some(id) = id {
                    self.error(
                        id,
                        format!("Conn MCP bridge request failed: {error}"),
                        -32603,
                    )
                    .await;
                }
            }
        }
    }
}

/// Runs the bridge on stdin and stdout until stdin ends and every request is answered.
pub async fn run(endpoint: &str, authorization: String) -> Result<(), String> {
    let uds_path = std::env::var_os(MCP_UDS_ENV)
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty());
    run_with_uds(endpoint, authorization, uds_path).await
}

/// Runs the bridge with an optional local multiplexed UDS socket path (falling back to HTTP).
pub async fn run_with_uds(
    endpoint: &str,
    authorization: String,
    uds_path: Option<String>,
) -> Result<(), String> {
    let (out_tx, mut out_rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout
                .write_all(format!("{line}\n").as_bytes())
                .await
                .is_err()
                || stdout.flush().await.is_err()
            {
                return;
            }
        }
    });
    let bridge = Arc::new(Bridge {
        endpoint: Endpoint::parse(endpoint)?,
        authorization,
        session: Mutex::new(Session {
            uds_path,
            ..Session::default()
        }),
        #[cfg(unix)]
        uds: tokio::sync::Mutex::new(None),
        out: out_tx,
    });
    // Handshake messages run one after another; others wait while one is in flight.
    let (handshake_tx, mut handshake_rx) = mpsc::channel::<(String, Option<Value>)>(8);
    let (pending_tx, pending_rx) = watch::channel(0usize);
    let pending_tx = Arc::new(pending_tx);
    {
        let bridge = bridge.clone();
        let pending_tx = pending_tx.clone();
        tokio::spawn(async move {
            while let Some((line, id)) = handshake_rx.recv().await {
                bridge.forward(line, id).await;
                pending_tx.send_modify(|n| *n = n.saturating_sub(1));
            }
        });
    }
    let mut tasks = tokio::task::JoinSet::new();
    let mut input = BufReader::new(tokio::io::stdin());
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = (&mut input)
            .take(MAX_LINE_BYTES as u64)
            .read_until(b'\n', &mut buffer)
            .await
            .map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buffer)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if line.trim().is_empty() {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<Value>(&line) else {
            bridge
                .error(Value::Null, "Parse error".into(), -32700)
                .await;
            continue;
        };
        if !envelope.is_object() {
            continue;
        }
        let id = envelope.get("id").cloned();
        let is_response =
            id.is_some() && (envelope.get("result").is_some() || envelope.get("error").is_some());
        let method = envelope["method"].as_str().unwrap_or("");
        if !is_response && (method == "initialize" || method == "notifications/initialized") {
            pending_tx.send_modify(|n| *n += 1);
            if handshake_tx.send((line, id)).await.is_err() {
                break;
            }
            continue;
        }
        let bridge = bridge.clone();
        let mut pending = pending_rx.clone();
        let wait = !is_response;
        tasks.spawn(async move {
            if wait {
                let _ = pending.wait_for(|n| *n == 0).await;
            }
            bridge.forward(line, id).await;
        });
        // Finished tasks go, so the set holds only requests in flight.
        while tasks.try_join_next().is_some() {}
    }
    drop(handshake_tx);
    let _ = pending_rx.clone().wait_for(|n| *n == 0).await;
    while tasks.join_next().await.is_some() {}
    drop(bridge);
    let _ = writer.await;
    Ok(())
}

/// Both ACP commands use the owning process's credential before any persisted T3 entry.
pub(crate) fn authorization_from_env() -> Option<String> {
    authorization(
        std::env::var_os("CONN_ACP_MCP_AUTHORIZATION"),
        std::env::var_os("T3_ACP_MCP_AUTHORIZATION"),
    )
}

fn authorization(conn: Option<OsString>, t3: Option<OsString>) -> Option<String> {
    for value in [conn, t3].into_iter().flatten() {
        let value = value.into_string().ok()?;
        if value.trim().is_empty() {
            continue;
        }
        // Validate the first nonblank value as an RFC 6750 bearer before either
        // transport opens. A malformed credential must never select another thread.
        let (scheme, token) = value.split_once(' ')?;
        let token = token.trim_start_matches(' ').trim_end_matches('=');
        if !scheme.eq_ignore_ascii_case("bearer")
            || token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
        {
            return None;
        }
        return Some(value);
    }
    None
}

/// The `acp-mcp-bridge` command: the environment variables, then [`run`] on one thread.
pub fn main() -> i32 {
    let (Ok(endpoint), Some(authorization)) = (
        std::env::var("T3_ACP_MCP_ENDPOINT"),
        authorization_from_env(),
    ) else {
        eprintln!(
            "acp-mcp-bridge requires T3_ACP_MCP_ENDPOINT and CONN_ACP_MCP_AUTHORIZATION or T3_ACP_MCP_AUTHORIZATION."
        );
        return 2;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("acp-mcp-bridge: {error}");
            return 1;
        }
    };
    match runtime.block_on(run(&endpoint, authorization)) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("acp-mcp-bridge: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_conns_credential_over_t3s() {
        let conn = format!("Bearer {}", conn_support::uuid_v4());
        let t3 = format!("Bearer {}", conn_support::uuid_v4());
        let selected = authorization(Some(conn.clone().into()), Some(t3.clone().into()));
        assert!(selected == Some(conn));
        for unset in [None, Some("".into()), Some(" \t".into())] {
            assert!(authorization(unset, Some(t3.clone().into())).as_ref() == Some(&t3));
        }
        assert!(authorization(None, None).is_none());
    }

    #[test]
    fn reads_the_endpoint_and_chunked_bodies() {
        assert_eq!(
            Endpoint::parse("http://127.0.0.1:3773/mcp").unwrap(),
            Endpoint {
                authority: "127.0.0.1:3773".into(),
                path: "/mcp".into()
            }
        );
        assert!(Endpoint::parse("https://x/mcp").is_err());
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), b"abcde");
        let sse = HttpReply {
            status: 200,
            session_id: None,
            content_type: "text/event-stream".into(),
            uds_path: None,
            body: b"event: message\ndata: {\"id\":1}\n\ndata: [1,2]\n\n".to_vec(),
        };
        assert_eq!(
            Bridge::payloads(&sse),
            vec![json!({"id": 1}), json!([1, 2])]
        );
    }
}
