//! The Conn Server of a development Instance, as Orbit's `instance.t3` step and its guest session calls run it.
//!
//! - `instance.create`'s `conn` phase ([`start`]): the pinned server in the container under `/opt/conn-server/<version>`
//!   (`current` links it), its unit `conn-server.service` run by `agent` on the container's loopback port 3773 with a state
//!   folder of the Instance's own, the proxy device `conn` that publishes it on the node's private address at the port the
//!   Gateway reserved, and the workspace added as its project once. Answers the server's environment id.
//! - Before a copy's first start ([`prepare_copy`]): the copy's own proxy port and unit. The seed holds its default's, and
//!   two proxies on one port would stop the copy's start.
//! - `conn.session_issue` ([`session_issue`]): one session that lasts until revoked, through the server's own CLI as
//!   `agent`. Its token leaves the node only sealed to the key the order names.
//! - `conn.session_revoke` ([`session_revoke`]): revokes the sessions under the given subjects through the server's HTTP API, which closes their open
//!   sockets at once (a revoke by the CLI reaches them only at the server's 30-second check). The agent asks with a
//!   five-minute session it issues for this call and ends it after.
//!
//! The node reaches the server through the proxy device, over plain HTTP on its own address. No token goes into a command
//! line, a file or an error.

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::incus::{self, exec, push_file, push_node_file};
use super::{as_agent, container_name, parse, project, pull_file};
use crate::executor::Context;
use crate::executor::roles::{self, pins};

/// The server's port inside the container, on loopback only.
pub const PORT: u16 = 3773;
/// The Incus proxy device that publishes the server on the node.
pub const DEVICE: &str = "conn";
pub(crate) const UNIT: &str = "conn-server.service";
const UNIT_PATH: &str = "/etc/systemd/system/conn-server.service";
const ROOT: &str = "/opt/conn-server";
const BINARY: &str = "/opt/conn-server/current/conn-server";
const HOME: &str = "/home/agent";
/// The scopes of the session that revokes others: the server asks `access:write` for a revoke.
const REVOKER_SCOPES: [&str; 2] = ["access:read", "access:write"];
/// The longest answer read from the server.
const MAX_ANSWER: u64 = 1024 * 1024;

/// The folder that holds each Instance's state folder and project mark.
pub(super) const STATE_PARENT: &str = "/home/agent/.conn";

/// The Instance's own state folder: a copy starts with an empty one, so it gets its own environment id.
fn state_dir(id: u64) -> String {
    format!("{STATE_PARENT}/instance-{id}")
}

fn project_mark(id: u64) -> String {
    format!("{STATE_PARENT}/instance-{id}.project")
}

/// Whether `name` in [`STATE_PARENT`] is the state folder or project mark of an Instance other than `id`. Another
/// Instance's state holds the sessions its server issued.
pub(super) fn foreign_state(name: &str, id: u64) -> bool {
    name.strip_prefix("instance-")
        .map(|rest| rest.strip_suffix(".project").unwrap_or(rest))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n != id)
}

/// What the Gateway sends for the Instance's server.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conn {
    /// The node's private address the proxy listens on.
    pub listen: Ipv4Addr,
    /// The node port the Gateway reserved for the Instance.
    pub port: u16,
    /// The server's label, `<instance>.<project slug>`.
    pub label: String,
    /// The title of the workspace's project.
    pub title: String,
}

impl Conn {
    pub fn check(&self) -> Result<(), String> {
        if self.port < 1024 {
            return Err("params.conn.port must be 1024 or higher".into());
        }
        if !label(&self.label) {
            return Err("params.conn.label is not <instance>.<project>".into());
        }
        if !text(&self.title) {
            return Err("params.conn.title is not a title".into());
        }
        Ok(())
    }

    fn address(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.listen, self.port)
    }

    fn device(&self) -> Value {
        json!({"type": "proxy", "bind": "host", "listen": format!("tcp:{}", self.address()),
            "connect": format!("tcp:127.0.0.1:{PORT}")})
    }
}

/// A label of lowercase letters, digits, dots and inner hyphens.
fn label(l: &str) -> bool {
    (1..=127).contains(&l.len())
        && !l.starts_with(['-', '.'])
        && l.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-".contains(&c))
}

/// A short text the server's CLI takes as one value: no control character and no leading `-`.
fn text(t: &str) -> bool {
    (1..=200).contains(&t.len()) && !t.starts_with('-') && !t.chars().any(char::is_control)
}

