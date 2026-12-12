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

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write as _};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

use orbit_incus::{DeviceRequest, FileOwner, FilePath, Local, LocalCommand};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::incus::{self, exec, incus_error};
use super::rebind::sync_model_env;
use super::{AGENT_UID, WORKSPACE, container_name, parse, project_of};
use crate::executor::roles::{self, pins};
use crate::executor::{Context, instance_lock};

/// The server's port inside the container, on loopback only.
pub const PORT: u16 = 3773;
/// The Incus proxy device that publishes the server on the node.
pub const DEVICE: &str = "conn";
pub(crate) const UNIT: &str = "conn-server.service";
pub(super) const UNIT_PATH: &str = "/etc/systemd/system/conn-server.service";
const ROOT: &str = "/opt/conn-server";
const BINARY: &str = "/opt/conn-server/current/conn-server";
const USER: &str = "agent";
const HOME: &str = "/home/agent";
const ENVIRONMENT_PATH: &str = "/.well-known/t3/environment";
/// Limit concurrent compiler processes under the 8 GiB development Instance ceiling.
const CARGO_BUILD_JOBS: u8 = 2;
const ROOT_FILE: FileOwner = FileOwner {
    uid: 0,
    gid: 0,
    mode: 0o644,
};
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

    fn device(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("type".into(), "proxy".into()),
            ("bind".into(), "host".into()),
            ("listen".into(), format!("tcp:{}", self.address())),
            ("connect".into(), format!("tcp:127.0.0.1:{PORT}")),
        ])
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
        "# Managed by Orbit.\n[Unit]\nDescription=Conn Server\nAfter=network.target user@{AGENT_UID}.service\n\
         Requires=user@{AGENT_UID}.service\n\n\
         [Service]\nUser={USER}\nEnvironment=HOME={HOME}\nEnvironment=XDG_RUNTIME_DIR=/run/user/{AGENT_UID}\n\
         Environment=AGY_CLI_DISABLE_AUTO_UPDATE=true\nEnvironment=CARGO_BUILD_JOBS={CARGO_BUILD_JOBS}\n\
         WorkingDirectory={WORKSPACE}\nOOMPolicy=continue\n\
         ExecStart={BINARY} serve --host 127.0.0.1 --port {PORT} --base-dir {state} --label {label} --no-browser\n\
         ExecStartPost=/bin/sh -c 'i=0; while [ \"$i\" -lt 550 ]; do /usr/bin/curl -q --fail --silent --output /dev/null --max-time 2 http://127.0.0.1:{PORT}{ENVIRONMENT_PATH} && exit 0; sleep 0.1; i=$((i+1)); done; exit 1'\nTimeoutStartSec=60\n\
         Restart=always\nRestartSec=2\n\n[Install]\nWantedBy=multi-user.target\n",
        state = state_dir(id),
        label = conn.label,
    )
}

/// Before a copy's first start: its own unit and proxy port in place of its seed's.
pub fn prepare_copy(project: &str, name: &str, id: u64, conn: &Conn) -> Result<(), String> {
    write_unit(&Local::default(), project, name, &unit(id, conn))?;
    publish(project, name, conn)
}

/// The proxy device `conn` at `conn`'s node address and port: a copy's or a moved container's own.
pub fn publish(project: &str, name: &str, conn: &Conn) -> Result<(), String> {
    orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: DEVICE.into(),
        config: Some(conn.device()),
        timeout_ms: 30_000,
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(incus_error)
}

fn write_unit(client: &Local, project: &str, name: &str, wanted: &str) -> Result<bool, String> {
    let path = FilePath::new(project, name, UNIT_PATH).map_err(incus_error)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut existing = Vec::new();
    let owner = client
        .get_file(path, &mut existing, deadline)
        .map_err(incus_error)?;
    if owner == Some(ROOT_FILE) && existing == wanted.as_bytes() {
        return Ok(false);
    }
    put_file(
        client,
        path,
        ROOT_FILE,
        wanted.len() as u64,
        wanted.as_bytes(),
        30,
    )?;
    Ok(true)
}

fn put_file(
    client: &Local,
    path: FilePath<'_>,
    owner: FileOwner,
    size: u64,
    source: impl Read,
    secs: u64,
) -> Result<(), String> {
    client
        .put_file(
            path,
            owner,
            size,
            source,
            Instant::now() + Duration::from_secs(secs),
        )
        .map_err(incus_error)
}

