//! Conn guest sessions, shared by the Linux and macOS agents.
//!
//! A task Instance runs its own Conn Server. The host agent reaches it only through a published address and the
//! server's own CLI, which the platform runs inside the guest ([`Guest`]). The rules for the sessions the agent issues
//! live here once: their subjects, scopes and lifetimes, how an answer is read, and how a token is sealed. No token
//! enters a command line, a log or an error.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{Read, Write as _};
use std::net::{SocketAddrV4, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use orbit_proto::conn::ReceiptFile;
use orbit_proto::conn_server::InstanceConnServer;
use orbit_proto::instance::AgentHomeFile;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::conn_relay::{Access, AnnotationSessions, Instances, Session};

pub mod host;
pub mod orbit_instance;
pub mod register;

/// Runs the server's CLI in the guest with the given arguments and answers its standard output.
pub type Cli<'a> = &'a dyn Fn(&[&str]) -> Result<Zeroizing<String>, String>;

/// Every CLI call in a guest order receives the same absolute deadline.
pub type SessionCli<'a> = &'a dyn Fn(&[&str], Instant) -> Result<Zeroizing<String>, String>;

/// One budget per guest order. The Hub allows 60 s, including a possible 30 s
/// JetStream redelivery. Leave 5 s for dispatch, process cleanup and the reply.
#[must_use]
pub fn session_deadline() -> Instant {
    Instant::now() + Duration::from_secs(25)
}

/// The server's port inside the guest.
pub const PORT: u16 = 3773;
/// The server's environment document, which names its environment id.
pub const ENVIRONMENT_PATH: &str = "/.well-known/conn/environment";
/// Where a server from before [`ENVIRONMENT_PATH`], such as 0.7.5, serves the same document.
const FORMER_ENVIRONMENT_PATH: &str = "/.well-known/t3/environment";
/// The default answer limit. Full orchestration snapshots include thread history.
pub const MAX_ANSWER: u64 = 1024 * 1024;
/// The limit of one answer about the server's threads.
const MAX_ACTIVITY_ANSWER: u64 = 32 * MAX_ANSWER;
/// An answer is larger than its limit.
const TOO_LARGE: &str = "conn.answer_too_large";
/// The header the server's orchestration routes require, under its current and its former name. A server reads only the
/// name it knows, and answers 400 without it.
const ORCHESTRATION_PROTOCOL: [(&str, &str); 2] = [
    ("X-Conn-Orchestration-Protocol", "2"),
    ("X-T3-Orchestration-Protocol", "2"),
];

/// What the server's environment document names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    /// The server's environment id.
    pub id: String,
    /// The server's version, when the document names one.
    pub version: Option<String>,
    /// The server's display label, when the document names one.
    pub label: Option<String>,
}

/// Reads the server's environment document at `at`, once.
///
/// # Errors
/// `conn.unready` when the server cannot be reached, answers another status, or names no environment.
pub fn environment(at: SocketAddrV4) -> Result<Environment, String> {
    let (status, body) =
        http(at, "GET", ENVIRONMENT_PATH, None, None).map_err(|e| format!("conn.unready: {e}"))?;
    parse_environment(status, &body)
}

/// Whether a Conn Server answers at `at`. Every release serves `/health`, so this also holds for one that runs until it
/// is replaced and does not serve [`ENVIRONMENT_PATH`] yet.
///
/// # Errors
/// `conn.unready` when it does not answer or is no Conn Server.
pub fn answers(at: SocketAddrV4) -> Result<(), String> {
    let (status, body) = http(at, "GET", "/health", None, None)
        .map_err(|_| "conn.unready: health request failed")?;
    let conn_server = status == 200
        && serde_json::from_str::<Value>(&body)
            .is_ok_and(|v| v["status"] == "ok" && v["server"] == "conn-server");
    conn_server
        .then_some(())
        .ok_or_else(|| format!("conn.unready: the server answered {status}"))
}

const CONFIG_PATH: &str = "/api/orbit/config";

/// Identify the running server with a session issued from its state folder. Only a missing config
/// route permits reading the public document, and only after the server accepts the session. A server
/// that does not know the document's path either is asked at the former one.
///
/// # Errors
/// Fixed reasons and HTTP statuses only, safe to log during adoption.
pub fn session_environment(at: SocketAddrV4, bearer: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let get = |path: &'static str, token: Option<&str>| {
        http_until(at, "GET", path, token, &[], None, Some(deadline))
            .map_err(|_| format!("conn.unready: request failed for {path}"))
    };
    let (status, body) = get(CONFIG_PATH, Some(bearer))?;
    if status == 404 {
        // Older servers answer 200 even for an unknown or expired bearer.
        const SESSION: &str = "/api/auth/session";
        let (status, body) = get(SESSION, Some(bearer))?;
        if route_json(SESSION, status, &body)?["authenticated"] != true {
            return Err("conn.unready: session not authenticated".into());
        }
        let (mut status, mut body) = get(ENVIRONMENT_PATH, None)?;
        if status == 404 {
            (status, body) = get(FORMER_ENVIRONMENT_PATH, None)?;
        }
        return parse_environment(status, &body)
            .map(|environment| environment.id)
            .map_err(|_| format!("conn.unready: invalid environment response ({status})"));
    }
    let config = route_json(CONFIG_PATH, status, &body)?;
    config["environment"]["environmentId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "conn.unready: the server names no environment".into())
}

/// Provider operations require the actual config and refresh routes.
fn orbit_route(
    at: SocketAddrV4,
    method: &str,
    path: &'static str,
    bearer: &str,
) -> Result<Value, String> {
    let (status, body) =
        http(at, method, path, Some(bearer), None).map_err(|e| format!("conn.unready: {e}"))?;
    route_json(path, status, &body)
}

/// An error names a refusal's status, never its body.
fn refusal(path: &'static str, status: u16) -> String {
    format!("conn.unready: the server answered {status} to {path}")
}

/// Whether a provider refresh failed with `error` because the server has no config route. Only a newer server has it.
#[must_use]
pub fn lacks_config_route(error: &str) -> bool {
    error == refusal(CONFIG_PATH, 404)
}

fn route_json(path: &'static str, status: u16, body: &str) -> Result<Value, String> {
    if status != 200 {
        return Err(refusal(path, status));
    }
    serde_json::from_str(body)
        .map_err(|_| format!("conn.unready: the server answered no JSON to {path}"))
}

/// The environment an answer of [`ENVIRONMENT_PATH`] names.
///
/// # Errors
/// `conn.unready` for a status other than 200, a body that is not JSON, or no environment id.
pub fn parse_environment(status: u16, body: &str) -> Result<Environment, String> {
    if status != 200 {
        return Err(format!("conn.unready: the server answered {status}"));
    }
    let doc: Value = serde_json::from_str(body).map_err(|e| format!("conn.unready: {e}"))?;
    let short = |value: &Value| {
        value
            .as_str()
            .filter(|t| !t.is_empty() && t.len() <= 128 && !t.chars().any(char::is_control))
            .map(str::to_owned)
    };
    let id = short(&doc["environmentId"])
        .ok_or_else(|| "conn.unready: the server named no environment".to_owned())?;
    Ok(Environment {
        id,
        version: short(&doc["serverVersion"]).or_else(|| short(&doc["version"])),
        label: short(&doc["label"]),
    })
}

/// One HTTP/1.0 request to the server at `at`; answers the status and the body. A bearer goes only into the request's
/// header.
///
/// # Errors
/// The server could not be reached or its answer could not be read.
pub fn http(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    http_with_headers(at, method, path, bearer, &[], body)
}

/// One HTTP/1.0 request to the server at `at` with optional extra headers.
///
/// # Errors
/// The server could not be reached or its answer could not be read.
pub fn http_with_headers(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<(u16, String), String> {
    http_until(at, method, path, bearer, extra_headers, body, None)
}

// A socket timeout applies to one system call. Recompute it for each fragment so a
// slow peer cannot renew the order's budget during write_all or read_to_end.
struct HttpStream {
    stream: TcpStream,
    deadline: Option<Instant>,
    /// How long one read may wait for the peer.
    read_secs: u64,
}

fn remaining(deadline: Option<Instant>, secs: u64) -> std::io::Result<Duration> {
    let limit = Duration::from_secs(secs);
    let left = deadline.map_or(limit, |end| {
        end.saturating_duration_since(Instant::now()).min(limit)
    });
    if left.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(left)
}

impl Read for HttpStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream
            .set_read_timeout(Some(remaining(self.deadline, self.read_secs)?))?;
        self.stream.read(buf)
    }
}

impl std::io::Write for HttpStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream
            .set_write_timeout(Some(remaining(self.deadline, 15)?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// The largest answer of `path`, and how many seconds one read of it may wait. A provider refresh answers only when
/// its probes end, and a snapshot of many threads takes the server a while.
fn limits(path: &str) -> (u64, u64) {
    match path.split('?').next().unwrap_or(path) {
        "/api/orchestration/shell" => (MAX_ACTIVITY_ANSWER, 45),
        path if path.starts_with("/api/orchestration/threads/") => (MAX_ACTIVITY_ANSWER, 45),
        CONFIG_PATH | "/api/orbit/providers/refresh" => (MAX_ANSWER, 45),
        _ => (MAX_ANSWER, 15),
    }
}

/// `text` as one path segment: everything but unreserved characters (RFC 3986) percent-encoded.
fn path_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn http_until(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
    deadline: Option<Instant>,
) -> Result<(u16, String), String> {
    let (limit, read_secs) = limits(path);
    let timeout = remaining(deadline, 5).map_err(|_| "timed out")?;
    let stream = TcpStream::connect_timeout(&at.into(), timeout)
        .map_err(|e| format!("connect {at}: {e}"))?;
    let mut stream = HttpStream {
        stream,
        deadline,
        read_secs,
    };
    let mut request = Zeroizing::new(format!(
        "{method} {path} HTTP/1.0\r\nHost: {at}\r\nAccept: application/json\r\n"
    ));
    if let Some(token) = bearer {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    let body = body.unwrap_or("");
    if !body.is_empty() || method == "POST" {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("send to {at}: {e}"))?;
    let mut raw = Vec::new();
    stream
        .take(limit + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read from {at}: {e}"))?;
    if raw.len() as u64 > limit {
        return Err(TOO_LARGE.into());
    }
    parse_answer(&raw)
}

/// The status and body of a raw HTTP answer; a chunked body is joined.
///
/// # Errors
/// The answer has no header end, no status, or a malformed chunk.
pub fn parse_answer(raw: &[u8]) -> Result<(u16, String), String> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("the server's answer has no header end")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("the server's answer has no status")?;
    let chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    if !chunked {
        return Ok((status, body.to_owned()));
    }
    let mut out = String::new();
    let mut rest = body;
    loop {
        let (size, after) = rest.split_once("\r\n").ok_or("a chunk has no size line")?;
        let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "a chunk size is not hex")?;
        if size == 0 {
            return Ok((status, out));
        }
        let chunk = after
            .get(..size)
            .ok_or("a chunk is shorter than its size")?;
        out.push_str(chunk);
        rest = after.get(size..).unwrap_or("").trim_start_matches("\r\n");
    }
}

/// A short text the server's CLI takes as one value: no control character and no leading `-`.
#[must_use]
pub fn text(t: &str) -> bool {
    (1..=200).contains(&t.len()) && !t.starts_with('-') && !t.chars().any(char::is_control)
}

/// A session id the server gives: a UUID.
#[must_use]
pub fn session_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

/// A session subject the Hub gives: lowercase letters, digits and inner hyphens.
#[must_use]
pub fn subject(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// A session the server issued: its id and token.
pub struct Issued {
    pub id: String,
    pub token: Zeroizing<String>,
}

/// Issues a session with the given CLI arguments.
///
/// # Errors
/// `conn.session_failed` when the CLI fails or answers no session.
pub fn issue(cli: Cli<'_>, args: &[&str]) -> Result<Issued, String> {
    let mut argv = vec!["auth", "session", "issue"];
    argv.extend_from_slice(args);
    argv.push("--json");
    let answer = cli(&argv)?;
    let doc: Value =
        serde_json::from_str(&answer).map_err(|_| "conn.session_failed: issue: invalid JSON")?;
    let sid = doc["sessionId"].as_str().filter(|i| session_id(i));
    let token = doc["token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() <= 4096 && !t.chars().any(char::is_control));
    match (sid, token) {
        (Some(sid), Some(token)) => Ok(Issued {
            id: sid.to_owned(),
            token: Zeroizing::new(token.to_owned()),
        }),
        _ => Err("conn.session_failed: issue: the server answered no session".into()),
    }
}

/// Revokes, by the CLI, a session an earlier run issued under `subject` and never handed out.
///
/// # Errors
/// The CLI failed or listed a session without an id.
pub fn drop_subject(cli: Cli<'_>, subject: &str) -> Result<(), String> {
    let list = cli(&["auth", "session", "list", "--json"])?;
    let sessions: Vec<Value> = serde_json::from_str(&list)
        .map_err(|_| "conn.session_failed: list: invalid session list")?;
    for s in sessions
        .iter()
        .filter(|s| s["subject"].as_str() == Some(subject))
    {
        let sid = s["sessionId"]
            .as_str()
            .filter(|i| session_id(i))
            .ok_or("conn.session_failed: list: a session has no id")?;
        cli(&["auth", "session", "revoke", sid])?;
    }
    Ok(())
}

/// The CLI arguments of the relay's own session: read-only to observe, plus operate to send a prompt.
#[must_use]
pub fn relay_args(access: Access) -> Vec<&'static str> {
    let (subject, ttl) = match access {
        Access::Observe => ("orbit-agent-conn-observe", "1h"),
        Access::Prompt => ("orbit-agent-conn-prompt", "2m"),
    };
    let mut args = vec![
        "--subject",
        subject,
        "--label",
        "Orbit agent",
        "--ttl",
        ttl,
        "--scope",
        "orchestration:read",
    ];
    if matches!(access, Access::Prompt) {
        args.extend(["--scope", "orchestration:operate"]);
    }
    args
}

/// Issues a short-lived session for the relay, with scopes for this one purpose, on the server at `origin`.
///
/// # Errors
/// The session could not be issued.
pub fn relay_session(cli: Cli<'_>, origin: String, access: Access) -> Result<Session, String> {
    let Issued { token, .. } = issue(cli, &relay_args(access))?;
    Ok(Session::new(origin, token))
}

/// OrchestrationV2 shell snapshot endpoint used to check whether any thread has an active turn.
pub const ORCHESTRATION_SHELL_PATH: &str =
    "/api/orchestration/shell?omitIdleSubagents=1&omitOlderSettled=1";

/// Whether a running Conn Server currently has any active/in-flight turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnActivity {
    /// Confirmed zero active turns; safe to restart.
    Idle,
    /// One or more threads have an active or pending turn; restart must be deferred.
    Active(usize),
}

/// Probes a running Conn Server at `at` over `GET /api/orchestration/shell` (with
/// `X-Conn-Orchestration-Protocol: 2` and a short-lived `orchestration:read` bearer token) to
/// determine whether any turn is active. Callers MUST treat any `Err` as fail-closed (defer
/// restart).
///
/// # Errors
/// Returns an error if the server cannot be reached, returns non-200, or returns an unexpected
/// payload shape; the bearer token is never included.
pub fn active_turns(at: SocketAddrV4, bearer: &str) -> Result<TurnActivity, String> {
    let (status, body) = http_with_headers(
        at,
        "GET",
        ORCHESTRATION_SHELL_PATH,
        Some(bearer),
        &ORCHESTRATION_PROTOCOL,
        None,
    )
    .map_err(|e| format!("conn.turn_probe: {e}"))?;
    parse_shell_turn_activity(status, &body)
}

/// Parses a `GET /api/orchestration/shell` response and counts threads with an active turn.
/// Fails closed (returns `Err`) on non-200 status, malformed JSON, missing `threads` array, or
/// missing/non-string thread status. Any thread status outside the known idle/terminal set or any
/// non-null active-run indicator counts as active.
///
/// # Errors
/// Returns an error when the response cannot be safely confirmed idle.
pub fn parse_shell_turn_activity(status: u16, body: &str) -> Result<TurnActivity, String> {
    if status != 200 {
        return Err(format!("conn.turn_probe: the server answered {status}"));
    }
    let doc: Value =
        serde_json::from_str(body).map_err(|e| format!("conn.turn_probe: invalid JSON: {e}"))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| "conn.turn_probe: response is not a JSON object".to_owned())?;
    let threads = obj
        .get("threads")
        .and_then(Value::as_array)
        .ok_or_else(|| "conn.turn_probe: response missing threads array".to_owned())?;
    let archived = match obj.get("archivedThreads") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => {
            return Err("conn.turn_probe: archivedThreads is not an array".to_owned());
        }
    };
    let mut active = 0usize;
    for thread in threads.iter().chain(archived.iter()) {
        if thread_is_active(thread)? {
            active += 1;
        }
    }
    Ok(if active == 0 {
        TurnActivity::Idle
    } else {
        TurnActivity::Active(active)
    })
}