/// A session id the server gives: a UUID.
fn session_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

/// The unit that runs the server as `agent`.
pub fn unit(id: u64, conn: &Conn) -> String {
    format!(
        "# Managed by Orbit.\n[Unit]\nDescription=Conn Server\nAfter=network.target\n\n\
         [Service]\nUser=agent\nEnvironment=HOME={HOME}\nWorkingDirectory={workspace}\n\
         ExecStart={BINARY} serve --host 127.0.0.1 --port {PORT} --base-dir {state} --label {label} --no-browser\n\
         Restart=always\nRestartSec=2\n\n[Install]\nWantedBy=multi-user.target\n",
        workspace = super::WORKSPACE,
        state = state_dir(id),
        label = conn.label,
    )
}

/// Before a copy's first start: its own unit and proxy port in place of its seed's.
pub fn prepare_copy(project: &str, name: &str, id: u64, conn: &Conn) -> Result<(), String> {
    push_file(
        project,
        name,
        UNIT_PATH,
        0,
        0,
        "0644",
        unit(id, conn).as_bytes(),
    )?;
    publish(project, name, conn)
}

/// The proxy device `conn` at `conn`'s node address and port: a copy's or a moved container's own.
pub fn publish(project: &str, name: &str, conn: &Conn) -> Result<(), String> {
    let config: std::collections::BTreeMap<String, String> =
        serde_json::from_value(conn.device()).map_err(|e| e.to_string())?;
    orbit_incus::device_ensure(
        &json!({"project": project, "instance": name, "device": DEVICE,
        "state": "present", "config": config, "timeout_ms": 30_000}),
    )
    .map(drop)
    .map_err(incus::incus_error)
}

/// The `conn` phase: the server installed, running and published, and the workspace its project. `source` is the default
/// a copy came from, whose state folder the copy does not use. Answers `{environment_id, version}`.
pub fn start(
    ctx: &Context,
    project: &str,
    name: &str,
    id: u64,
    source: Option<u64>,
    conn: &Conn,
) -> Result<Value, String> {
    install(ctx, project, name)?;
    let wanted = unit(id, conn);
    let changed = pull_file(project, name, UNIT_PATH)?.as_deref() != Some(wanted.as_str());
    if changed {
        push_file(project, name, UNIT_PATH, 0, 0, "0644", wanted.as_bytes())?;
    }
    exec(project, name, 30, &["systemctl", "daemon-reload"])?;
    exec(project, name, 30, &["systemctl", "enable", "--quiet", UNIT])?;
    let verb = if changed { "restart" } else { "start" };
    exec(project, name, 60, &["systemctl", verb, UNIT])?;
    publish(project, name, conn)?;
    let environment = ready(conn.address(), Duration::from_secs(60))?;
    if let Some(src) = source.filter(|s| *s != id) {
        exec(project, name, 60, &["rm", "-rf", "--", &state_dir(src)])?;
        exec(project, name, 30, &["rm", "-f", "--", &project_mark(src)])?;
    }
    if pull_file(project, name, &project_mark(id))?.is_none() {
        let state = state_dir(id);
        as_agent(
            project,
            name,
            HOME,
            60,
            &[],
            &[
                BINARY,
                "project",
                "add",
                super::WORKSPACE,
                "--title",
                &conn.title,
                "--base-dir",
                &state,
            ],
        )
        .map_err(|e| format!("conn.project_failed: {e}"))?;
        push_file(
            project,
            name,
            &project_mark(id),
            super::AGENT_UID,
            super::AGENT_UID,
            "0600",
            b"1\n",
        )?;
    }
    Ok(json!({"environment_id": environment, "version": pins::CONN_SERVER_VERSION}))
}

/// What [`refresh_proxy`] did to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProxyRefresh {
    /// The server does not run.
    NotRunning,
    /// The server already has the manager's `NO_PROXY` / `no_proxy`.
    Current,
    /// The server had a stale value and nothing else ran in its unit: restarted.
    Restarted,
    /// The server had a stale value, but a session's tool or terminal runs in its unit: a restart would kill it.
    Deferred,
}

/// What [`PROBE`] read from the running server.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Probe {
    /// The server's own `NO_PROXY` and `no_proxy`.
    pub env: ProxyEnv,
    /// The processes in the server's unit besides the server: what Conn sessions run.
    pub others: usize,
}