/// Starts or converges `conn-server.service` in one container exec: enables lingering if needed, reloads systemd only
/// when the unit changed or is not yet loaded, enables the unit if unlinked, and restarts only when the unit or
/// running binary changed.
const START_SERVICE_SCRIPT: &str = r#"
set -eu
changed=$1 pinned=$2 unit=$3 user=$4 linger_dir=$5 wants_dir=$6
if [ ! -e "$linger_dir/$user" ]; then
    loginctl enable-linger "$user"
fi
if [ "$changed" = 1 ]; then
    systemctl daemon-reload
else
    load_state=$(systemctl show --property=LoadState --value -- "$unit" 2>/dev/null || true)
    if [ "$load_state" != loaded ]; then
        systemctl daemon-reload
    fi
fi
if [ ! -L "$wants_dir/$unit" ]; then
    systemctl enable --no-reload --quiet -- "$unit"
fi
if [ "$changed" = 1 ]; then
    systemctl restart -- "$unit"
else
    props=$(systemctl show --property=ActiveState --property=MainPID -- "$unit")
    active=$(printf '%s\n' "$props" | sed -n 's/^ActiveState=//p')
    pid=$(printf '%s\n' "$props" | sed -n 's/^MainPID=//p')
    case "$pid" in
        ''|*[!0-9]*) printf 'invalid MainPID\n' >&2; exit 2 ;;
    esac
    if [ "$pid" -ne 0 ]; then
        exe=$(readlink -n "/proc/$pid/exe" 2>/dev/null || true)
        if [ "$exe" != "$pinned" ]; then
            systemctl restart -- "$unit"
        elif [ "$active" != active ]; then
            systemctl start -- "$unit"
        fi
    else
        systemctl start -- "$unit"
    fi
fi
"#;

/// Provision the user manager before Conn starts so agents can run in transient scopes.
fn start_service(
    unit_changed: bool,
    pinned_binary: &str,
    linger_dir: &str,
    wants_dir: &str,
    mut run: impl FnMut(u64, &[&str]) -> Result<String, String>,
) -> Result<(), String> {
    let changed = if unit_changed { "1" } else { "0" };
    run(
        65,
        &[
            "sh",
            "-c",
            START_SERVICE_SCRIPT,
            "sh",
            changed,
            pinned_binary,
            UNIT,
            USER,
            linger_dir,
            wants_dir,
        ],
    )?;
    Ok(())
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
    let client = Local::default();
    let binary = install(ctx, &client, project, name)?;
    let environment_changed = sync_model_env(ctx, project, name)?;
    let changed = write_unit(&client, project, name, &unit(id, conn))? || environment_changed;
    start_service(
        changed,
        &binary,
        "/var/lib/systemd/linger",
        "/etc/systemd/system/multi-user.target.wants",
        |secs, argv| exec(project, name, secs, argv),
    )?;
    publish(project, name, conn)?;
    let environment = environment_id(conn.address())?;
    if let Some(src) = source.filter(|s| *s != id) {
        let src_dir = state_dir(src);
        let src_mark = project_mark(src);
        let deadline = Instant::now() + Duration::from_secs(15);
        let has_dir = client
            .stat_file(
                FilePath::new(project, name, &src_dir).map_err(incus_error)?,
                deadline,
            )
            .map_err(incus_error)?
            .is_some();
        let has_mark = client
            .stat_file(
                FilePath::new(project, name, &src_mark).map_err(incus_error)?,
                deadline,
            )
            .map_err(incus_error)?
            .is_some();
        if has_dir || has_mark {
            exec(project, name, 60, &["rm", "-rf", "--", &src_dir, &src_mark])?;
        }
    }
    let mark_path = project_mark(id);
    let mark = FilePath::new(project, name, &mark_path).map_err(incus_error)?;
    if client
        .stat_file(mark, Instant::now() + Duration::from_secs(30))
        .map_err(incus_error)?
        .is_none()
    {
        let state = state_dir(id);
        agent_command(
            &client,
            project,
            name,
            60,
            &[
                BINARY,
                "project",
                "add",
                WORKSPACE,
                "--title",
                &conn.title,
                "--base-dir",
                &state,
            ],
        )
        .map_err(|e| format!("conn.project_failed: {e}"))?;
        let owner = FileOwner {
            uid: AGENT_UID,
            gid: AGENT_UID,
            mode: 0o600,
        };
        put_file(&client, mark, owner, 2, &b"1\n"[..], 30)?;
    }
    Ok(json!({"environment_id": environment, "version": pins::CONN_SERVER_VERSION}))
}