fn thread_is_active(thread: &Value) -> Result<bool, String> {
    Ok(
        has_open_turn(thread)?
            || !background_tasks(thread)?.is_empty()
            || waits_for_thread(thread)?,
    )
}

/// The thread has an unfinished turn or a request that waits for an answer.
fn has_open_turn(thread: &Value) -> Result<bool, String> {
    let obj = thread
        .as_object()
        .ok_or_else(|| "conn.turn_probe: thread entry is not an object".to_owned())?;
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| "conn.turn_probe: thread missing string status".to_owned())?;
    let terminal_status = matches!(
        status,
        "idle" | "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
    );
    if !terminal_status {
        return Ok(true);
    }
    for key in ["activeRunId", "activeTurnId"] {
        match obj.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s.is_empty() => {}
            Some(_) => return Ok(true),
        }
    }
    for key in ["activityRunStatus", "pendingRuntimeRequest"] {
        if !matches!(obj.get(key), None | Some(Value::Null)) {
            return Ok(true);
        }
    }
    match obj.get("openRequests") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.is_empty() => {}
        Some(_) => return Ok(true),
    }
    Ok(false)
}

/// The background work the thread lists. The server keeps listing work that nothing can finish.
fn background_tasks(thread: &Value) -> Result<&[Value], String> {
    match thread.get("pendingBackgroundTasks") {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err("conn.turn_probe: pendingBackgroundTasks is not an array".to_owned()),
    }
}

fn waits_for_thread(thread: &Value) -> Result<bool, String> {
    match thread.get("blockedOnThreadWait") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => Ok(true),
        Some(_) => Err("conn.turn_probe: blockedOnThreadWait is not a boolean".to_owned()),
    }
}

/// Whether [`idle_for_adoption`] knows what can finish a listed background task. It answers
/// false for a kind or shape that the server does not write today.
fn is_known_task(task: &Value) -> bool {
    let named = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    named(&task["taskId"])
        && match task["kind"].as_str() {
            Some("command" | "monitor" | "background_task") => true,
            Some("subagent") => task["childThreadId"].is_null() || named(&task["childThreadId"]),
            _ => false,
        }
}

/// Run one maintenance operation with a short-lived read session. A refused
/// logout is retried through the issuing CLI. Never propagate CLI diagnostics.
pub fn with_provider_session<T>(
    at: SocketAddrV4,
    cli: Cli<'_>,
    action: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
    let subject = format!("orbit-refresh-{}", uuid::Uuid::new_v4().simple());
    let session = issue(
        cli,
        &[
            "--label",
            "Orbit provider refresh",
            "--subject",
            &subject,
            "--ttl",
            "5m",
            "--scope",
            "orchestration:read",
        ],
    )
    .map_err(|_| "conn.provider_auth_failed")?;
    let result = action(&session.token);
    if !matches!(
        http(at, "POST", "/api/auth/logout", Some(&session.token), None),
        Ok((200, _))
    ) {
        cli(&["auth", "session", "revoke", &session.id])
            .map_err(|_| "conn.provider_logout_failed")?;
    }
    result
}

/// A systemd timestamp printed in UTC, such as `Thu 2026-12-24 12:04:33 UTC`: when a service started, to the second below.
#[must_use]
pub fn systemd_time(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let (_, time) = text.split_once(' ')?;
    chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S UTC")
        .ok()
        .map(|time| time.and_utc())
}

/// What [`idle_for_adoption`] found. Only `Idle` allows a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionCheck {
    /// Every thread was read from one unchanged state, and none has work.
    Idle,
    /// A thread has an unfinished run, a live provider session, a subagent that works on another
    /// machine, or listed work this check does not know.
    Active,
    /// The server's state changed during the check, so it proves neither.
    Inconclusive,
}