/// A `NO_PROXY` / `no_proxy` pair, as a process or systemd's manager environment holds it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ProxyEnv {
    pub upper: Option<String>,
    pub lower: Option<String>,
}

impl ProxyEnv {
    /// The pair from `NAME=value` lines (`systemctl show-environment`, or `/proc/<pid>/environ` split on NUL).
    pub(crate) fn from_lines(text: &str) -> Self {
        let mut env = Self::default();
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("NO_PROXY=") {
                env.upper = Some(v.to_owned());
            } else if let Some(v) = line.strip_prefix("no_proxy=") {
                env.lower = Some(v.to_owned());
            }
        }
        env
    }
}

/// Takes the unit as `$1`. Reads the running server's main pid, the count of other processes in its unit, and its own `NO_PROXY` /
/// `no_proxy`. Prints nothing when the server does not run. It prints only those two variables of the server's
/// environment.
const PROBE: &str = r#"pid=$(systemctl show -p MainPID --value -- "$1") || exit 1
[ "${pid:-0}" -gt 0 ] || exit 0
cg=$(systemctl show -p ControlGroup --value -- "$1") || exit 1
procs=$(cat "/sys/fs/cgroup$cg/cgroup.procs") || exit 1
echo "others=$(printf '%s\n' "$procs" | grep -cvx -- "$pid")"
tr '\0' '\n' < "/proc/$pid/environ" | grep -E '^(NO_PROXY|no_proxy)=' || true
"#;

/// Parses [`PROBE`]'s output: `None` when the server does not run.
pub(crate) fn parse_probe(out: &str) -> Result<Option<Probe>, String> {
    if out.trim().is_empty() {
        return Ok(None);
    }
    let others = out
        .lines()
        .find_map(|l| l.strip_prefix("others="))
        .and_then(|n| n.trim().parse::<usize>().ok())
        .ok_or_else(|| format!("conn.probe_unreadable: no process count for {UNIT}"))?;
    Ok(Some(Probe {
        env: ProxyEnv::from_lines(out),
        others,
    }))
}

/// [`refresh_proxy`] over its reads and its restart, for tests.
pub(crate) fn refresh_proxy_with(
    probe: impl FnOnce() -> Result<Option<Probe>, String>,
    show_environment: impl FnOnce() -> Result<String, String>,
    restart: impl FnOnce() -> Result<(), String>,
) -> Result<ProxyRefresh, String> {
    let Some(probe) = probe()? else {
        return Ok(ProxyRefresh::NotRunning);
    };
    if probe.env == ProxyEnv::from_lines(&show_environment()?) {
        return Ok(ProxyRefresh::Current);
    }
    if probe.others > 0 {
        return Ok(ProxyRefresh::Deferred);
    }
    restart()?;
    Ok(ProxyRefresh::Restarted)
}

/// Brings the running server to systemd's manager `NO_PROXY` / `no_proxy`. The server reads its environment once at
/// start, and every session's tools, terminals and agents start from it, so an attachment that changes the bypass
/// reaches them only after a restart. A restart ends everything in the unit, so it waits while a session runs anything
/// there: it records the deferral in `deferrals` ([`record_deferral`]), the role check reports it as drift, and the
/// next converge, attach or wake retries it. Call it after the manager environment is current.
pub(crate) fn refresh_proxy(
    deferrals: &str,
    project: &str,
    name: &str,
) -> Result<ProxyRefresh, String> {
    let outcome = refresh_proxy_with(
        || parse_probe(&exec(project, name, 30, &["sh", "-c", PROBE, "sh", UNIT])?),
        || exec(project, name, 30, &["systemctl", "show-environment"]),
        || exec(project, name, 60, &["systemctl", "try-restart", "--", UNIT]).map(drop),
    )?;
    record_deferral(deferrals, project, name, outcome)?;
    match outcome {
        ProxyRefresh::Restarted => {
            tracing::info!(container = %name, "conn-server restarted for its new NO_PROXY");
        }
        ProxyRefresh::Deferred => {
            tracing::info!(
                container = %name,
                "conn-server NO_PROXY is stale; restart deferred while a session runs in it"
            );
        }
        ProxyRefresh::NotRunning | ProxyRefresh::Current => {}
    }
    Ok(outcome)
}