/// The pinned server in the container: unpacked once per version from the node's cached release, `current` pointing at
/// it.
fn install(ctx: &Context, client: &Local, project: &str, name: &str) -> Result<String, String> {
    const STAGE: &str = "/opt/conn-server/.stage";
    const ARCHIVE: &str = "/opt/conn-server/.stage/release.tar.gz";
    let version = pins::CONN_SERVER_VERSION;
    let release = format!("{ROOT}/{version}");
    let binary = format!("{release}/conn-server");
    let path = FilePath::new(project, name, &binary).map_err(incus_error)?;
    if client
        .stat_file(path, Instant::now() + Duration::from_secs(15))
        .map_err(incus_error)?
        .is_none()
    {
        let cached = format!(
            "{}/conn-server/{}.tar.gz",
            ctx.roles.cache(),
            pins::CONN_SERVER.sha256
        );
        roles::runner::run(&[roles::fetch(&pins::CONN_SERVER, cached.clone())])
            .map_err(|e| format!("conn.server_unavailable: {e}"))?;
        let file = File::open(&cached).map_err(|e| format!("open Conn release: {e}"))?;
        let size = file
            .metadata()
            .map_err(|e| format!("stat Conn release: {e}"))?
            .len();
        exec(project, name, 30, &["rm", "-rf", "--", STAGE])?;
        exec(project, name, 15, &["mkdir", "-p", "--", STAGE])?;
        let archive = FilePath::new(project, name, ARCHIVE).map_err(incus_error)?;
        put_file(
            client,
            archive,
            FileOwner {
                mode: 0o600,
                ..ROOT_FILE
            },
            size,
            file,
            180,
        )?;
        exec(
            project,
            name,
            180,
            &[
                "tar",
                "-xzf",
                ARCHIVE,
                "-C",
                STAGE,
                "--strip-components=1",
                "--no-same-owner",
            ],
        )?;
        client
            .delete_file(archive, Instant::now() + Duration::from_secs(15))
            .map_err(incus_error)?;
        exec(project, name, 15, &["chmod", "-R", "go-w", STAGE])?;
        exec(project, name, 15, &["mv", "-T", STAGE, &release])?;
    }
    let current_link =
        FilePath::new(project, name, "/opt/conn-server/current").map_err(incus_error)?;
    let already_linked = client
        .read_symlink(current_link, Instant::now() + Duration::from_secs(15))
        .map_err(incus_error)?
        .as_deref()
        == Some(version);
    if !already_linked {
        exec(
            project,
            name,
            15,
            &[
                "sh",
                "-c",
                "ln -sfn -- \"$1\" /opt/conn-server/current.new && mv -T /opt/conn-server/current.new /opt/conn-server/current",
                "sh",
                version,
            ],
        )?;
    }
    Ok(binary)
}