/// Adoption requires a complete, stable snapshot. An idle thread can still
/// own a running provider session. Include archived and older settled threads.
///
/// `started` is when the serving process started. The server marks a session stopped when it
/// closes it, but leaves the rows of idle threads as an earlier process wrote them. Those
/// sessions ended with that process.
///
/// A listed background task is no work by itself. A command, a tool, a monitor and a provider's
/// own subagent end with their provider session, which counts while it is live. A watched pull
/// request is stored and goes on after a restart. A subagent's child on this server is checked
/// like any thread; a child on another machine counts until its result is recorded here.
///
/// Only a thread that can have live work is read in detail: one that changed since `started`, one
/// that lists a background task, and one without a readable time. The server writes a session only
/// through an event of its thread, and each such event moves the `updatedAt` in the thread list.
///
/// Decided rule (task 1213): a message that Stop holds in the queue of an unchanged thread does not
/// block the restart, and no old thread is read to look for one. The message is stored and waits
/// for the user before and after the restart. The list does not show it, so finding it would mean
/// reading the whole history. In a thread that is read, a held run counts like any unfinished one.
///
/// The server answers `404` for a thread it does not know. Only a child that the list leaves out may be gone.
///
/// # Errors
/// A fixed code, never a value that was read:
/// - `conn.activity_timeout`: the check did not finish in its 30 s.
/// - `conn.answer_too_large`: an answer is over the limit.
/// - `conn.activity_unavailable`: the server could not be reached, refused a request, does not know a thread it lists,
///   or gave an answer this check does not understand. `conn.turn_probe: …` names a list entry it does not understand.
pub fn idle_for_adoption(
    at: SocketAddrV4,
    bearer: &str,
    started: chrono::DateTime<chrono::Utc>,
) -> Result<AdoptionCheck, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    // Ignore message bodies, tool output and other unrelated projection data.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Snapshot {
        snapshot_sequence: u64,
        projection: Projection,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Projection {
        thread: Thread,
        provider_sessions: Vec<ProviderSession>,
        runs: Vec<Run>,
        subagents: Vec<Subagent>,
    }
    #[derive(Deserialize)]
    struct Thread {
        id: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ProviderSession {
        status: String,
        updated_at: chrono::DateTime<chrono::Utc>,
    }
    #[derive(Deserialize)]
    struct Run {
        status: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Subagent {
        /// The child's thread on another machine.
        remote_child: Option<serde::de::IgnoredAny>,
        /// Written with the child's result.
        completed_at: Option<String>,
    }
    impl ProviderSession {
        // A server writes the row when it opens the session. Any it wrote itself counts until it
        // is marked stopped, also one that a newer session replaced: it can still run a
        // background job. An earlier process took its sessions along when it ended.
        fn is_live(&self, started: chrono::DateTime<chrono::Utc>) -> bool {
            match self.status.as_str() {
                "stopped" | "error" => false,
                "starting" | "ready" | "running" | "waiting" => self.updated_at >= started,
                _ => true,
            }
        }
    }

    // Transport errors can carry an address or the system's words. Only a code leaves here.
    let get = |path: &str| -> Result<(u16, String), String> {
        http_until(
            at,
            "GET",
            path,
            Some(bearer),
            &ORCHESTRATION_PROTOCOL,
            None,
            Some(deadline),
        )
        .map_err(|error| {
            if Instant::now() >= deadline {
                "conn.activity_timeout"
            } else if error == TOO_LARGE {
                TOO_LARGE
            } else {
                "conn.activity_unavailable"
            }
            .to_owned()
        })
    };
    // The thread's newest window. It leaves out old history, but holds every provider session,
    // every unfinished run and every unfinished subagent. `None` when the server does not know
    // the thread.
    let read_thread = |id: &str| -> Result<Option<Snapshot>, String> {
        let id = path_segment(id);
        match get(&format!("/api/orchestration/threads/{id}?bounded=1"))? {
            (200, body) => serde_json::from_str(&body)
                .map(Some)
                .map_err(|_| "conn.activity_unavailable".into()),
            (404, _) => Ok(None),
            _ => Err("conn.activity_unavailable".into()),
        }
    };
    // The whole list: without a query the server leaves no thread out.
    let shell = || -> Result<Value, String> {
        match get("/api/orchestration/shell")? {
            (200, body) => {
                serde_json::from_str(&body).map_err(|_| "conn.activity_unavailable".into())
            }
            _ => Err("conn.activity_unavailable".into()),
        }
    };
    let any_active = |doc: &Value| -> Result<bool, String> {
        for key in ["threads", "archivedThreads"] {
            for thread in doc[key].as_array().ok_or("conn.activity_unavailable")? {
                if has_open_turn(thread)?
                    || waits_for_thread(thread)?
                    || !background_tasks(thread)?.iter().all(is_known_task)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    let doc = shell()?;
    // Look at every row first: running work also moves the sequence, which
    // would otherwise end the check at the first idle thread.
    if any_active(&doc)? {
        return Ok(AdoptionCheck::Active);
    }
    let sequence = doc["snapshotSequence"]
        .as_u64()
        .ok_or("conn.activity_unavailable")?;
    let unchanged = |thread: &Value| {
        thread["updatedAt"]
            .as_str()
            .and_then(|time| time.parse::<chrono::DateTime<chrono::Utc>>().ok())
            .is_some_and(|time| time < started)
    };
    let mut ids = BTreeSet::new();
    let mut listed = Vec::new();
    for key in ["threads", "archivedThreads"] {
        for thread in doc[key].as_array().ok_or("conn.activity_unavailable")? {
            let id = thread["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("conn.activity_unavailable")?;
            ids.insert(id);
            let tasks = background_tasks(thread)?;
            if !tasks.is_empty() || !unchanged(thread) {
                listed.push((id, tasks));
            }
        }
    }
    // The server leaves archived and deleted threads out of its list, so read such a child by
    // its ID. A deleted one is unknown there.
    let unlisted: BTreeSet<&str> = listed
        .iter()
        .flat_map(|(_, tasks)| *tasks)
        .filter_map(|task| task["childThreadId"].as_str())
        .filter(|child| !ids.contains(child))
        .collect();
    // Threads that may have background work come first. Such work moves the sequence too, so
    // look at all of them before a moved sequence ends the check.
    let (working, settled): (Vec<_>, Vec<_>) =
        listed.iter().partition(|(_, tasks)| !tasks.is_empty());
    let threads = unlisted
        .iter()
        .map(|id| (*id, true))
        .chain(working.iter().map(|(id, _)| (*id, true)))
        .chain(settled.iter().map(|(id, _)| (*id, false)));
    let mut moved = false;
    for (id, may_work) in threads {
        if moved && !may_work {
            break;
        }
        let Some(snapshot) = read_thread(id)? else {
            if unlisted.contains(id) {
                continue;
            }
            return Err("conn.activity_unavailable".into());
        };
        let projection = snapshot.projection;
        if projection.thread.id != id {
            return Ok(AdoptionCheck::Inconclusive);
        }
        if projection
            .provider_sessions
            .iter()
            .any(|session| session.is_live(started))
            || projection.runs.iter().any(|run| {
                !matches!(
                    run.status.as_str(),
                    "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
                )
            })
            // The list does not say where a subagent works. Its row in the thread does.
            || may_work
                && projection
                    .subagents
                    .iter()
                    .any(|task| task.remote_child.is_some() && task.completed_at.is_none())
        {
            return Ok(AdoptionCheck::Active);
        }
        moved |= snapshot.snapshot_sequence != sequence;
    }
    if moved {
        return Ok(AdoptionCheck::Inconclusive);
    }
    let final_state = shell()?;
    Ok(if final_state == doc {
        AdoptionCheck::Idle
    } else if any_active(&final_state)? {
        AdoptionCheck::Active
    } else {
        AdoptionCheck::Inconclusive
    })
}

/// Whether a Conn Server's reported `providers` list needs a provider refresh: either because the host runtime just
/// updated agent CLI links (`force == true`), or because any enabled provider backed by a host-installed CLI
/// (`available_drivers`) still reports `installed != true`.
#[must_use]
pub fn needs_provider_refresh(
    providers: &[Value],
    available_drivers: &[Driver],
    force: bool,
) -> bool {
    force
        || providers
            .iter()
            .any(|entry| provider_pending(&Value::Null, entry, available_drivers, false))
}

/// A Conn provider driver whose CLI the host exposes, with the version of its active release.
pub type Driver = (&'static str, String);

// A startup probe can finish after a link switch and still report the old
// version. A configured executable belongs to the user, even when missing.
fn provider_pending(settings: &Value, entry: &Value, available: &[Driver], verify: bool) -> bool {
    let Some(driver) = entry["driver"]
        .as_str()
        .or_else(|| entry["instanceId"].as_str())
    else {
        return true;
    };
    let Some((_, active)) = available.iter().find(|(d, _)| *d == driver) else {
        return false;
    };
    if entry["enabled"] == false {
        return false;
    }
    if explicit_binary(settings, entry, driver) {
        return false;
    }
    if entry["enabled"] != true || entry["installed"] != true {
        return true;
    }
    let version = entry["version"]
        .as_str()
        .or_else(|| entry["installedVersion"].as_str());
    (verify || version.is_some()) && version != Some(active.as_str())
}

/// Whether the user configured an executable of their own for this provider.
fn explicit_binary(settings: &Value, entry: &Value, driver: &str) -> bool {
    let id = entry["instanceId"].as_str().unwrap_or(driver);
    let config = &settings["providerInstances"][id]["config"];
    [
        &config["binaryPath"],
        &settings["providers"][driver]["binaryPath"],
    ]
    .iter()
    .any(|path| path.as_str().is_some_and(|p| !p.trim().is_empty()))
}

/// The managed CLI the provider instance `provider` needs and the machine does not have (`active`), from a Conn Server's
/// config. `None` when it is there, when the user configured their own executable, and for a disabled or unknown
/// instance, which the Conn Server refuses itself.
#[must_use]
pub fn missing_cli(
    config: &Value,
    active: &[Driver],
    provider: &str,
) -> Option<crate::provider_cli::AgentCli> {
    let entry = config["providers"]
        .as_array()?
        .iter()
        .find(|entry| entry["instanceId"] == provider)?;
    let driver = entry["driver"].as_str().unwrap_or(provider);
    let cli = crate::provider_cli::AgentCli::ALL
        .into_iter()
        .find(|cli| cli.driver() == driver)?;
    (entry["enabled"] != false
        && !explicit_binary(&config["settings"], entry, driver)
        && !active.iter().any(|(d, _)| *d == driver))
    .then_some(cli)
}

/// [`missing_cli`] of a running Conn Server.
///
/// # Errors
/// The server could not be read. The bearer token is never included.
pub fn read_missing_cli(
    at: SocketAddrV4,
    bearer: &str,
    active: &[Driver],
    provider: &str,
) -> Result<Option<crate::provider_cli::AgentCli>, String> {
    let config = orbit_route(at, "GET", CONFIG_PATH, bearer)?;
    Ok(missing_cli(&config, active, provider))
}

/// Reads a running Conn Server's config and asks for a non-disruptive provider refresh
/// (`POST /api/orbit/providers/refresh`) only when [`needs_provider_refresh`] calls for one. If the first refresh joins
/// an in-flight startup probe that started before the runtime links appeared and still reports a host-installed enabled
/// provider as not installed, runs one follow-up refresh. Returns whether any refresh ran.
///
/// # Errors
/// Returns an error if a request fails, is refused or answers no provider list; the bearer token is never included.
pub fn refresh_providers_if_needed(
    at: SocketAddrV4,
    bearer: &str,
    available_drivers: &[Driver],
    force: bool,
) -> Result<bool, String> {
    refresh_providers(at, bearer, available_drivers, force, false)
}

/// A clean template must expose every driver, even those disabled by default.
pub fn verify_template_providers(
    at: SocketAddrV4,
    bearer: &str,
    drivers: &[Driver],
) -> Result<(), String> {
    refresh_providers(at, bearer, drivers, true, true).map(|_| ())
}

fn refresh_providers(
    at: SocketAddrV4,
    bearer: &str,
    available_drivers: &[Driver],
    force: bool,
    require_all: bool,
) -> Result<bool, String> {
    let config = orbit_route(at, "GET", CONFIG_PATH, bearer)?;
    let providers = config["providers"]
        .as_array()
        .ok_or("conn.provider_refresh_invalid")?;
    let pending =
        |entry: &Value| provider_pending(&config["settings"], entry, available_drivers, force);
    if !force && !providers.iter().any(pending) {
        return Ok(false);
    }
    for last in [false, true] {
        let refreshed = orbit_route(at, "POST", "/api/orbit/providers/refresh", bearer)?;
        let after = refreshed["providers"]
            .as_array()
            .ok_or("conn.provider_refresh_invalid")?;
        if after.is_empty()
            || (require_all
                && available_drivers.iter().any(|(driver, _)| {
                    !after.iter().any(|entry| {
                        entry["driver"]
                            .as_str()
                            .or_else(|| entry["instanceId"].as_str())
                            == Some(*driver)
                            && entry["enabled"].is_boolean()
                    })
                }))
            || providers.iter().any(|old| {
                old["enabled"] == true
                    && !after.iter().any(|new| {
                        new["instanceId"] == old["instanceId"] && new["driver"] == old["driver"]
                    })
            })
        {
            return Err("conn.provider_refresh_invalid".into());
        }
        if !after.iter().any(pending) {
            break;
        }
        if last {
            return Err("conn.provider_refresh_pending".into());
        }
    }
    Ok(true)
}

/// The params of `conn.session_issue`.
#[derive(Debug, Deserialize)]
pub struct IssueParams {
    pub instance_id: u64,
    /// The session's subject, one per held session, so a resent order never leaves two.
    pub subject: String,
    /// The client label the server shows, such as `mac via Orbit`.
    pub label: String,
    /// The X25519 key the token is sealed to.
    pub seal_to: String,
}

impl IssueParams {
    /// # Errors
    /// The subject, label or key is not valid.
    pub fn check(&self) -> Result<(), String> {
        if subject(&self.subject)
            && text(&self.label)
            && orbit_proto::seal::contributory(&self.seal_to)
        {
            Ok(())
        } else {
            Err("params: subject, label or seal_to is not valid".into())
        }
    }
}

/// `conn.session_issue`: a session that lasts until revoked, with the server's default scopes. A session an earlier run
/// left under the same subject goes first. Answers `{session_id, sealed}`, `sealed` holding `{"token"}`.
///
/// # Errors
/// The CLI failed or the token could not be sealed.
pub fn session_issue(cli: SessionCli<'_>, p: &IssueParams) -> Result<Value, String> {
    let deadline = session_deadline();
    issue_sealed(
        &|args| cli(args, deadline),
        &p.subject,
        &p.label,
        &p.seal_to,
    )
}

/// A session that lasts until revoked under `subject`, its token sealed to `seal_to`, by whichever Conn Server `cli`
/// runs: an Instance's ([`session_issue`]) or the host Node's ([`host::session_issue`]). A session an
/// earlier run left under `subject` goes first, so a resent order never leaves two. Answers `{session_id, sealed}`,
/// `sealed` holding `{"token"}`; the plain token lives only in zeroized buffers.
///
/// # Errors
/// The CLI failed or the token could not be sealed.
pub fn issue_sealed(
    cli: Cli<'_>,
    subject: &str,
    label: &str,
    seal_to: &str,
) -> Result<Value, String> {
    drop_subject(cli, subject)?;
    let issued = issue(
        cli,
        &[
            "--label",
            label,
            "--subject",
            subject,
            "--ttl",
            "until-revoked",
        ],
    )?;
    let plain = Zeroizing::new(json!({"token": issued.token.as_str()}).to_string());
    let sealed = orbit_proto::seal::seal(seal_to, plain.as_bytes())
        .map_err(|e| format!("conn.session_failed: seal: {e}"))?;
    Ok(json!({"session_id": issued.id, "sealed": sealed}))
}

/// The scopes of the session that revokes others: the server asks `access:write` for a revoke.
const REVOKER_SCOPES: [&str; 2] = ["access:read", "access:write"];

/// The params of `conn.session_revoke`.
#[derive(Debug, Deserialize)]
pub struct RevokeParams {
    pub instance_id: u64,
    /// The subjects of the sessions to revoke: the Hub knows each held session by the subject it issued it under,
    /// also when the issue's answer was lost.
    pub subjects: Vec<String>,
}

impl RevokeParams {
    /// # Errors
    /// There are no subjects, more than 256, or one is not a session subject.
    pub fn check(&self) -> Result<(), String> {
        if self.subjects.is_empty()
            || self.subjects.len() > 256
            || !self.subjects.iter().all(|s| subject(s))
        {
            return Err("params.subjects must be 1 to 256 session subjects".into());
        }
        Ok(())
    }

    /// The answer when the guest holds none of the sessions, such as when it is gone.
    #[must_use]
    pub fn none_held(&self) -> Value {
        json!({"revoked": [], "absent": self.subjects})
    }
}

/// `conn.session_revoke`: every session under the subjects revoked through the server's HTTP API at `at`, which refuses
/// their new requests and closes their open sockets at once (a revoke by the CLI reaches them only at the server's
/// 30-second check). The call asks with a five-minute session it issues for itself and ends after. `at` is resolved
/// only when there is a session to revoke. Answers `{revoked, absent}`: the subjects whose sessions the server revoked,
/// and those it held none of.
///
/// # Errors
/// `conn.revocation_failed` when the list, the revoking session or a revoke fails.
pub fn session_revoke(
    run: SessionCli<'_>,
    at: &dyn Fn() -> Result<SocketAddrV4, String>,
    p: &RevokeParams,
    deadline: Instant,
) -> Result<Value, String> {
    let cli: Cli<'_> = &|args| run(args, deadline);
    let list = cli(&["auth", "session", "list", "--json"])?;
    let sessions: Vec<Value> = serde_json::from_str(&list)
        .map_err(|_| "conn.revocation_failed: list: invalid session list")?;
    let targets = select(&sessions, &p.subjects)?;
    if targets.is_empty() {
        return Ok(p.none_held());
    }
    let at = at()?;
    let revoker_subject = format!("orbit-revoke-{}", uuid::Uuid::new_v4().simple());
    let mut args = vec![
        "--label",
        "Orbit revoke",
        "--subject",
        revoker_subject.as_str(),
        "--ttl",
        "5m",
    ];
    for scope in REVOKER_SCOPES {
        args.extend(["--scope", scope]);
    }
    let revoker = issue(cli, &args)?;
    let ids: Vec<String> = targets.iter().map(|(_, id)| id.clone()).collect();
    let outcome = revoke_each_until(at, &revoker.token, &ids, deadline);
    // The revoker ends with the call, whatever the revokes did; a failed logout leaves it to its five minutes.
    let logout = http_until(
        at,
        "POST",
        "/api/auth/logout",
        Some(&revoker.token),
        &[],
        None,
        Some(deadline),
    );
    if !matches!(logout, Ok((200, _))) {
        tracing::warn!(
            instance = p.instance_id,
            "conn: the revoking session did not log out; it ends in 5 minutes"
        );
    }
    outcome?;
    let revoked: Vec<&String> = p
        .subjects
        .iter()
        .filter(|s| targets.iter().any(|(t, _)| t == *s))
        .collect();
    let absent: Vec<&String> = p.subjects.iter().filter(|s| !revoked.contains(s)).collect();
    Ok(json!({"revoked": revoked, "absent": absent}))
}

/// The listed sessions under the subjects, as `(subject, session id)`.
fn select(sessions: &[Value], subjects: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for s in sessions {
        let Some(sub) = s["subject"]
            .as_str()
            .filter(|sub| subjects.iter().any(|w| w == sub))
        else {
            continue;
        };
        let id = s["sessionId"]
            .as_str()
            .filter(|i| session_id(i))
            .ok_or("conn.revocation_failed: list: a session has no id")?;
        out.push((sub.to_owned(), id.to_owned()));
    }
    Ok(out)
}

/// Revokes each session through the server's HTTP API at `at`; an id the server no longer holds counts as gone.
///
/// # Errors
/// `conn.revocation_failed` when the server cannot be reached or refuses a revoke.
pub fn revoke_each(at: SocketAddrV4, token: &str, ids: &[String]) -> Result<(), String> {
    revoke_each_until(at, token, ids, session_deadline())
}

fn revoke_each_until(
    at: SocketAddrV4,
    token: &str,
    ids: &[String],
    deadline: Instant,
) -> Result<(), String> {
    for id in ids {
        let body = json!({"sessionId": id}).to_string();
        let (status, answer) = http_until(
            at,
            "POST",
            "/api/auth/clients/revoke",
            Some(token),
            &[],
            Some(&body),
            Some(deadline),
        )
        .map_err(|e| format!("conn.revocation_failed: revoke: {e}"))?;
        let doc: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
        if status != 200 || doc["revoked"].as_bool().is_none() {
            return Err(format!(
                "conn.revocation_failed: revoke: the server answered {status}"
            ));
        }
    }
    Ok(())
}

/// One guest as the host agent reaches it. Every method blocks.
pub trait Guest: Send + Sync + 'static {
    /// The base URL the host reaches the guest's server at.
    ///
    /// # Errors
    /// `conn.environment_missing` when the Instance publishes no server.
    fn origin(&self, instance: u64) -> Result<String, String>;
    /// [`Self::origin`] only while the guest already runs. It only reads the guest's state, so it never starts or
    /// wakes the guest.
    ///
    /// # Errors
    /// `conn.unavailable` when the guest is not running, or `conn.environment_missing` as [`Self::origin`].
    fn running_origin(&self, instance: u64) -> Result<String, String>;
    /// Runs the server's CLI in the guest on the Instance's own state.
    ///
    /// # Errors
    /// The guest could not run it or it failed.
    fn cli(&self, instance: u64, args: &[&str]) -> Result<Zeroizing<String>, String>;
    /// Makes `files` current under the guest account's home by `deadline`, writing only what differs.
    ///
    /// # Errors
    /// A path outside `~/.orbit`, a link in the place of a file or folder, or a guest command or copy that failed. The
    /// text never holds a file's content or the guest's output.
    fn sync_home_files(
        &self,
        instance: u64,
        files: &[AgentHomeFile],
        deadline: Instant,
    ) -> Result<(), String>;
    /// Reads the receipt named `handoff` in the guest checkout's receipts folder.
    fn receipt(&self, instance: u64, handoff: &str) -> ReceiptFile;
}

/// The relay's access to guests that [`Guest`] describes.
pub struct GuestInstances<G>(Arc<G>);

impl<G: Guest> GuestInstances<G> {
    #[must_use]
    pub fn new(guest: G) -> Self {
        Self(Arc::new(guest))
    }
}

impl<G: Guest> Instances for GuestInstances<G> {
    async fn session(&self, id: u64, access: Access) -> Result<Session, String> {
        let guest = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let origin = guest.origin(id)?;
            relay_session(&|args| guest.cli(id, args), origin, access)
        })
        .await
        .map_err(|_| "conn.session_failed: the session worker stopped")?
    }

    async fn sync_home_files(
        &self,
        id: u64,
        files: Vec<AgentHomeFile>,
        deadline: Instant,
    ) -> Result<(), String> {
        let guest = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || guest.sync_home_files(id, &files, deadline))
            .await
            .map_err(|_| "the file worker stopped")?
    }

    async fn receipt(&self, id: u64, handoff: &str) -> ReceiptFile {
        let guest = Arc::clone(&self.0);
        let handoff = handoff.to_owned();
        tokio::task::spawn_blocking(move || guest.receipt(id, &handoff))
            .await
            .unwrap_or(ReceiptFile::Unreadable)
    }
}

/// Annotation deliveries reach a guest only while it runs ([`Guest::running_origin`]).
impl<G: Guest> AnnotationSessions for GuestInstances<G> {
    async fn annotation_session(&self, id: u64) -> Result<Session, String> {
        let guest = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let origin = guest.running_origin(id)?;
            relay_session(&|args| guest.cli(id, args), origin, Access::Prompt)
        })
        .await
        .map_err(|_| "conn.session_failed: the session worker stopped")?
    }
}