/// The deferral record of `name` in `project`: an empty file under `deferrals` (`<state>/conn-deferred`).
fn deferral_path(deferrals: &str, project: &str, name: &str) -> std::path::PathBuf {
    std::path::Path::new(deferrals).join(project).join(name)
}

/// Records what [`refresh_proxy`] did: a [`ProxyRefresh::Deferred`] restart stays recorded until a later refresh finds
/// the server current, restarts it, or finds it stopped (it reads the manager's value when it starts). Orbit records
/// the same deferral and drops its roles digest, so the next converge retries.
pub(crate) fn record_deferral(
    deferrals: &str,
    project: &str,
    name: &str,
    outcome: ProxyRefresh,
) -> Result<(), String> {
    let path = deferral_path(deferrals, project, name);
    if outcome == ProxyRefresh::Deferred {
        let parent = path.parent().expect("a deferral path has a parent");
        std::fs::create_dir_all(parent).map_err(|e| format!("record {}: {e}", parent.display()))?;
        return std::fs::write(&path, b"").map_err(|e| format!("record {}: {e}", path.display()));
    }
    forget(&path)
}

fn forget(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("forget {}: {e}", path.display())),
    }
}

/// The containers of `project` whose Conn Server restart is deferred, by name.
pub(crate) fn deferred(deferrals: &str, project: &str) -> std::collections::BTreeSet<String> {
    std::fs::read_dir(std::path::Path::new(deferrals).join(project))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect()
}

/// Forgets the deferrals of containers in `project` that do not run now: a removed container has no server, and a
/// stopped one reads the manager's current value when it starts.
pub(crate) fn forget_deferrals_except(
    deferrals: &str,
    project: &str,
    running: &std::collections::BTreeSet<&str>,
) -> Result<(), String> {
    for name in deferred(deferrals, project) {
        if !running.contains(name.as_str()) {
            forget(&deferral_path(deferrals, project, &name))?;
        }
    }
    Ok(())
}

/// The pinned server in the container: unpacked once per version from the node's cached release, `current` pointing at
/// it.
fn install(ctx: &Context, project: &str, name: &str) -> Result<(), String> {
    let version = pins::CONN_SERVER_VERSION;
    let present = exec(
        project,
        name,
        15,
        &["test", "-x", &format!("{ROOT}/{version}/conn-server")],
    )
    .is_ok();
    if !present {
        let cached = format!(
            "{}/conn-server/{}.tar.gz",
            ctx.roles.cache(),
            pins::CONN_SERVER.sha256
        );
        roles::runner::run(&[roles::fetch(&pins::CONN_SERVER, cached.clone())])
            .map_err(|e| format!("conn.server_unavailable: {e}"))?;
        push_node_file(
            project,
            name,
            &cached,
            "/tmp/conn-server.tar.gz",
            (0, 0, "0600"),
        )?;
        exec(
            project,
            name,
            180,
            &[
                "sh",
                "-ec",
                "rm -rf \"$1/.stage\"; mkdir -p \"$1/.stage\"; \
                tar -xzf /tmp/conn-server.tar.gz -C \"$1/.stage\" --strip-components=1 --no-same-owner; \
                rm -f /tmp/conn-server.tar.gz; chmod -R go-w \"$1/.stage\"; mv -T \"$1/.stage\" \"$1/$2\"",
                "sh",
                ROOT,
                version,
            ],
        )?;
    }
    exec(
        project,
        name,
        15,
        &[
            "sh",
            "-ec",
            "ln -sfn \"$2\" \"$1/current.new\"; mv -T \"$1/current.new\" \"$1/current\"",
            "sh",
            ROOT,
            version,
        ],
    )?;
    Ok(())
}