/// Reads the environment document through the proxy after systemd has started the service.
fn environment_id(at: SocketAddrV4) -> Result<String, String> {
    let (status, body) =
        http(at, "GET", ENVIRONMENT_PATH, None, None).map_err(|e| format!("conn.unready: {e}"))?;
    if status != 200 {
        return Err(format!("conn.unready: the server answered {status}"));
    }
    let doc: Value = serde_json::from_str(&body).map_err(|e| format!("conn.unready: {e}"))?;
    doc["environmentId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
        .ok_or_else(|| "conn.unready: the server named no environment".into())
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

/// Runs Conn as its service user without recording its output in Incus logs.
fn agent_command(
    client: &Local,
    project: &str,
    name: &str,
    secs: u64,
    args: &[&str],
) -> Result<Zeroizing<String>, String> {
    let argv: Vec<String> = ["/usr/bin/env", "HOME=/home/agent", "USER=agent"]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let output = client
        .exec(
            project,
            name,
            &LocalCommand {
                argv: &argv,
                uid: AGENT_UID,
                gid: AGENT_UID,
                cwd: HOME,
                stdin: None,
                max_output: MAX_ANSWER as usize,
            },
            Instant::now() + Duration::from_secs(secs),
        )
        .map_err(|error| format!("conn-server exec: {}", error.code))?;
    let stdout = Zeroizing::new(output.stdout);
    let _stderr = Zeroizing::new(output.stderr);
    if output.code != 0 {
        return Err(format!("conn-server exited with {}", output.code));
    }
    let answer = std::str::from_utf8(&stdout).map_err(|_| "conn-server returned invalid UTF-8")?;
    Ok(Zeroizing::new(answer.to_owned()))
}

/// Runs the server's CLI on the Instance's own state folder.
fn cli(project: &str, name: &str, id: u64, args: &[&str]) -> Result<Zeroizing<String>, String> {
    let state = state_dir(id);
    let mut argv = vec![BINARY];
    argv.extend_from_slice(args);
    argv.extend(["--base-dir", state.as_str()]);
    agent_command(&Local::default(), project, name, 30, &argv)
}

/// The container, refused unless it runs: a frozen or stopped Instance serves no session.
fn running(ctx: &Context, id: u64) -> Result<Option<(String, String)>, String> {
    let project = project_of(&ctx.roles, id)?;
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
    let _instance = instance_lock::hold(p.instance_id);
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
    let _instance = instance_lock::hold(p.instance_id);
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

/// Issues a short-lived session directly on a restricted guest, with scopes for this one purpose.
pub(crate) fn relay_session(
    project: &str,
    name: &str,
    id: u64,
    access: orbit_agent::conn_relay::Access,
) -> Result<orbit_agent::conn_relay::Session, String> {
    use orbit_agent::conn_relay::{Access, Session};
    let read = incus::read(project, name)?
        .filter(super::github::restricted)
        .ok_or("conn.environment_missing: no restricted Instance on this node")?;
    let address = published_address(&read)
        .ok_or("conn.environment_missing: the Instance publishes no Conn Server")?;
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
    let Issued { token, .. } = issue(project, name, id, &args)?;
    Ok(Session::new(format!("http://{address}"), token))
}

/// Where the container's proxy device publishes the server on the node.
fn published(project: &str, name: &str) -> Result<SocketAddrV4, String> {
    let read = incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    published_address(&read)
        .ok_or_else(|| format!("conn.environment_missing: {name} publishes no Conn Server"))
}

fn published_address(read: &incus::ExpandedInstance) -> Option<SocketAddrV4> {
    read.expanded_devices
        .get(DEVICE)?
        .get("listen")?
        .strip_prefix("tcp:")?
        .parse()
        .ok()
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
        assert!(
            u.contains("After=network.target user@2750.service\n"),
            "{u}"
        );
        assert!(!u.contains("network-online.target"), "{u}");
    }

    #[test]
    fn the_unit_sets_up_agent_scopes_and_bounds_build_concurrency() {
        let u = unit(12, &conn());
        for line in [
            "Requires=user@2750.service",
            "OOMPolicy=continue",
            "Environment=XDG_RUNTIME_DIR=/run/user/2750",
            "Environment=AGY_CLI_DISABLE_AUTO_UPDATE=true",
            "Environment=CARGO_BUILD_JOBS=2",
        ] {
            assert!(
                u.lines().any(|entry| entry == line),
                "missing {line} in {u}"
            );
        }
    }

    struct StartCase<'a> {
        changed: bool,
        pinned: &'a str,
        load_state: &'a str,
        active_state: &'a str,
        main_pid: &'a str,
        exe_target: &'a str,
        linger_exists: bool,
        wants_exists: bool,
    }

    fn run_start_script(case: &StartCase<'_>) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = tempfile::tempdir().expect("scratch");
        let bin = scratch.path().join("bin");
        let linger = scratch.path().join("linger");
        let wants = scratch.path().join("wants");
        let log = scratch.path().join("log");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&linger).unwrap();
        std::fs::create_dir_all(&wants).unwrap();
        if case.linger_exists {
            std::fs::write(linger.join(USER), "").unwrap();
        }
        if case.wants_exists {
            std::os::unix::fs::symlink("/etc/systemd/system/conn-server.service", wants.join(UNIT))
                .unwrap();
        }
        let log_path = log.display();
        for (name, body) in [
            (
                "loginctl",
                format!("#!/bin/sh\nprintf 'loginctl %s\\n' \"$*\" >> '{log_path}'\n"),
            ),
            (
                "systemctl",
                format!(
                    "#!/bin/sh\n\
                     if [ \"$1\" = show ]; then\n\
                       case \"$*\" in\n\
                         *LoadState*) printf '%s\\n' '{}' ;;\n\
                         *) printf 'ActiveState=%s\\nMainPID=%s\\n' '{}' '{}' ;;\n\
                       esac\n\
                       exit 0\n\
                     fi\n\
                     printf 'systemctl %s\\n' \"$*\" >> '{log_path}'\n",
                    case.load_state, case.active_state, case.main_pid
                ),
            ),
            (
                "readlink",
                format!("#!/bin/sh\nprintf '%s' '{}'\n", case.exe_target),
            ),
        ] {
            let p = bin.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        start_service(
            case.changed,
            case.pinned,
            linger.to_str().unwrap(),
            wants.to_str().unwrap(),
            |_, argv| {
                let out = std::process::Command::new(argv[0])
                    .args(&argv[1..])
                    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                    .output()
                    .map_err(|e| e.to_string())?;
                if !out.status.success() {
                    return Err(String::from_utf8_lossy(&out.stderr).into_owned());
                }
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            },
        )
        .unwrap();
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn service_start_enables_lingering_first_and_skips_reload_when_unchanged_and_loaded() {
        let changed_cmds = run_start_script(&StartCase {
            changed: true,
            pinned: "/opt/conn-server/pin/conn-server",
            load_state: "loaded",
            active_state: "inactive",
            main_pid: "0",
            exe_target: "",
            linger_exists: false,
            wants_exists: false,
        });
        assert_eq!(
            changed_cmds,
            [
                "loginctl enable-linger agent",
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.service",
                "systemctl restart -- conn-server.service",
            ]
        );

        let loaded_cmds = run_start_script(&StartCase {
            changed: false,
            pinned: "/opt/conn-server/pin/conn-server",
            load_state: "loaded",
            active_state: "inactive",
            main_pid: "0",
            exe_target: "",
            linger_exists: true,
            wants_exists: true,
        });
        assert_eq!(loaded_cmds, ["systemctl start -- conn-server.service"]);

        let already_running = run_start_script(&StartCase {
            changed: false,
            pinned: "/opt/conn-server/pin/conn-server",
            load_state: "loaded",
            active_state: "active",
            main_pid: "123",
            exe_target: "/opt/conn-server/pin/conn-server",
            linger_exists: true,
            wants_exists: true,
        });
        assert!(
            already_running.is_empty(),
            "already-active pinned server needs no reload or start: {already_running:?}"
        );
    }

    #[test]
    fn an_unchanged_unit_restarts_if_its_running_binary_differs_from_the_pin() {
        let pinned = "/opt/conn-server/0.7.2/conn-server";
        let old = run_start_script(&StartCase {
            changed: false,
            pinned,
            load_state: "loaded",
            active_state: "active",
            main_pid: "123",
            exe_target: "/opt/conn-server/0.7.1/conn-server",
            linger_exists: true,
            wants_exists: true,
        });
        assert_eq!(old, ["systemctl restart -- conn-server.service"]);

        let not_loaded = run_start_script(&StartCase {
            changed: false,
            pinned,
            load_state: "not-found",
            active_state: "inactive",
            main_pid: "0",
            exe_target: "",
            linger_exists: true,
            wants_exists: false,
        });
        assert_eq!(
            not_loaded,
            [
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.service",
                "systemctl start -- conn-server.service",
            ]
        );
    }

    #[test]
    fn the_proxy_publishes_the_loopback_port_on_the_reserved_node_port() {
        assert_eq!(
            conn().device(),
            BTreeMap::from([
                ("type".into(), "proxy".into()),
                ("bind".into(), "host".into()),
                ("listen".into(), "tcp:10.44.0.10:4801".into()),
                ("connect".into(), "tcp:127.0.0.1:3773".into()),
            ])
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
    fn the_proxy_answers_with_the_environment_id() {
        let (at, _) = serve(
            "HTTP/1.1 200 OK\r\ncontent-length: 34\r\n\r\n{\"environmentId\":\"env-1\",\"a\":true}",
        );
        assert_eq!(environment_id(at), Ok("env-1".into()));
    }
}