/// Interval between re-checks of containers whose Conn Server restart was deferred due to
/// active turns. Zero timer work runs while [`DeferredConnServerSet`] is empty.
pub const DEFERRED_CONN_SERVER_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// In-memory set of `(project, instance_name)` development containers whose Conn Server restart
/// was deferred during Conn Server reconciliation (active turns in progress or fail-closed probe), and
/// the last Conn Server reconciliation outcome of each running container's Conn Server, which the
/// observer reports in [`orbit_proto::conn_server::ConnServerObservation::instances`].
///
/// The background post-turn sweep parks on [`Self::wait_non_empty`] with zero polling whenever the
/// set is empty.
#[derive(Default)]
pub struct DeferredConnServerSet {
    entries: Mutex<Entries>,
    wake: tokio::sync::Notify,
}

#[derive(Default)]
struct Entries {
    /// Containers the background sweep re-checks.
    deferred: BTreeSet<(String, String)>,
    /// The last reconciliation outcome of each running container's Conn Server, with the container run it was
    /// observed in (its start time; `None` when that could not be read).
    observed: BTreeMap<(String, String), (InstanceConnServer, Option<String>)>,
}

impl DeferredConnServerSet {
    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `(project, instance_name)` as awaiting a post-turn idle Conn Server swap and wakes the
    /// background sweep if it is parked.
    pub fn insert(&self, project: impl Into<String>, instance_name: impl Into<String>) {
        let inserted = self
            .lock()
            .deferred
            .insert((project.into(), instance_name.into()));
        if inserted {
            self.wake.notify_one();
        }
    }

    /// Removes `(project, instance_name)` from the deferred set. Returns whether it was present.
    /// Its reported outcome stays until [`Self::observe`] or [`Self::forget`] changes it.
    pub fn remove(&self, project: &str, instance_name: &str) -> bool {
        let key = (project.to_owned(), instance_name.to_owned());
        self.lock().deferred.remove(&key)
    }

    /// Sets the reported Conn Server outcome of `(project, instance_name)`, observed in the container run
    /// `run` (see [`Self::observations`]), or clears it with `None` (the Conn Server is not running,
    /// or the host has no Conn Server to compare against).
    pub fn observe(
        &self,
        project: &str,
        instance_name: &str,
        outcome: Option<InstanceConnServer>,
        run: Option<String>,
    ) {
        let key = (project.to_owned(), instance_name.to_owned());
        let mut entries = self.lock();
        match outcome {
            Some(outcome) => {
                entries.observed.insert(key, (outcome, run));
            }
            None => {
                entries.observed.remove(&key);
            }
        }
    }

    /// Drops `(project, instance_name)` from the deferred set and its reported outcome: the
    /// container stopped or is gone.
    pub fn forget(&self, project: &str, instance_name: &str) {
        let key = (project.to_owned(), instance_name.to_owned());
        let mut entries = self.lock();
        entries.deferred.remove(&key);
        entries.observed.remove(&key);
    }

    /// The reported outcome of each development Instance (`instance-<id>`), by Instance ID, for the
    /// container runs that are still current.
    ///
    /// `running_since(project, name)` answers the container's current run (`Some(start time)` while
    /// it runs, `None` when it stopped, froze or is gone). An outcome recorded in another run, or for
    /// a container that no longer runs, is dropped: it says nothing about the Conn Server running now.
    /// When the run cannot be read, the outcome is kept, so a deferred or failed Conn Server is never
    /// hidden by a failed read.
    pub fn observations(
        &self,
        mut running_since: impl FnMut(&str, &str) -> Result<Option<String>, String>,
    ) -> BTreeMap<u64, InstanceConnServer> {
        let recorded: Vec<_> = self
            .lock()
            .observed
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut report = BTreeMap::new();
        for ((project, name), (outcome, run)) in recorded {
            let current = match running_since(&project, &name) {
                Ok(Some(now)) => run.as_ref().is_none_or(|run| *run == now),
                Ok(None) => false,
                Err(_) => true,
            };
            if !current {
                let mut entries = self.lock();
                let key = (project, name);
                // Drop it unless it was re-recorded meanwhile.
                if entries.observed.get(&key).is_some_and(|(_, r)| *r == run) {
                    entries.observed.remove(&key);
                }
                continue;
            }
            if let Some(id) = name
                .strip_prefix("instance-")
                .and_then(|id| id.parse::<u64>().ok())
            {
                report.insert(id, outcome);
            }
        }
        report
    }

    /// Returns a cloned snapshot of all currently deferred `(project, instance_name)` pairs without
    /// holding the mutex across I/O or instance locks.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(String, String)> {
        self.lock().deferred.iter().cloned().collect()
    }

    /// Whether no containers are currently waiting for a deferred Conn Server swap.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().deferred.is_empty()
    }

    /// Number of containers currently waiting for a deferred Conn Server swap.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().deferred.len()
    }

    /// Parks with zero CPU or timer ticks until at least one container is in the deferred set.
    pub async fn wait_non_empty(&self) {
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_empty() {
                return;
            }
            notified.await;
        }
    }
}

/// Outcome of checking one deferred container during a post-turn idle Conn Server sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredSweepStep {
    /// Container is no longer running (stopped, frozen, or absent): remove from deferred set.
    NotRunning,
    /// Container is already running the host's active Conn Server binary: remove from deferred set.
    UpToDate,
    /// Container was idle and seamlessly restarted onto the active Conn Server: remove from deferred set.
    Restarted,
    /// Container is still busy (active turns, held instance lock, or transient error): keep deferred.
    KeepDeferred,
}

/// Runs one sweep pass over `deferred`:
/// - Returns `false` immediately with zero work when `deferred` is empty.
/// - Checks each snapshotted `(project, instance_name)` pair via `reconcile`, removing containers
///   that restarted, are already up to date, or are no longer running, and keeping busy ones.
/// - Stops cleanly between entries if `should_stop()` becomes `true`.
/// - When `deferred` transitions from non-empty to empty (and `should_stop()` is still `false`),
///   invokes `prune()` so superseded host Conn Server directories are reclaimed promptly.
///
/// Returns `true` if `prune()` ran.
pub fn sweep_deferred_conn_servers_with(
    deferred: &DeferredConnServerSet,
    should_stop: impl Fn() -> bool,
    mut reconcile: impl FnMut(&str, &str) -> DeferredSweepStep,
    mut prune: impl FnMut(),
) -> bool {
    let entries = deferred.snapshot();
    if entries.is_empty() {
        return false;
    }
    for (project, name) in &entries {
        if should_stop() {
            return false;
        }
        match reconcile(project, name) {
            DeferredSweepStep::NotRunning
            | DeferredSweepStep::UpToDate
            | DeferredSweepStep::Restarted => {
                deferred.remove(project, name);
            }
            DeferredSweepStep::KeepDeferred => {}
        }
    }
    if !should_stop() && deferred.is_empty() {
        prune();
        return true;
    }
    false
}

async fn wait_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.wait_for(|&stop| stop).await;
}