/// Waits until the server answers its environment document through the proxy; answers its environment id.
fn ready(at: SocketAddrV4, within: Duration) -> Result<String, String> {
    let deadline = Instant::now() + within;
    loop {
        let answer = http(at, "GET", "/.well-known/t3/environment", None, None);
        if let Ok((200, body)) = &answer {
            let doc: Value =
                serde_json::from_str(body).map_err(|e| format!("conn.unready: {e}"))?;
            return doc["environmentId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .map(str::to_owned)
                .ok_or_else(|| "conn.unready: the server named no environment".into());
        }
        if Instant::now() >= deadline {
            let why = match answer {
                Ok((status, _)) => format!("status {status}"),
                Err(e) => e,
            };
            return Err(format!(
                "conn.unready: the server did not answer within {}s: {why}",
                within.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// One HTTP/1.0 request to the server through its proxy; answers the status and the body. A bearer goes only into the
/// request's header.
fn http(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let mut stream = TcpStream::connect_timeout(&at.into(), Duration::from_secs(5))
        .map_err(|e| format!("connect {at}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(15))))
        .map_err(|e| e.to_string())?;
    let mut request = Zeroizing::new(format!(
        "{method} {path} HTTP/1.0\r\nHost: {at}\r\nAccept: application/json\r\n"
    ));
    if let Some(token) = bearer {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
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
        .take(MAX_ANSWER)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read from {at}: {e}"))?;
    parse_answer(&raw)
}

/// The status and body of a raw HTTP answer; a chunked body is joined.
fn parse_answer(raw: &[u8]) -> Result<(u16, String), String> {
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

/// The server's CLI as `agent` on the Instance's state folder. Its answer may hold a token: it stays in memory.
fn cli(project: &str, name: &str, id: u64, args: &[&str]) -> Result<Zeroizing<String>, String> {
    let state = state_dir(id);
    let mut argv = vec![BINARY];
    argv.extend_from_slice(args);
    argv.extend(["--base-dir", state.as_str()]);
    as_agent(project, name, HOME, 30, &[], &argv)
        .map(Zeroizing::new)
        // The CLI writes no token to standard error; the label names only the call.
        .map_err(|e| {
            format!(
                "conn-server {}: {}",
                args.iter().take(3).copied().collect::<Vec<_>>().join(" "),
                e
            )
        })
}

/// The container, refused unless it runs: a frozen or stopped Instance serves no session.
fn running(ctx: &Context, id: u64) -> Result<Option<(String, String)>, String> {
    let project = project(&ctx.roles);
    let name = container_name(id);
    match incus::instance(&project, &name)? {
        None => Ok(None),
        Some(found) if found.status == "Running" => Ok(Some((project, name))),
        Some(found) => Err(format!(
            "conn.environment_asleep: instance {id} is {}; wake it first",
            found.status.to_lowercase()
        )),
    }
}

/// Revokes, by the CLI, a session an earlier run issued under `subject` and never handed out.
fn drop_subject(project: &str, name: &str, id: u64, subject: &str) -> Result<(), String> {
    let list = cli(project, name, id, &["auth", "session", "list", "--json"])?;
    let sessions: Vec<Value> =
        serde_json::from_str(&list).map_err(|e| format!("conn.session_failed: list: {e}"))?;
    for s in sessions
        .iter()
        .filter(|s| s["subject"].as_str() == Some(subject))
    {
        let sid = s["sessionId"]
            .as_str()
            .filter(|i| session_id(i))
            .ok_or("conn.session_failed: a listed session has no id")?;
        cli(project, name, id, &["auth", "session", "revoke", sid])?;
    }
    Ok(())
}

/// A session the server issued: its id and token.
struct Issued {
    id: String,
    token: Zeroizing<String>,
}

fn issue(project: &str, name: &str, id: u64, args: &[&str]) -> Result<Issued, String> {
    let mut argv = vec!["auth", "session", "issue"];
    argv.extend_from_slice(args);
    argv.push("--json");
    let answer = cli(project, name, id, &argv)?;
    let doc: Value = serde_json::from_str(&answer)
        .map_err(|_| "conn.session_failed: the server's answer is not JSON")?;
    let sid = doc["sessionId"].as_str().filter(|i| session_id(i));
    let token = doc["token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() <= 4096 && !t.chars().any(char::is_control));
    match (sid, token) {
        (Some(sid), Some(token)) => Ok(Issued {
            id: sid.to_owned(),
            token: Zeroizing::new(token.to_owned()),
        }),
        _ => Err("conn.session_failed: the server answered no session".into()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueParams {
    instance_id: u64,
    /// The session's subject, one per held session, so a resent order never leaves two.
    subject: String,
    /// The client label the server shows, such as `mac via Orbit`.
    label: String,
    /// The X25519 key the token is sealed to.
    seal_to: String,
}

/// `conn.session_issue`: a session that lasts until revoked, with the server's default scopes. A session an earlier run
/// left under the same subject goes first. Answers `{session_id, sealed}`, `sealed` holding `{"token"}`.
pub fn session_issue(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: IssueParams = parse(params)?;
    if !subject(&p.subject) || !text(&p.label) || !orbit_proto::seal::contributory(&p.seal_to) {
        return Err("params: subject, label or seal_to is not valid".into());
    }
    let (project, name) = running(ctx, p.instance_id)?.ok_or_else(|| {
        format!(
            "conn.environment_missing: instance {} has no container",
            p.instance_id
        )
    })?;
    drop_subject(&project, &name, p.instance_id, &p.subject)?;
    let issued = issue(
        &project,
        &name,
        p.instance_id,
        &[
            "--label",
            &p.label,
            "--subject",
            &p.subject,
            "--ttl",
            "until-revoked",
        ],
    )?;
    let plain = Zeroizing::new(json!({"token": issued.token.as_str()}).to_string());
    let sealed = orbit_proto::seal::seal(&p.seal_to, plain.as_bytes())
        .map_err(|e| format!("conn.session_failed: seal: {e}"))?;
    Ok(json!({"session_id": issued.id, "sealed": sealed}))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeParams {
    instance_id: u64,
    /// The subjects of the sessions to revoke: the Gateway knows each held session by the subject it issued it under, also
    /// when the issue's answer was lost.
    subjects: Vec<String>,
}

/// A session subject the Gateway gives: lowercase letters, digits and inner hyphens.
fn subject(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// `conn.session_revoke`: every session under the subjects revoked through the server's HTTP API, which closes its
/// sockets at once. A container that is gone holds none. Answers `{revoked, absent}`: the subjects whose sessions the
/// server revoked, and those it held none of.
pub fn session_revoke(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: RevokeParams = parse(params)?;
    if p.subjects.is_empty() || p.subjects.len() > 256 || !p.subjects.iter().all(|s| subject(s)) {
        return Err("params.subjects must be 1 to 256 session subjects".into());
    }
    let Some((project, name)) = running(ctx, p.instance_id)? else {
        return Ok(json!({"revoked": [], "absent": p.subjects}));
    };
    let list = cli(
        &project,
        &name,
        p.instance_id,
        &["auth", "session", "list", "--json"],
    )?;
    let sessions: Vec<Value> =
        serde_json::from_str(&list).map_err(|e| format!("conn.revocation_failed: list: {e}"))?;
    let targets = select(&sessions, &p.subjects)?;
    if targets.is_empty() {
        return Ok(json!({"revoked": [], "absent": p.subjects}));
    }
    let at = published(&project, &name)?;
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
    let revoker = issue(&project, &name, p.instance_id, &args)?;
    let ids: Vec<String> = targets.iter().map(|(_, id)| id.clone()).collect();
    let outcome = revoke_each(at, &revoker.token, &ids);
    // The revoker ends with the call, whatever the revokes did; a failed logout leaves it to its five minutes.
    if http(at, "POST", "/api/auth/logout", Some(&revoker.token), None).map(|(s, _)| s) != Ok(200) {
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
            .ok_or("conn.revocation_failed: a listed session has no id")?;
        out.push((sub.to_owned(), id.to_owned()));
    }
    Ok(out)
}

/// Revokes each session; an id the server no longer holds counts as gone.
fn revoke_each(at: SocketAddrV4, token: &str, ids: &[String]) -> Result<(), String> {
    for id in ids {
        let body = json!({"sessionId": id}).to_string();
        let (status, answer) = http(
            at,
            "POST",
            "/api/auth/clients/revoke",
            Some(token),
            Some(&body),
        )
        .map_err(|e| format!("conn.revocation_failed: {e}"))?;
        let doc: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
        if status != 200 || doc["revoked"].as_bool().is_none() {
            return Err(format!(
                "conn.revocation_failed: the server answered {status} for session {id}"
            ));
        }
    }
    Ok(())
}

/// Where the container's proxy device publishes the server on the node.
fn published(project: &str, name: &str) -> Result<SocketAddrV4, String> {
    let read = incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    read["expanded_devices"][DEVICE]["listen"]
        .as_str()
        .and_then(|l| l.strip_prefix("tcp:"))
        .and_then(|l| l.parse().ok())
        .ok_or_else(|| format!("conn.environment_missing: {name} publishes no Conn Server"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Conn {
        Conn {
            listen: Ipv4Addr::new(10, 44, 0, 10),
            port: 4801,
            label: "feature.shop".into(),
            title: "Shop".into(),
        }
    }

    const MANAGER: &str =
        "PATH=/usr/bin\nNO_PROXY=localhost,10.44.0.9\nno_proxy=localhost,10.44.0.9\n";

    fn probe(no_proxy: &str, others: usize) -> Probe {
        Probe {
            env: ProxyEnv {
                upper: Some(no_proxy.into()),
                lower: Some(no_proxy.into()),
            },
            others,
        }
    }

    #[test]
    fn a_stale_idle_conn_server_restarts_with_the_managers_no_proxy() {
        let mut restarted = false;
        let outcome = refresh_proxy_with(
            || Ok(Some(probe("localhost", 0))),
            || Ok(MANAGER.into()),
            || {
                restarted = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome, ProxyRefresh::Restarted);
        assert!(restarted);
    }

    #[test]
    fn a_stale_conn_server_waits_while_a_session_runs_in_it() {
        let outcome = refresh_proxy_with(
            || Ok(Some(probe("localhost", 2))),
            || Ok(MANAGER.into()),
            || panic!("a restart would end the session's processes"),
        )
        .unwrap();
        assert_eq!(outcome, ProxyRefresh::Deferred);
    }

    #[test]
    fn a_current_or_stopped_conn_server_is_left_alone() {
        let current = refresh_proxy_with(
            || Ok(Some(probe("localhost,10.44.0.9", 0))),
            || Ok(MANAGER.into()),
            || panic!("the server is current"),
        );
        assert_eq!(current, Ok(ProxyRefresh::Current));
        let stopped = refresh_proxy_with(
            || Ok(None),
            || panic!("nothing to compare"),
            || panic!("the server does not run"),
        );
        assert_eq!(stopped, Ok(ProxyRefresh::NotRunning));
    }

    #[test]
    fn a_conn_server_without_the_lowercase_variable_is_stale() {
        let outcome = refresh_proxy_with(
            || {
                Ok(Some(Probe {
                    env: ProxyEnv {
                        upper: Some("localhost,10.44.0.9".into()),
                        lower: None,
                    },
                    others: 0,
                }))
            },
            || Ok(MANAGER.into()),
            || Ok(()),
        );
        assert_eq!(outcome, Ok(ProxyRefresh::Restarted));
    }

    #[test]
    fn a_deferred_restart_stays_recorded_until_the_server_is_current_restarted_or_stopped() {
        let dir = std::env::temp_dir().join(format!("conn-deferred-{}", uuid::Uuid::new_v4()));
        let dir = dir.to_str().unwrap();
        record_deferral(dir, "orbit", "instance-7", ProxyRefresh::Deferred).unwrap();
        record_deferral(dir, "orbit", "instance-8", ProxyRefresh::Deferred).unwrap();
        assert_eq!(
            deferred(dir, "orbit").into_iter().collect::<Vec<_>>(),
            ["instance-7", "instance-8"]
        );
        assert!(deferred(dir, "orbit-releases").is_empty());
        // Still busy: still recorded.
        record_deferral(dir, "orbit", "instance-7", ProxyRefresh::Deferred).unwrap();
        record_deferral(dir, "orbit", "instance-8", ProxyRefresh::Restarted).unwrap();
        assert_eq!(
            deferred(dir, "orbit").into_iter().collect::<Vec<_>>(),
            ["instance-7"]
        );
        for outcome in [ProxyRefresh::Current, ProxyRefresh::NotRunning] {
            record_deferral(dir, "orbit", "instance-7", ProxyRefresh::Deferred).unwrap();
            record_deferral(dir, "orbit", "instance-7", outcome).unwrap();
            assert!(deferred(dir, "orbit").is_empty(), "{outcome:?}");
        }
        record_deferral(dir, "orbit", "instance-7", ProxyRefresh::Deferred).unwrap();
        record_deferral(dir, "orbit", "instance-9", ProxyRefresh::Deferred).unwrap();
        forget_deferrals_except(dir, "orbit", &["instance-9"].into()).unwrap();
        assert_eq!(
            deferred(dir, "orbit").into_iter().collect::<Vec<_>>(),
            ["instance-9"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_probe_reads_the_process_count_and_only_the_bypass() {
        assert_eq!(parse_probe("").unwrap(), None);
        assert_eq!(
            parse_probe("others=1\nNO_PROXY=localhost\nno_proxy=localhost\n").unwrap(),
            Some(probe("localhost", 1))
        );
        let err = parse_probe("NO_PROXY=localhost\n").unwrap_err();
        assert!(err.starts_with("conn.probe_unreadable"), "{err}");
    }

    #[test]
    fn the_unit_runs_the_server_on_loopback_with_the_instances_own_state() {
        let u = unit(12, &conn());
        assert!(u.contains(
            "ExecStart=/opt/conn-server/current/conn-server serve --host 127.0.0.1 --port 3773 \
             --base-dir /home/agent/.conn/instance-12 --label feature.shop --no-browser"
        ));
        assert!(u.contains("User=agent\n"));
        assert!(u.contains("WantedBy=multi-user.target"));
        assert_ne!(unit(13, &conn()), u, "a copy has its own state folder");
    }

    #[test]
    fn the_unit_orders_after_network_target_without_network_online() {
        let u = unit(12, &conn());
        assert!(u.contains("After=network.target\n"), "{u}");
        assert!(!u.contains("network-online.target"), "{u}");
    }

    #[test]
    fn the_proxy_publishes_the_loopback_port_on_the_reserved_node_port() {
        assert_eq!(
            conn().device(),
            json!({"type": "proxy", "bind": "host", "listen": "tcp:10.44.0.10:4801", "connect": "tcp:127.0.0.1:3773"})
        );
    }

    #[test]
    fn params_refuse_what_the_cli_could_read_as_an_option() {
        assert!(conn().check().is_ok());
        for bad in [
            Conn {
                label: "-x".into(),
                ..conn()
            },
            Conn {
                label: "Feature.Shop".into(),
                ..conn()
            },
            Conn {
                label: "a b".into(),
                ..conn()
            },
            Conn {
                title: "--help".into(),
                ..conn()
            },
            Conn {
                title: "a\nb".into(),
                ..conn()
            },
            Conn { port: 80, ..conn() },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        assert!(session_id("34b47148-e42d-4eb9-ba80-136a207be51f"));
        assert!(!session_id("--all"));
    }

    #[test]
    fn answers_parse_plain_and_chunked_bodies() {
        let plain = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 16\r\n\r\n{\"revoked\":true}";
        assert_eq!(parse_answer(plain), Ok((200, "{\"revoked\":true}".into())));
        let chunked = b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_answer(chunked), Ok((403, "{\"a\":1}".into())));
        assert!(parse_answer(b"garbage").is_err());
    }

    /// A one-shot server on loopback that records the request and answers `reply`.
    fn serve(reply: &'static str) -> (SocketAddrV4, std::thread::JoinHandle<String>) {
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
    fn a_revoke_sends_the_bearer_only_in_its_header_and_reads_the_servers_verdict() {
        let id = "34b47148-e42d-4eb9-ba80-136a207be51f".to_owned();
        let (at, seen) = serve("HTTP/1.1 200 OK\r\ncontent-length: 16\r\n\r\n{\"revoked\":true}");
        assert_eq!(revoke_each(at, "tok-1", std::slice::from_ref(&id)), Ok(()));
        let request = seen.join().unwrap();
        assert!(
            request.starts_with("POST /api/auth/clients/revoke HTTP/1.0\r\n"),
            "{request}"
        );
        assert!(request.contains("Authorization: Bearer tok-1\r\n"));
        assert!(request.ends_with(&format!("{{\"sessionId\":\"{id}\"}}")));

        let (at, _) = serve("HTTP/1.1 200 OK\r\ncontent-length: 17\r\n\r\n{\"revoked\":false}");
        assert_eq!(
            revoke_each(at, "t", std::slice::from_ref(&id)),
            Ok(()),
            "a session already gone counts as gone"
        );

        let (at, _) = serve("HTTP/1.1 403 Forbidden\r\ncontent-length: 2\r\n\r\n{}");
        let err = revoke_each(at, "secret-token", std::slice::from_ref(&id)).unwrap_err();
        assert!(err.starts_with("conn.revocation_failed"), "{err}");
        assert!(!err.contains("secret-token"));
    }

    #[test]
    fn a_revoke_selects_sessions_by_the_subjects_the_gateway_issued() {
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
    fn ready_reads_the_environment_id() {
        let (at, _) = serve(
            "HTTP/1.1 200 OK\r\ncontent-length: 34\r\n\r\n{\"environmentId\":\"env-1\",\"a\":true}",
        );
        assert_eq!(ready(at, Duration::from_secs(5)), Ok("env-1".into()));
    }
}