/// Background loop driving post-turn idle Conn Server swaps.
///
/// Parks completely idle with zero timer wakeups while `deferred` is empty. Once non-empty, ticks
/// every `interval` invoking `sweep` until `deferred` drains back to empty or `shutdown` fires.
pub async fn run_deferred_conn_server_sweep_with<F, Fut>(
    deferred: Arc<DeferredConnServerSet>,
    interval: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut sweep: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => return,
            () = deferred.wait_non_empty() => {}
        }
        while !deferred.is_empty() {
            tokio::select! {
                biased;
                () = wait_shutdown(&mut shutdown) => return,
                () = tokio::time::sleep(interval) => {}
            }
            if *shutdown.borrow() {
                return;
            }
            if deferred.is_empty() {
                break;
            }
            sweep().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{BufRead as _, BufReader, Read, Write};

    use super::*;

    const SID: &str = "0b9a4a9e-0c6a-4a5c-8a67-6d0f4f3a1c11";

    /// A CLI that records every call and answers by subcommand.
    struct Script {
        calls: RefCell<Vec<Vec<String>>>,
        listed: String,
    }

    impl Script {
        fn new(listed: &str) -> Self {
            Self {
                calls: RefCell::default(),
                listed: listed.into(),
            }
        }

        fn run(&self, args: &[&str]) -> Result<Zeroizing<String>, String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| (*a).to_owned()).collect());
            Ok(Zeroizing::new(match args[..3] {
                ["auth", "session", "list"] => self.listed.clone(),
                ["auth", "session", "issue"] => {
                    format!(r#"{{"sessionId":"{SID}","token":"secret-token"}}"#)
                }
                _ => String::new(),
            }))
        }
    }

    /// The Swamp proof of the provider rollout runs a stand-in for a machine's own Conn Server. It is only a proof
    /// while it speaks the protocol this client expects.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_rollout_proof_server_speaks_the_host_protocol() {
        use orbit_proto::conn::{MESSAGE_FAILED, MESSAGE_UNAVAILABLE};
        struct Stopped(std::process::Child);
        impl Drop for Stopped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        const ID: &str = "00000000-0000-4000-8000-000000000003";
        const ROUTER: &str = "http://router.test:8317";
        let source = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/rollout_conn_server.py"
        );
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_owned();
        for name in ["serve", "auth"] {
            std::fs::copy(source, home.join(name)).unwrap();
        }
        std::fs::create_dir(home.join("state")).unwrap();
        std::fs::write(home.join("state/environment-id"), ID).unwrap();
        std::fs::write(home.join("router"), ROUTER).unwrap();
        std::fs::write(home.join("answer"), "yes").unwrap();
        for cli in ["claude", "codex", "agy", "grok"] {
            std::fs::create_dir_all(home.join("runtime").join(cli)).unwrap();
            std::os::unix::fs::symlink("1.2.3", home.join("runtime").join(cli).join("current"))
                .unwrap();
        }
        let python = {
            let home = home.clone();
            move || {
                let mut command = std::process::Command::new("python3");
                command
                    .current_dir(&home)
                    .env("ROLLOUT_PROOF_RUNTIME", home.join("runtime"));
                command
            }
        };
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let _server = Stopped(
            python()
                .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
                .spawn()
                .unwrap(),
        );
        let at = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port);
        for _ in 0..100 {
            if TcpStream::connect(at).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let session = tokio::task::spawn_blocking(move || {
            let cli = |args: &[&str]| {
                let done = python().args(args).output().map_err(|e| e.to_string())?;
                assert!(done.status.success(), "{args:?}");
                Ok(Zeroizing::new(String::from_utf8(done.stdout).unwrap()))
            };
            assert_eq!(environment(at).unwrap().id, ID);
            let active = ["claudeAgent", "codex", "antigravity", "grok"]
                .map(|driver| (driver, "1.2.3".to_owned()));
            assert_eq!(answers(at), Ok(()));
            let refreshed = with_provider_session(at, &cli, |token| {
                assert_eq!(session_environment(at, token).unwrap(), ID);
                assert!(matches!(
                    idle_for_adoption(at, token, chrono::Utc::now()),
                    Ok(AdoptionCheck::Idle)
                ));
                refresh_providers_if_needed(at, token, &active, true)
            });
            assert_eq!(refreshed, Ok(true));
            drop_subject(&cli, "orbit-agent-conn-prompt").unwrap();
            relay_session(&cli, format!("http://{at}"), Access::Prompt).unwrap()
        })
        .await
        .unwrap();
        let http = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(5))
            .build()
            .unwrap();
        for (answer, code) in [
            ("yes", None),
            ("no", Some(MESSAGE_FAILED)),
            ("off", Some(MESSAGE_UNAVAILABLE)),
        ] {
            std::fs::write(home.join("answer"), answer).unwrap();
            let sent = session.message(&http, ID, "grok", "grok-9", ROUTER).await;
            assert_eq!(
                sent.err().as_ref().map(orbit_proto::ActionError::code),
                code
            );
        }
        assert_eq!(
            std::fs::read_to_string(home.join("messages")).unwrap(),
            "grok grok-9 1.2.3\n".repeat(3)
        );
    }

    #[test]
    fn the_relay_observes_read_only_and_prompts_with_operate() {
        let observe = relay_args(Access::Observe);
        assert!(observe.contains(&"orbit-agent-conn-observe") && observe.contains(&"1h"));
        assert!(!observe.contains(&"orchestration:operate"));
        let prompt = relay_args(Access::Prompt);
        assert!(prompt.contains(&"orbit-agent-conn-prompt") && prompt.contains(&"2m"));
        assert_eq!(
            prompt
                .windows(2)
                .filter(|w| w[0] == "--scope")
                .map(|w| w[1])
                .collect::<Vec<_>>(),
            ["orchestration:read", "orchestration:operate"]
        );
    }

    #[test]
    fn an_issue_reads_the_session_and_refuses_a_bad_answer() {
        let script = Script::new("[]");
        let issued = issue(&|a| script.run(a), &["--subject", "s"]).unwrap();
        assert_eq!(
            (issued.id.as_str(), issued.token.as_str()),
            (SID, "secret-token")
        );
        assert_eq!(
            script.calls.borrow()[0],
            ["auth", "session", "issue", "--subject", "s", "--json"]
        );
        let bad = |_: &[&str]| Ok(Zeroizing::new(r#"{"sessionId":"x","token":"t"}"#.into()));
        // `Issued` has no `Debug`: its token never reaches a log or a panic message.
        let error = issue(&bad, &[])
            .err()
            .expect("a malformed session id is refused");
        assert!(error.starts_with("conn.session_failed"));
    }

    #[test]
    fn a_held_session_under_the_subject_is_revoked_before_the_new_one() {
        let listed = format!(
            r#"[{{"subject":"mine","sessionId":"{SID}"}},{{"subject":"other","sessionId":"{SID}"}}]"#
        );
        let script = Script::new(&listed);
        let seal = orbit_proto::seal::SealKey::generate();
        let p = IssueParams {
            instance_id: 7,
            subject: "mine".into(),
            label: "mac via Orbit".into(),
            seal_to: seal.public(),
        };
        p.check().unwrap();
        let first = std::cell::OnceCell::new();
        let answer = session_issue(
            &|args, deadline| {
                assert_eq!(deadline, *first.get_or_init(|| deadline));
                script.run(args)
            },
            &p,
        )
        .unwrap();
        let words: Vec<String> = script
            .calls
            .borrow()
            .iter()
            .map(|c| c[..3].join(" "))
            .collect();
        assert_eq!(
            words,
            [
                "auth session list",
                "auth session revoke",
                "auth session issue"
            ]
        );
        assert_eq!(answer.as_object().unwrap().len(), 2);
        assert_eq!(answer["session_id"], SID);
        // The token leaves only sealed, and only the holder of the key reads it.
        let text = answer.to_string();
        assert!(!text.contains("secret-token"));
        let plain = seal
            .open_sealed(answer["sealed"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&plain).unwrap(),
            json!({"token": "secret-token"})
        );
    }

    #[test]
    fn an_unexpected_list_value_never_enters_a_session_error() {
        let script = Script::new(r#""Authorization: Bearer secret""#);
        assert_eq!(
            drop_subject(&|a| script.run(a), "mine").unwrap_err(),
            "conn.session_failed: list: invalid session list"
        );
    }

    #[test]
    fn answers_parse_plain_and_chunked_bodies() {
        let plain = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 16\r\n\r\n{\"revoked\":true}";
        assert_eq!(parse_answer(plain), Ok((200, "{\"revoked\":true}".into())));
        let chunked = b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_answer(chunked), Ok((403, "{\"a\":1}".into())));
        assert!(parse_answer(b"garbage").is_err());
    }

    #[test]
    fn the_environment_document_names_the_id_and_the_version_when_present() {
        assert_eq!(
            parse_environment(200, r#"{"environmentId":"env-1","a":true}"#),
            Ok(Environment {
                id: "env-1".into(),
                version: None,
                label: None,
            })
        );
        assert_eq!(
            parse_environment(
                200,
                r#"{"environmentId":"env-1","version":"0.9.1","label":"nick"}"#
            ),
            Ok(Environment {
                id: "env-1".into(),
                version: Some("0.9.1".into()),
                label: Some("nick".into()),
            })
        );
        for (status, body) in [
            (503, r#"{"environmentId":"env-1"}"#),
            (200, "not json"),
            (200, r#"{"environmentId":""}"#),
            (200, r#"{"environmentId":7}"#),
            (200, "{}"),
        ] {
            let error = parse_environment(status, body).unwrap_err();
            assert!(
                error.starts_with("conn.unready"),
                "{status} {body}: {error}"
            );
        }
    }

    #[test]
    fn the_environment_is_read_with_one_plain_get() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(at) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let served = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0; 4096];
            let n = s.read(&mut buf).unwrap();
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 25\r\n\r\n{\"environmentId\":\"env-1\"}",
            )
            .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        assert_eq!(environment(at).unwrap().id, "env-1");
        let request = served.join().unwrap();
        assert!(request.starts_with("GET /.well-known/conn/environment HTTP/1.0\r\n"));
        assert!(!request.contains("Authorization"));
    }

    #[test]
    fn issue_params_refuse_what_the_cli_would_read_as_a_flag() {
        let seal = orbit_proto::seal::SealKey::generate().public();
        let p = |subject: &str, label: &str, key: &str| IssueParams {
            instance_id: 1,
            subject: subject.into(),
            label: label.into(),
            seal_to: key.into(),
        };
        assert!(p("ok-1", "mac", &seal).check().is_ok());
        assert!(p("-bad", "mac", &seal).check().is_err());
        assert!(p("Upper", "mac", &seal).check().is_err());
        assert!(p("ok", "--flag", &seal).check().is_err());
        assert!(p("ok", "mac", "not-a-key").check().is_err());
    }

    #[test]
    fn provider_cli_host_verifies_versions_without_overriding_explicit_or_disabled_providers() {
        let settings =
            json!({"providerInstances":{"local":{"config":{"binaryPath":"/user/codex"}}}});
        let mut row = json!({"instanceId":"local","driver":"codex","enabled":true,"installed":true,"version":"0.0.0"});
        let codex = [("codex", "0.2.0".to_owned())];
        assert!(!provider_pending(&settings, &row, &codex, true));
        row["instanceId"] = json!("codex");
        assert!(provider_pending(&settings, &row, &codex, true));
        row["enabled"] = json!(false);
        assert!(!provider_pending(&settings, &row, &codex, true));
        row["enabled"] = json!(true);
        // The active release decides, never the recipe this Agent was built with.
        row["version"] = json!("0.2.0");
        assert!(!provider_pending(&settings, &row, &codex, true));
        row["version"] = json!(crate::pins::CODEX_VERSION);
        assert!(provider_pending(&settings, &row, &codex, true));
    }

    #[test]
    fn a_missing_cli_holds_only_the_managed_provider_that_needs_it() {
        use crate::provider_cli::AgentCli;
        let mut config = json!({
            "providers": [
                {"instanceId": "codex", "driver": "codex", "enabled": true},
                {"instanceId": "work", "driver": "codex", "enabled": true},
                {"instanceId": "own", "driver": "codex", "enabled": true},
                {"instanceId": "grok", "driver": "grok", "enabled": false},
                {"instanceId": "claudeAgent", "driver": "claudeAgent", "enabled": true},
            ],
            "settings": {"providerInstances": {"own": {"config": {"binaryPath": "/user/codex"}}}},
        });
        let active = [("claudeAgent", "1.0.0".to_owned())];
        for provider in ["codex", "work"] {
            assert_eq!(
                missing_cli(&config, &active, provider),
                Some(AgentCli::Codex)
            );
        }
        // An executable of the user's own, a disabled provider, an unknown one, and one whose CLI is there.
        for provider in ["own", "grok", "elsewhere", "claudeAgent"] {
            assert_eq!(missing_cli(&config, &active, provider), None, "{provider}");
        }
        config["settings"]["providers"]["codex"]["binaryPath"] = json!("/user/codex");
        assert_eq!(missing_cli(&config, &active, "codex"), None);
    }

    #[test]
    fn needs_provider_refresh_targets_missing_enabled_providers_or_forced_runtime_change() {
        let available = ["claudeAgent", "codex", "antigravity", "grok"].map(|d| (d, String::new()));
        let ready = vec![
            json!({"instanceId": "claudeAgent", "driver": "claudeAgent", "enabled": true, "installed": true}),
            json!({"instanceId": "codex", "driver": "codex", "enabled": true, "installed": true}),
            json!({"instanceId": "antigravity", "driver": "antigravity", "enabled": true, "installed": true}),
            json!({"instanceId": "grok", "driver": "grok", "enabled": true, "installed": true}),
        ];
        assert!(!needs_provider_refresh(&ready, &available, false));
        assert!(needs_provider_refresh(&ready, &available, true));

        // Explicit opt-outs (disabled) do not trigger a refresh even if installed is false.
        let opted_out = vec![
            json!({"instanceId": "antigravity", "driver": "antigravity", "enabled": false, "installed": false}),
            json!({"instanceId": "grok", "driver": "grok", "enabled": false, "installed": false}),
        ];
        assert!(!needs_provider_refresh(&opted_out, &available, false));

        // An enabled runtime-backed provider that still reports installed: false triggers refresh.
        let stale = vec![
            json!({"instanceId": "claudeAgent", "driver": "claudeAgent", "enabled": true, "installed": true}),
            json!({"instanceId": "antigravity", "driver": "antigravity", "enabled": true, "installed": false}),
            json!({"instanceId": "grok", "driver": "grok", "enabled": true, "installed": false}),
        ];
        assert!(needs_provider_refresh(&stale, &available, false));
        assert!(!needs_provider_refresh(&stale, &available[..2], false));
    }

    /// A server on loopback that gives each request, its head as sent, the status and body `answer` returns.
    fn serve_http(
        mut answer: impl FnMut(&str) -> (u16, String) + Send + 'static,
    ) -> (SocketAddrV4, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(at) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut request).unwrap(), 0);
                }
                let (status, body) = answer(&request);
                let line = request.split(" HTTP/").next().unwrap().to_owned();
                seen.lock().unwrap().push(line);
                if status == 0 {
                    // Simulate a connection closed before any HTTP response.
                    continue;
                }
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                // A client that refuses a large answer hangs up before its end.
                let _ = reader.get_mut().write_all((head + &body).as_bytes());
            }
        });
        (at, requests)
    }

    /// A server that gives one bearer's requests the `replies` in turn.
    fn serve_replies(replies: Vec<(u16, Value)>) -> (SocketAddrV4, Arc<Mutex<Vec<String>>>) {
        let mut replies = replies.into_iter();
        serve_http(move |request| {
            assert!(request.contains("\r\nAuthorization: Bearer synthetic-token\r\n"));
            let (status, body) = replies.next().expect("unexpected request");
            (status, body.to_string())
        })
    }

    const CONFIG: &str = "GET /api/orbit/config";
    const REFRESH: &str = "POST /api/orbit/providers/refresh";

    #[test]
    fn session_environment_only_checks_the_session_after_a_config_404() {
        for (status, body) in [
            (200, "synthetic-private"),
            (200, "{}"),
            (401, "synthetic-private"),
            (403, "synthetic-private"),
            (500, "synthetic-private"),
            (0, ""),
        ] {
            let (at, requests) = serve_http(move |_| (status, body.into()));
            let error = session_environment(at, "synthetic-token").unwrap_err();
            assert!(!error.contains("synthetic") && !error.contains("127.0.0.1"));
            assert_eq!(*requests.lock().unwrap(), [CONFIG]);
        }
    }

    #[test]
    fn session_environment_requires_a_valid_bearer_before_reading_the_public_document() {
        const SESSION: &str = "GET /api/auth/session";
        const DOCUMENT: &str = "GET /.well-known/conn/environment";
        for (status, body, accepted) in [
            (200, r#"{"authenticated":true}"#, true),
            (200, r#"{"authenticated":false}"#, false),
            (200, r#"{"authenticated":"true"}"#, false),
            (200, "{}", false),
            (200, "synthetic-private", false),
            (401, r#"{"authenticated":true}"#, false),
            (201, r#"{"authenticated":true}"#, false),
        ] {
            let (at, requests) = serve_http(move |request| {
                let route = request.split(" HTTP/").next().unwrap();
                if route == DOCUMENT {
                    assert!(!request.contains("Authorization"));
                    return (200, r#"{"environmentId":"fixture"}"#.into());
                }
                assert!(request.contains("\r\nAuthorization: Bearer synthetic-token\r\n"));
                match route {
                    CONFIG => (404, "missing".into()),
                    SESSION => (status, body.into()),
                    _ => panic!("unexpected route"),
                }
            });
            let result = session_environment(at, "synthetic-token");
            if accepted {
                assert_eq!(result, Ok("fixture".into()));
                assert_eq!(*requests.lock().unwrap(), [CONFIG, SESSION, DOCUMENT]);
            } else {
                assert!(!result.unwrap_err().contains("synthetic"));
                assert_eq!(*requests.lock().unwrap(), [CONFIG, SESSION]);
            }
        }
    }

    /// A server of release 0.7.5 with one idle thread. It has neither the config route nor the current path of the
    /// environment document, gives `document` at the former path, lists `thread`, and refuses a thread read without the
    /// protocol header's former name.
    fn serve_former_release(
        document: (u16, &'static str),
        thread: Value,
    ) -> (SocketAddrV4, Arc<Mutex<Vec<String>>>) {
        let shell = json!({"schemaVersion":2,"snapshotSequence":7,"threads":[thread],
            "archivedThreads":[],"projects":[]});
        let window = json!({"snapshotSequence":7,
            "projection":projection("one", &[], &["completed"])});
        serve_http(move |request| {
            let path = request.split(' ').nth(1).unwrap();
            let bearer = request.contains("\r\nAuthorization: Bearer synthetic-token\r\n");
            assert_eq!(bearer, !path.starts_with("/.well-known/"), "{path}");
            if path.starts_with("/api/orchestration/")
                && !request.contains("\r\nX-T3-Orchestration-Protocol: 2\r\n")
            {
                return (400, r#"{"reason":"invalid_command"}"#.into());
            }
            match path {
                "/api/auth/session" => (200, r#"{"authenticated":true}"#.into()),
                FORMER_ENVIRONMENT_PATH => (document.0, document.1.into()),
                "/api/orchestration/shell" => (200, shell.to_string()),
                "/api/orchestration/threads/one?bounded=1" => (200, window.to_string()),
                _ => (404, String::new()),
            }
        })
    }

    const FORMER_DOCUMENT: &str = r#"{"environmentId":"fixture","label":"instance","platform":{"os":"linux","arch":"x64"},"serverVersion":"0.1.10","orchestrationProtocolVersion":2}"#;

    #[test]
    fn a_former_release_is_identified_and_judged_by_the_routes_it_has() {
        let idle = json!({"id":"one","status":"idle"});
        let busy = json!({"id":"one","status":"running","activeRunId":"run-1"});
        for (thread, found) in [(idle, AdoptionCheck::Idle), (busy, AdoptionCheck::Active)] {
            let (at, requests) = serve_former_release((200, FORMER_DOCUMENT), thread);
            assert_eq!(
                session_environment(at, "synthetic-token"),
                Ok("fixture".into())
            );
            assert_eq!(
                *requests.lock().unwrap(),
                [
                    CONFIG,
                    "GET /api/auth/session",
                    &format!("GET {ENVIRONMENT_PATH}"),
                    &format!("GET {FORMER_ENVIRONMENT_PATH}"),
                ]
            );
            assert_eq!(
                idle_for_adoption(at, "synthetic-token", chrono::Utc::now()),
                Ok(found)
            );
        }
    }

    #[test]
    fn a_former_release_without_a_valid_document_stays_unidentified() {
        for (status, body) in [
            (404, FORMER_DOCUMENT),
            (401, FORMER_DOCUMENT),
            (500, FORMER_DOCUMENT),
            (200, "synthetic-private"),
            (200, "{}"),
        ] {
            let (at, _) = serve_former_release((status, body), json!({"id":"one"}));
            assert_eq!(
                session_environment(at, "synthetic-token"),
                Err(format!(
                    "conn.unready: invalid environment response ({status})"
                ))
            );
        }
    }

    #[test]
    fn only_a_missing_document_permits_asking_at_the_former_path() {
        for status in [200, 401, 500] {
            let (at, requests) =
                serve_http(move |request| match request.split(' ').nth(1).unwrap() {
                    CONFIG_PATH => (404, String::new()),
                    "/api/auth/session" => (200, r#"{"authenticated":true}"#.into()),
                    ENVIRONMENT_PATH => (status, "synthetic-private".into()),
                    path => panic!("unexpected read {path}"),
                });
            assert_eq!(
                session_environment(at, "synthetic-token"),
                Err(format!(
                    "conn.unready: invalid environment response ({status})"
                ))
            );
            assert_eq!(requests.lock().unwrap().len(), 3);
        }
    }

    #[test]
    fn only_a_missing_config_route_marks_a_server_too_old_to_refresh() {
        let codex = [("codex", String::new())];
        let refresh = |replies| {
            let (at, _) = serve_replies(replies);
            refresh_providers_if_needed(at, "synthetic-token", &codex, true).unwrap_err()
        };
        assert!(lacks_config_route(&refresh(vec![(404, json!({}))])));
        for replies in [
            vec![(401, json!({}))],
            vec![(500, json!({}))],
            vec![(200, json!({"providers": []})), (404, json!({}))],
        ] {
            let error = refresh(replies);
            assert!(!lacks_config_route(&error), "{error}");
        }
    }

    #[test]
    fn refresh_providers_if_needed_calls_http_and_skips_when_already_ready() {
        let available = ["claudeAgent", "codex", "antigravity", "grok"].map(|d| (d, String::new()));
        let providers = |antigravity: bool, grok: bool| {
            let reply = json!({"providers": [
                {"instanceId": "antigravity", "driver": "antigravity", "enabled": true, "installed": antigravity},
                {"instanceId": "grok", "driver": "grok", "enabled": true, "installed": grok}
            ]});
            (200, reply)
        };
        let run = |replies| {
            let (at, requests) = serve_replies(replies);
            let result = refresh_providers_if_needed(at, "synthetic-token", &available, false);
            let requests = requests.lock().unwrap().clone();
            (result, requests)
        };

        // 1. Already ready: only the config is read.
        let (result, requests) = run(vec![providers(true, true)]);
        assert_eq!(result, Ok(false));
        assert_eq!(requests, [CONFIG]);

        // 2. Stale providers + first refresh joined an in-flight probe: retries once and succeeds.
        let (result, requests) = run(vec![
            providers(false, false),
            providers(false, true),
            providers(true, true),
        ]);
        assert_eq!(result, Ok(true));
        assert_eq!(requests, [CONFIG, REFRESH, REFRESH]);

        // 3. A second refresh that still finds one missing is the last.
        let (result, requests) = run(vec![
            providers(false, false),
            providers(false, true),
            providers(false, true),
        ]);
        assert_eq!(result, Err("conn.provider_refresh_pending".into()));
        assert_eq!(requests, [CONFIG, REFRESH, REFRESH]);

        // 4. A refusal names its status, never the answer or the token.
        let refused = |status| (status, json!({"reason": "synthetic-private"}));
        for (replies, status, path) in [
            (vec![refused(401)], 401, "/api/orbit/config"),
            (
                vec![providers(false, false), refused(502)],
                502,
                "/api/orbit/providers/refresh",
            ),
        ] {
            assert_eq!(
                run(replies).0,
                Err(format!(
                    "conn.unready: the server answered {status} to {path}"
                ))
            );
        }
    }

    #[test]
    fn the_config_route_names_the_environment_and_a_missing_cli() {
        use crate::provider_cli::AgentCli;
        let config = json!({
            "environment": {"environmentId": "fixture"},
            "providers": [{"instanceId": "codex", "driver": "codex", "enabled": true}],
            "settings": {},
        });
        let refused = || (403, json!({"reason": "synthetic-private"}));
        let (at, requests) = serve_replies(vec![
            (200, config.clone()),
            (200, config),
            refused(),
            refused(),
        ]);
        let token = "synthetic-token";
        assert_eq!(session_environment(at, token), Ok("fixture".into()));
        assert_eq!(*requests.lock().unwrap(), [CONFIG]);
        assert_eq!(
            read_missing_cli(at, token, &[], "codex"),
            Ok(Some(AgentCli::Codex))
        );
        let error = "conn.unready: the server answered 403 to /api/orbit/config";
        assert_eq!(session_environment(at, token), Err(error.into()));
        assert_eq!(read_missing_cli(at, token, &[], "codex"), Err(error.into()));
        assert_eq!(*requests.lock().unwrap(), [CONFIG; 4]);
    }

    #[test]
    fn only_thread_activity_may_answer_more_than_the_default_limit() {
        let (at, _) = serve_http(|_| (200, "x".repeat(MAX_ANSWER as usize + 1)));
        let get = |path| http(at, "GET", path, None, None).map(|(status, _)| status);
        for path in [
            "/api/orchestration/shell",
            ORCHESTRATION_SHELL_PATH,
            "/api/orchestration/threads/one",
            "/api/orchestration/threads/one?bounded=1",
        ] {
            assert_eq!(get(path), Ok(200), "{path}");
        }
        for path in [
            "/api/orbit/config",
            "/api/orchestration/shells",
            "/health?/api/orchestration/shell",
        ] {
            assert_eq!(get(path), Err(TOO_LARGE.into()), "{path}");
        }
    }

    /// A one-shot server on loopback that records the request and answers `reply`.
    fn serve_once(reply: &'static str) -> (SocketAddrV4, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(at) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0; 4096];
            let n = s.read(&mut buf).unwrap();
            s.write_all(reply.as_bytes()).unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (at, handle)
    }

    #[test]
    fn a_service_start_time_is_read_only_in_utc() {
        assert_eq!(
            systemd_time("Thu 2026-12-24 12:04:33 UTC"),
            "2026-12-24T12:04:33Z".parse().ok()
        );
        for unknown in ["", "n/a", "Thu 2026-12-24 12:04:33 CET"] {
            assert_eq!(systemd_time(unknown), None, "{unknown}");
        }
    }

    /// Runs the adoption check against a server with one idle thread. Answers the result and
    /// what was read.
    fn adoption(id: &str, projection: Value) -> (Result<AdoptionCheck, String>, Vec<String>) {
        adoption_of(
            json!([{"id": id, "status": "idle"}]),
            vec![(id, 7, projection)],
        )
    }

    /// Runs the adoption check against a server that lists the threads `listed` at sequence 7
    /// and knows each of `threads` (ID, sequence, projection) by its ID.
    fn adoption_of(
        listed: Value,
        threads: Vec<(&str, u64, Value)>,
    ) -> (Result<AdoptionCheck, String>, Vec<String>) {
        let shell = json!({"snapshotSequence":7,"threads":listed,"archivedThreads":[]});
        let windows: BTreeMap<String, Value> = threads
            .into_iter()
            .map(|(id, sequence, projection)| {
                let window = json!({"kind":"snapshot","snapshotSequence":sequence,
                    "projection":projection});
                (format!("thread {id}"), window)
            })
            .collect();
        adoption_answered(move |read| match read {
            "shell" => (200, shell.to_string()),
            thread => windows
                .get(thread)
                .map_or((404, String::new()), |window| (200, window.to_string())),
        })
    }

    /// Runs the adoption check against a server that started on 2 December 2026 and gives each read, `shell` or
    /// `thread <id>`, the status and body `answer` returns.
    fn adoption_answered(
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (Result<AdoptionCheck, String>, Vec<String>) {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&reads);
        let (at, _) = serve_http(move |request| {
            assert!(request.contains("\r\nAuthorization: Bearer synthetic-token\r\n"));
            assert!(request.contains("\r\nX-Conn-Orchestration-Protocol: 2\r\n"));
            let path = request
                .strip_prefix("GET /api/orchestration/")
                .and_then(|rest| rest.split_once(" HTTP/1.0\r\n"))
                .unwrap()
                .0;
            let read = if path == "shell" {
                path.to_owned()
            } else {
                let id = path
                    .strip_prefix("threads/")
                    .and_then(|rest| rest.strip_suffix("?bounded=1"))
                    .unwrap();
                format!("thread {}", decoded(id))
            };
            seen.lock().unwrap().push(read.clone());
            answer(&read)
        });
        let started = "2026-12-02T00:00:00Z".parse().unwrap();
        let result = idle_for_adoption(at, "synthetic-token", started);
        let reads = reads.lock().unwrap().clone();
        (result, reads)
    }

    /// A path segment as the server reads it. It must be one segment without a query.
    fn decoded(segment: &str) -> String {
        assert!(!segment.contains(['/', '?', '#', ' ']), "{segment}");
        let mut parts = segment.split('%');
        let mut out = parts.next().unwrap().as_bytes().to_vec();
        for part in parts {
            out.push(u8::from_str_radix(&part[..2], 16).unwrap());
            out.extend_from_slice(&part.as_bytes()[2..]);
        }
        String::from_utf8(out).unwrap()
    }

    /// A thread whose active provider thread names the session `current`.
    fn projection(id: &str, sessions: &[(&str, &str, u32)], runs: &[&str]) -> Value {
        json!({
            "thread": {"id": id, "activeProviderThreadId": "active"},
            "providerThreads": [
                {"id": "old", "providerSessionId": "replaced"},
                {"id": "active", "providerSessionId": "current"},
            ],
            "providerSessions": sessions.iter().map(|(id, status, day)| json!({
                "id": id, "status": status,
                "createdAt": format!("2026-12-{day:02}T00:00:00.000Z"),
                "updatedAt": format!("2026-12-{day:02}T00:00:00.000Z"),
            })).collect::<Vec<_>>(),
            "runs": runs.iter().map(|status| json!({"status": status})).collect::<Vec<_>>(),
            "subagents": [],
        })
    }

    #[test]
    fn adoption_reads_every_listed_thread_and_looks_at_the_list_again() {
        for id in ["mcp:launch:0a1b", "../shell", "a?b=c#d", "a b\r\nX: y"] {
            let (idle, reads) = adoption(id, projection(id, &[], &["completed"]));
            assert_eq!(idle, Ok(AdoptionCheck::Idle), "{id}");
            assert_eq!(reads, ["shell", &format!("thread {id}"), "shell"]);
        }
        // The answer must be the thread that was asked for.
        assert_eq!(
            adoption("one", projection("two", &[], &[])).0,
            Ok(AdoptionCheck::Inconclusive)
        );
        assert!(adoption("", projection("", &[], &[])).0.is_err());
        // A listed thread that the server then does not know proves nothing.
        let listed = json!([{"id": "one", "status": "idle"}]);
        assert_eq!(
            adoption_of(listed, vec![]).0,
            Err("conn.activity_unavailable".into())
        );
    }

    #[test]
    fn adoption_takes_only_an_unlisted_child_for_gone() {
        let entry = json!({"taskId": "t1", "kind": "subagent", "childThreadId": "child"});
        let check = |refused: &'static str, status: u16, body: &'static str| {
            let shell = json!({"snapshotSequence":7,"threads":[listing(entry.clone())],
                "archivedThreads":[]});
            let parent = projection("parent", &[], &["completed"]);
            let window = json!({"kind":"snapshot","snapshotSequence":7,"projection":parent});
            adoption_answered(move |read| match read {
                read if read == refused => (status, body.to_owned()),
                "shell" => (200, shell.to_string()),
                "thread parent" => (200, window.to_string()),
                other => panic!("unexpected read {other}"),
            })
        };
        let (gone, reads) = check("thread child", 404, "");
        assert_eq!(gone, Ok(AdoptionCheck::Idle));
        assert_eq!(reads, ["shell", "thread child", "thread parent", "shell"]);
        let unavailable = Err("conn.activity_unavailable".to_owned());
        for read in ["shell", "thread parent"] {
            assert_eq!(check(read, 404, "").0, unavailable, "{read}");
        }
        for read in ["shell", "thread parent", "thread child"] {
            for status in [400, 401, 403, 500, 503] {
                let refused = check(read, status, "synthetic-private").0;
                assert_eq!(refused, unavailable, "{read} {status}");
            }
            for body in ["", "synthetic-private", "{}", "[]"] {
                assert_eq!(check(read, 200, body).0, unavailable, "{read} {body}");
            }
        }
    }

    #[test]
    fn adoption_counts_every_session_that_did_not_surely_end() {
        let check = |projection| adoption("one", projection).0;
        let sessions = |sessions: &[_]| check(projection("one", sessions, &["completed"]));
        // The sessions of an earlier server process ended with it. That holds for the only
        // session of a completed thread that was still warm when the server restarted.
        for ended in ["starting", "ready", "running", "waiting"] {
            assert_eq!(
                sessions(&[("current", ended, 1)]),
                Ok(AdoptionCheck::Idle),
                "{ended}"
            );
        }
        for replaced in ["starting", "ready", "running", "waiting"] {
            let (old, current) = (("replaced", replaced, 1), ("current", "stopped", 2));
            assert_eq!(
                sessions(&[old, current]),
                Ok(AdoptionCheck::Idle),
                "{replaced}"
            );
            assert_eq!(
                sessions(&[current, old]),
                Ok(AdoptionCheck::Idle),
                "{replaced}"
            );
        }
        // This server moved the older one aside with its background job and then closed the
        // replacement: the job still runs.
        for detached in ["starting", "ready", "running", "waiting"] {
            let (old, current) = (("replaced", detached, 2), ("current", "stopped", 3));
            assert_eq!(
                sessions(&[old, current]),
                Ok(AdoptionCheck::Active),
                "{detached}"
            );
        }
        let rows = [("replaced", "ready", 1), ("current", "stopped", 2)];
        let mut resumed = projection("one", &rows, &["completed"]);
        resumed["providerSessions"][0]["updatedAt"] = json!("2026-12-03T00:00:00.000Z");
        assert_eq!(check(resumed), Ok(AdoptionCheck::Active));
        for live in ["starting", "ready", "running", "waiting", "unheard-of"] {
            assert_eq!(
                sessions(&[("current", live, 2)]),
                Ok(AdoptionCheck::Active),
                "{live}"
            );
        }
        assert_eq!(
            sessions(&[("replaced", "unheard-of", 1), ("current", "stopped", 2)]),
            Ok(AdoptionCheck::Active)
        );
        // A session opened ahead of its first turn is newer than the named one.
        assert_eq!(
            sessions(&[("current", "stopped", 2), ("warm", "ready", 3)]),
            Ok(AdoptionCheck::Active)
        );
        for run in ["queued", "running", "waiting", "unheard-of"] {
            let current = [("current", "stopped", 2)];
            assert_eq!(
                check(projection("one", &current, &["completed", run])),
                Ok(AdoptionCheck::Active),
                "{run}"
            );
        }
        // After a provider switch the thread names no session.
        for (newest, idle) in [
            ("stopped", AdoptionCheck::Idle),
            ("ready", AdoptionCheck::Active),
        ] {
            let rows = [("replaced", "ready", 1), ("current", newest, 2)];
            let mut switched = projection("one", &rows, &["completed"]);
            switched["thread"]["activeProviderThreadId"] = Value::Null;
            assert_eq!(check(switched), Ok(idle), "{newest}");
        }
        let mut unreadable = projection("one", &[("current", "stopped", 2)], &[]);
        unreadable["providerSessions"][0]["status"] = Value::Null;
        assert_eq!(check(unreadable), Err("conn.activity_unavailable".into()));
    }

    /// A settled thread `parent` that still lists `task`.
    fn listing(task: Value) -> Value {
        json!({"id": "parent", "status": "completed", "pendingBackgroundTasks": [task]})
    }

    #[test]
    fn adoption_ignores_background_work_that_nothing_can_finish() {
        let watch = json!({"taskId": "pull-request-watch:github.com/acme/app#7",
            "description": "Watching pull request #7", "kind": "monitor", "awaited": true});
        let tasks = [
            json!({"taskId": "toolu_1", "kind": "command", "description": "sleep 9"}),
            json!({"taskId": "toolu_2", "kind": "background_task", "awaited": true}),
            json!({"taskId": "toolu_3", "kind": "monitor"}),
            json!({"taskId": "a1", "kind": "subagent", "providerInstanceId": "claudeAgent"}),
        ];
        for task in &tasks {
            let check = |sessions: &[_]| {
                let parent = projection("parent", sessions, &["completed"]);
                adoption_of(json!([listing(task.clone())]), vec![("parent", 7, parent)]).0
            };
            for dead in [
                &[][..],
                &[("current", "stopped", 3)],
                &[("current", "ready", 1)],
            ] {
                assert_eq!(check(dead), Ok(AdoptionCheck::Idle), "{task} {dead:?}");
            }
            // Only its session can still finish it.
            assert_eq!(
                check(&[("current", "ready", 2)]),
                Ok(AdoptionCheck::Active),
                "{task}"
            );
        }
        // The server goes on with a watch after a restart.
        let parent = projection("parent", &[], &["completed"]);
        assert_eq!(
            adoption_of(json!([listing(watch)]), vec![("parent", 7, parent)]).0,
            Ok(AdoptionCheck::Idle)
        );
    }

    #[test]
    fn adoption_counts_a_subagent_while_its_child_works() {
        let entry = json!({"taskId": "t1", "kind": "subagent", "childThreadId": "child"});
        let parent = || projection("parent", &[("current", "stopped", 2)], &["completed"]);
        let check = |listed: &[Value], child: Option<Value>| {
            let mut threads = vec![("parent", 7, parent())];
            threads.extend(child.map(|child| ("child", 7, child)));
            adoption_of(json!(listed), threads).0
        };
        let ended = || projection("child", &[("current", "ready", 1)], &["completed"]);
        let warm = || projection("child", &[("current", "ready", 2)], &["completed"]);
        let running = || projection("child", &[], &["running"]);
        let child = |status: &str| json!({"id": "child", "status": status});
        let parent_row = listing(entry);
        // A child that the list names.
        for (status, projection, found) in [
            ("completed", ended(), AdoptionCheck::Idle),
            ("completed", warm(), AdoptionCheck::Active),
            ("running", running(), AdoptionCheck::Active),
        ] {
            let listed = [parent_row.clone(), child(status)];
            assert_eq!(check(&listed, Some(projection)), Ok(found), "{status}");
        }
        // An archived child is not in the list, and a deleted one is gone.
        let listed = [parent_row];
        assert_eq!(check(&listed, Some(ended())), Ok(AdoptionCheck::Idle));
        assert_eq!(check(&listed, Some(warm())), Ok(AdoptionCheck::Active));
        assert_eq!(check(&listed, Some(running())), Ok(AdoptionCheck::Active));
        assert_eq!(check(&listed, None), Ok(AdoptionCheck::Idle));

        // The list does not name a child on another machine.
        let entry = json!({"taskId": "turn-item:delegated-task:c1", "kind": "subagent"});
        for (completed, found) in [
            (Value::Null, AdoptionCheck::Active),
            (json!("2026-12-03T00:00:00.000Z"), AdoptionCheck::Idle),
        ] {
            let mut parent = parent();
            parent["subagents"] = json!([{
                "childThreadId": null, "completedAt": completed,
                "remoteChild": {"environmentId": "other", "threadId": "child"},
            }]);
            assert_eq!(
                adoption_of(json!([listing(entry.clone())]), vec![("parent", 7, parent)]).0,
                Ok(found)
            );
        }
    }

    #[test]
    fn adoption_counts_a_background_task_it_does_not_know() {
        for unknown in [
            json!({"taskId": "t1", "kind": "unheard-of"}),
            json!({"taskId": "t1"}),
            json!({"kind": "command"}),
            json!({"taskId": "", "kind": "command"}),
            json!({"taskId": "t1", "kind": "subagent", "childThreadId": 7}),
            json!("t1"),
        ] {
            let parent = projection("parent", &[], &["completed"]);
            assert_eq!(
                adoption_of(
                    json!([listing(unknown.clone())]),
                    vec![("parent", 7, parent)]
                )
                .0,
                Ok(AdoptionCheck::Active),
                "{unknown}"
            );
        }
        let parent = projection("parent", &[], &["completed"]);
        let malformed = json!([{"id": "parent", "status": "idle", "pendingBackgroundTasks": "t1"}]);
        assert!(
            adoption_of(malformed, vec![("parent", 7, parent)])
                .0
                .is_err()
        );
    }

    /// `count` threads as a server lists them, last changed the day before it started. In turn:
    /// open after several completed turns, open after a stopped turn, open with a message after
    /// the newest turn, and settled.
    fn history(count: usize) -> Vec<Value> {
        (0..count)
            .map(|n| {
                let id = format!("old-{n}");
                let (status, message, settled) = match n % 4 {
                    0 => ("completed", "10:00:00", Value::Null),
                    1 => ("interrupted", "10:00:00", Value::Null),
                    2 => ("completed", "10:00:05", Value::Null),
                    _ => ("completed", "10:00:00", json!("settled")),
                };
                json!({
                    "id": id, "status": status, "activeRunId": null, "activityRunStatus": null,
                    "latestRunId": format!("run:{id}:4"),
                    "latestRunRequestedAt": "2026-12-01T10:00:00.000Z",
                    "latestUserMessageAt": format!("2026-12-01T{message}.000Z"),
                    "settledOverride": settled, "updatedAt": "2026-12-01T23:59:59.999Z",
                })
            })
            .collect()
    }

    /// Asks a real server what a restart onto another release asks: who it is, and whether it is idle. Run it against
    /// the release that is replaced, idle and with a turn under way, and against its replacement.
    #[test]
    #[ignore = "needs ORBIT_TEST_CONN_SERVER='<address> <binary> <base dir> <start time> <idle|active>' of a running Conn Server"]
    fn adoption_identifies_and_judges_a_running_release() {
        let given = std::env::var("ORBIT_TEST_CONN_SERVER").unwrap();
        let [at, binary, base, started, expected] = given.split(' ').collect::<Vec<_>>()[..] else {
            panic!("expected an address, a binary, a base dir, a start time and a state")
        };
        let at: SocketAddrV4 = at.parse().unwrap();
        let cli = |args: &[&str]| {
            let done = std::process::Command::new(binary)
                .args(args)
                .args(["--base-dir", base])
                .output()
                .map_err(|e| e.to_string())?;
            if !done.status.success() {
                return Err("the CLI failed".into());
            }
            Ok(Zeroizing::new(String::from_utf8(done.stdout).unwrap()))
        };
        assert_eq!(answers(at), Ok(()));
        let started = started.parse().unwrap();
        let (id, found) = with_provider_session(at, &cli, |token| {
            Ok((
                session_environment(at, token)?,
                idle_for_adoption(at, token, started)?,
            ))
        })
        .unwrap();
        let named = std::fs::read_to_string(format!("{base}/userdata/environment-id")).unwrap();
        assert_eq!(id, named.trim());
        let expected = match expected {
            "idle" => AdoptionCheck::Idle,
            "active" => AdoptionCheck::Active,
            other => panic!("unknown state {other}"),
        };
        assert_eq!(found, expected);
    }

    #[test]
    fn adoption_reads_no_thread_that_is_unchanged_since_the_server_started() {
        // The server knows none of them, which would fail the check.
        let (result, reads) = adoption_of(json!(history(7_000)), vec![]);
        assert_eq!(result, Ok(AdoptionCheck::Idle));
        assert_eq!(reads, ["shell", "shell"]);
    }

    /// The decided rule of task 1213: a queue that Stop held blocks the restart only in a thread
    /// that changed since the server started. The row is that of a reordered queue, where a later
    /// message completed; it equals the row of an ordinary finished thread.
    #[test]
    fn adoption_counts_a_held_queue_only_in_a_thread_changed_since_the_start() {
        for (updated, found) in [
            ("2026-12-01T23:59:59.999Z", AdoptionCheck::Idle),
            ("2026-12-02T00:00:01.000Z", AdoptionCheck::Active),
        ] {
            let mut listed = history(1_000);
            listed[0]["updatedAt"] = json!(updated);
            let runs = ["interrupted", "interrupted", "queued", "completed"];
            let held = projection("old-0", &[("current", "stopped", 1)], &runs);
            let (result, paths) = adoption_of(json!(listed), vec![("old-0", 7, held)]);
            assert_eq!(result, Ok(found), "{updated}");
            // The list and the second look at it, or the list and that one thread.
            assert_eq!(paths.len(), 2, "{paths:?}");
            let read = paths[1] == "thread old-0";
            assert_eq!(read, found == AdoptionCheck::Active, "{paths:?}");
        }
    }

    #[test]
    fn adoption_reads_each_thread_that_can_have_live_work() {
        let task = json!([{"taskId": "toolu_1", "kind": "command"}]);
        for (name, updated, tasks) in [
            ("changed", json!("2026-12-02T00:00:01.000Z"), json!([])),
            (
                "changed at the start",
                json!("2026-12-02T00:00:00.000Z"),
                json!([]),
            ),
            ("lists work", json!("2026-12-01T00:00:00.000Z"), task),
            ("no time", Value::Null, json!([])),
            ("unreadable time", json!("yesterday"), json!([])),
        ] {
            let mut listed = history(3);
            listed.push(
                json!({"id": "one", "status": "completed", "updatedAt": updated,
                "pendingBackgroundTasks": tasks}),
            );
            for (status, found) in [
                ("ready", AdoptionCheck::Active),
                ("stopped", AdoptionCheck::Idle),
            ] {
                let one = projection("one", &[("current", status, 2)], &["completed"]);
                let (result, paths) = adoption_of(json!(listed), vec![("one", 7, one)]);
                assert_eq!(result, Ok(found), "{name} {status}");
                assert_eq!(paths[1], "thread one", "{name}");
            }
        }
    }

    #[test]
    fn adoption_reads_the_newest_window_of_a_changed_thread() {
        let listed = json!([{"id": "one", "status": "completed",
            "updatedAt": "2026-12-03T00:00:00.000Z"}]);
        for (session, run, sequence, found) in [
            ("stopped", "completed", 7, AdoptionCheck::Idle),
            ("ready", "completed", 7, AdoptionCheck::Active),
            ("stopped", "queued", 7, AdoptionCheck::Active),
            ("stopped", "completed", 8, AdoptionCheck::Inconclusive),
        ] {
            let window = projection("one", &[("current", session, 2)], &[run]);
            let (result, reads) = adoption_of(listed.clone(), vec![("one", sequence, window)]);
            assert_eq!(result, Ok(found), "{session} {run} {sequence}");
            assert_eq!(reads[1], "thread one");
        }
    }

    #[test]
    fn adoption_fails_with_a_code_that_names_no_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(at) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        drop(listener);
        assert_eq!(
            idle_for_adoption(at, "synthetic-token", chrono::Utc::now()),
            Err("conn.activity_unavailable".into())
        );
    }

    /// Background work moves the sequence while it runs. The check still finds it behind a
    /// thread whose listed work is dead.
    #[test]
    fn adoption_finds_live_background_work_while_the_sequence_moves() {
        let task = json!([{"taskId": "toolu_1", "kind": "command"}]);
        let row =
            |id: &str| json!({"id": id, "status": "completed", "pendingBackgroundTasks": task});
        let listed = json!([{"id": "plain", "status": "idle"}, row("dead"), row("other")]);
        for (status, found) in [
            ("ready", AdoptionCheck::Active),
            ("stopped", AdoptionCheck::Inconclusive),
        ] {
            let (result, paths) = adoption_of(
                listed.clone(),
                vec![
                    ("plain", 8, projection("plain", &[], &[])),
                    ("dead", 8, projection("dead", &[], &["completed"])),
                    (
                        "other",
                        8,
                        projection("other", &[("current", status, 2)], &["completed"]),
                    ),
                ],
            );
            assert_eq!(result, Ok(found), "{status}");
            assert_eq!(paths.len(), 3, "{paths:?}");
        }
    }

    #[test]
    fn a_revoke_sends_the_bearer_only_in_its_header_and_reads_the_servers_verdict() {
        let id = "34b47148-e42d-4eb9-ba80-136a207be51f".to_owned();
        assert_eq!(
            revoke_each_until(
                SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1),
                "secret",
                std::slice::from_ref(&id),
                Instant::now()
            )
            .unwrap_err(),
            "conn.revocation_failed: revoke: timed out"
        );
        let (at, seen) =
            serve_once("HTTP/1.1 200 OK\r\ncontent-length: 16\r\n\r\n{\"revoked\":true}");
        assert_eq!(revoke_each(at, "tok-1", std::slice::from_ref(&id)), Ok(()));
        let request = seen.join().unwrap();
        assert!(
            request.starts_with("POST /api/auth/clients/revoke HTTP/1.0\r\n"),
            "{request}"
        );
        assert!(request.contains("Authorization: Bearer tok-1\r\n"));
        assert!(request.ends_with(&format!("{{\"sessionId\":\"{id}\"}}")));

        let (at, _) =
            serve_once("HTTP/1.1 200 OK\r\ncontent-length: 17\r\n\r\n{\"revoked\":false}");
        assert_eq!(
            revoke_each(at, "t", std::slice::from_ref(&id)),
            Ok(()),
            "a session already gone counts as gone"
        );

        let (at, _) = serve_once("HTTP/1.1 403 Forbidden\r\ncontent-length: 2\r\n\r\n{}");
        let err = revoke_each(at, "secret-token", std::slice::from_ref(&id)).unwrap_err();
        assert!(err.starts_with("conn.revocation_failed"), "{err}");
        assert!(!err.contains("secret-token"));
    }

    #[test]
    fn a_revoke_selects_sessions_by_the_subjects_the_hub_issued() {
        let listed = json!([
            {"sessionId": "34b47148-e42d-4eb9-ba80-136a207be51f", "subject": "orbit-held-1"},
            {"sessionId": "9354dac7-fe65-445a-ab19-958ffc2c08ce", "subject": "someone-else"},
            {"sessionId": "6690253e-1e55-413e-b26f-600739fd1358"},
        ]);
        let wanted = vec!["orbit-held-1".to_owned(), "orbit-held-2".to_owned()];
        assert_eq!(
            select(listed.as_array().unwrap(), &wanted),
            Ok(vec![(
                "orbit-held-1".into(),
                "34b47148-e42d-4eb9-ba80-136a207be51f".into()
            )])
        );
        assert!(subject("orbit-held-1"));
        assert!(!subject("-x") && !subject("A") && !subject(""));
    }

    #[test]
    fn shell_turn_activity_distinguishes_idle_active_and_fail_closed_errors() {
        // Empty threads or all terminal statuses -> Idle.
        assert_eq!(
            parse_shell_turn_activity(200, r#"{"threads":[]}"#),
            Ok(TurnActivity::Idle)
        );
        assert_eq!(
            parse_shell_turn_activity(
                200,
                r#"{"threads":[
                    {"id":"t1","status":"idle","activeRunId":null,"activityRunStatus":null,"pendingRuntimeRequest":null,"openRequests":[],"pendingBackgroundTasks":[],"blockedOnThreadWait":false},
                    {"id":"t2","status":"completed","activeRunId":null,"pendingBackgroundTasks":null,"blockedOnThreadWait":null},
                    {"id":"third","status":"interrupted"},
                    {"id":"t4","status":"failed"},
                    {"id":"t5","status":"cancelled"},
                    {"id":"t6","status":"rolled_back"}
                ],"archivedThreads":[{"id":"a1","status":"completed"}]}"#
            ),
            Ok(TurnActivity::Idle)
        );

        // Running / waiting / queued / activeRunId / pendingRuntimeRequest / openRequests /
        // pendingBackgroundTasks / blockedOnThreadWait -> Active.
        assert_eq!(
            parse_shell_turn_activity(
                200,
                r#"{"threads":[
                    {"id":"t1","status":"running","activeRunId":"run-1"},
                    {"id":"t2","status":"idle","activeRunId":"run-2"},
                    {"id":"third","status":"idle","pendingRuntimeRequest":{"id":"req-1"}},
                    {"id":"t4","status":"completed","openRequests":[{"id":"req-2"}]},
                    {"id":"t5","status":"waiting"},
                    {"id":"t6","status":"completed","activeRunId":null,"pendingBackgroundTasks":[{"id":"bg-1","status":"running"}]},
                    {"id":"t7","status":"idle","activeRunId":null,"blockedOnThreadWait":true},
                    {"id":"t8","status":"completed"}
                ]}"#
            ),
            Ok(TurnActivity::Active(7))
        );

        // Malformed pendingBackgroundTasks or blockedOnThreadWait fails closed (Err).
        assert!(
            parse_shell_turn_activity(
                200,
                r#"{"threads":[{"id":"t1","status":"idle","pendingBackgroundTasks":"not-array"}]}"#
            )
            .is_err()
        );
        assert!(
            parse_shell_turn_activity(
                200,
                r#"{"threads":[{"id":"t1","status":"idle","blockedOnThreadWait":"yes"}]}"#
            )
            .is_err()
        );

        // Unknown future status fails closed by counting as active.
        assert_eq!(
            parse_shell_turn_activity(200, r#"{"threads":[{"id":"t1","status":"streaming"}]}"#),
            Ok(TurnActivity::Active(1))
        );

        // Non-200, malformed JSON, missing threads, or missing status -> Err (fail-closed).
        assert!(parse_shell_turn_activity(500, r#"{"threads":[]}"#).is_err());
        assert!(parse_shell_turn_activity(200, "not json").is_err());
        assert!(parse_shell_turn_activity(200, r#"{}"#).is_err());
        assert!(parse_shell_turn_activity(200, r#"{"threads":[{"id":"t1"}]}"#).is_err());
        assert!(
            parse_shell_turn_activity(200, r#"{"threads":[],"archivedThreads":"bad"}"#).is_err()
        );
    }

    #[test]
    fn active_turns_sends_orchestration_protocol_header_and_bearer_without_leaking_token() {
        let (at, seen) = serve_once(
            "HTTP/1.1 200 OK\r\ncontent-length: 58\r\n\r\n{\"threads\":[{\"id\":\"t1\",\"status\":\"running\",\"activeRunId\":\"r1\"}]}",
        );
        assert_eq!(
            active_turns(at, "secret-probe-tok"),
            Ok(TurnActivity::Active(1))
        );
        let request = seen.join().unwrap();
        assert!(
            request.starts_with(&format!("GET {ORCHESTRATION_SHELL_PATH} HTTP/1.0\r\n")),
            "{request}"
        );
        assert!(request.contains("Authorization: Bearer secret-probe-tok\r\n"));
        assert!(request.contains("X-Conn-Orchestration-Protocol: 2\r\n"));

        let (at, _) = serve_once("HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n");
        let err = active_turns(at, "secret-probe-tok").unwrap_err();
        assert!(err.starts_with("conn.turn_probe:"), "{err}");
        assert!(!err.contains("secret-probe-tok"), "{err}");
    }

    #[test]
    fn deferred_conn_server_sweep_empty_is_noop() {
        let deferred = DeferredConnServerSet::default();
        let mut probed = 0usize;
        let mut pruned = 0usize;
        let did_prune = sweep_deferred_conn_servers_with(
            &deferred,
            || false,
            |_, _| {
                probed += 1;
                DeferredSweepStep::Restarted
            },
            || pruned += 1,
        );
        assert!(!did_prune);
        assert_eq!(probed, 0);
        assert_eq!(pruned, 0);
        assert!(deferred.is_empty());
    }

    #[test]
    fn deferred_conn_server_sweep_keeps_busy_and_prunes_once_drained() {
        let deferred = DeferredConnServerSet::default();
        deferred.insert("orbit-dev", "instance-10");
        deferred.insert("orbit-dev", "instance-20");
        assert_eq!(deferred.len(), 2);

        // Tick 1: instance-10 is idle and swaps, instance-20 is still mid-turn -> no prune yet.
        let mut pruned = 0usize;
        let did_prune = sweep_deferred_conn_servers_with(
            &deferred,
            || false,
            |_, name| {
                if name == "instance-10" {
                    DeferredSweepStep::Restarted
                } else {
                    DeferredSweepStep::KeepDeferred
                }
            },
            || pruned += 1,
        );
        assert!(!did_prune);
        assert_eq!(pruned, 0);
        assert_eq!(
            deferred.snapshot(),
            vec![("orbit-dev".to_owned(), "instance-20".to_owned())]
        );

        // Tick 2: instance-20 finishes its turn and swaps -> set transitions to empty -> prune runs.
        let did_prune = sweep_deferred_conn_servers_with(
            &deferred,
            || false,
            |project, name| {
                assert_eq!(project, "orbit-dev");
                assert_eq!(name, "instance-20");
                DeferredSweepStep::Restarted
            },
            || pruned += 1,
        );
        assert!(did_prune);
        assert_eq!(pruned, 1);
        assert!(deferred.is_empty());
    }

    #[test]
    fn deferred_conn_server_sweep_removes_stopped_and_already_updated_containers_and_prunes() {
        let deferred = DeferredConnServerSet::default();
        deferred.insert("orbit-dev", "instance-1");
        deferred.insert("orbit-dev", "instance-2");

        let mut pruned = 0usize;
        let did_prune = sweep_deferred_conn_servers_with(
            &deferred,
            || false,
            |_, name| match name {
                "instance-1" => DeferredSweepStep::NotRunning,
                "instance-2" => DeferredSweepStep::UpToDate,
                _ => unreachable!(),
            },
            || pruned += 1,
        );
        assert!(did_prune);
        assert_eq!(pruned, 1);
        assert!(deferred.is_empty());
    }

    #[test]
    fn deferred_conn_server_sweep_honors_shutdown_without_pruning() {
        let deferred = DeferredConnServerSet::default();
        deferred.insert("orbit-dev", "instance-1");
        deferred.insert("orbit-dev", "instance-2");

        let mut seen = Vec::new();
        let mut pruned = 0usize;
        let stop = std::cell::Cell::new(false);
        let did_prune = sweep_deferred_conn_servers_with(
            &deferred,
            || stop.get(),
            |_, name| {
                seen.push(name.to_owned());
                stop.set(true);
                DeferredSweepStep::Restarted
            },
            || pruned += 1,
        );
        assert!(!did_prune);
        assert_eq!(seen, vec!["instance-1"]);
        assert_eq!(pruned, 0);
        assert_eq!(
            deferred.snapshot(),
            vec![("orbit-dev".to_owned(), "instance-2".to_owned())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_conn_server_loop_does_zero_work_when_empty_and_cancels_on_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let deferred = Arc::new(DeferredConnServerSet::default());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let sweeps = Arc::new(AtomicUsize::new(0));
        let prunes = Arc::new(AtomicUsize::new(0));

        let loop_deferred = Arc::clone(&deferred);
        let loop_sweeps = Arc::clone(&sweeps);
        let loop_prunes = Arc::clone(&prunes);
        let handle = tokio::spawn(run_deferred_conn_server_sweep_with(
            Arc::clone(&deferred),
            DEFERRED_CONN_SERVER_SWEEP_INTERVAL,
            shutdown_rx,
            move || {
                let d = Arc::clone(&loop_deferred);
                let s = Arc::clone(&loop_sweeps);
                let p = Arc::clone(&loop_prunes);
                async move {
                    let tick = s.fetch_add(1, Ordering::SeqCst) + 1;
                    sweep_deferred_conn_servers_with(
                        &d,
                        || false,
                        |_, _| {
                            if tick == 1 {
                                DeferredSweepStep::KeepDeferred
                            } else {
                                DeferredSweepStep::Restarted
                            }
                        },
                        || {
                            p.fetch_add(1, Ordering::SeqCst);
                        },
                    );
                }
            },
        ));

        // While empty, hours of virtual time pass with zero sweeps.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(sweeps.load(Ordering::SeqCst), 0);

        // Defer a container: first sweep runs at +30s (busy -> stays deferred),
        // second sweep runs at +60s (idle -> swaps, empties set, and prunes).
        deferred.insert("orbit-dev", "instance-42");
        tokio::task::yield_now().await;
        tokio::time::advance(DEFERRED_CONN_SERVER_SWEEP_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(sweeps.load(Ordering::SeqCst), 1);
        assert_eq!(prunes.load(Ordering::SeqCst), 0);
        assert!(!deferred.is_empty());

        tokio::time::advance(DEFERRED_CONN_SERVER_SWEEP_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(sweeps.load(Ordering::SeqCst), 2);
        assert_eq!(prunes.load(Ordering::SeqCst), 1);
        assert!(deferred.is_empty());

        // Once empty again, another hour passes with zero additional sweeps.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(sweeps.load(Ordering::SeqCst), 2);

        // Shutdown exits cleanly and promptly even while parked.
        let _ = shutdown_tx.send(true);
        handle.await.expect("sweep task exits cleanly on shutdown");
    }
}
