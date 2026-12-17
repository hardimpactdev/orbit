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
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use orbit_agent::conn_guest::{
    self, ENVIRONMENT_PATH, IssueParams, MAX_ANSWER, RevokeParams, http, issue, text,
};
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
/// Limit concurrent compiler processes under the 8 GiB development Instance ceiling.
const CARGO_BUILD_JOBS: u8 = 2;
const ROOT_FILE: FileOwner = FileOwner {
    uid: 0,
    gid: 0,
    mode: 0o644,
};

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

/// The unit that runs the server as `agent`.
///
/// The Incus proxy device (`conn`) only forwards TCP (`tcp:127.0.0.1:3773`), so `CONN_QUIC=0`
/// stops the guest server from binding or advertising an unreachable loopback UDP listener.
pub fn unit(id: u64, conn: &Conn) -> String {
    format!(
        "# Managed by Orbit.\n[Unit]\nDescription=Conn Server\nAfter=network.target user@{AGENT_UID}.service\n\
         Requires=user@{AGENT_UID}.service\n\n\
         [Service]\nUser={USER}\nEnvironment=HOME={HOME}\nEnvironment=XDG_RUNTIME_DIR=/run/user/{AGENT_UID}\n\
         Environment=AGY_CLI_DISABLE_AUTO_UPDATE=true\nEnvironment=CARGO_BUILD_JOBS={CARGO_BUILD_JOBS}\n\
         Environment=CONN_QUIC=0\n\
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
    // Only now that the server runs the new release are the older ones unused; a failed restart keeps them.
    prune_releases(&client, project, name, pins::CONN_SERVER_VERSION);
    publish(project, name, conn)?;
    let environment = conn_guest::environment(conn.address())?.id;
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

/// Whether `name` has the shape of a release folder [`install`] makes under [`ROOT`]: a version such as `0.7.3`, three
/// dot-separated runs of ASCII digits, optionally followed by `-` and a pre-release of dot-separated, non-empty runs of
/// ASCII letters and digits. `current`, `.stage`, `current.new` and any other hidden or unknown entry never match.
fn is_release_name(name: &str) -> bool {
    let (core, pre) = match name.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (name, None),
    };
    let run =
        |part: &str, byte: fn(&u8) -> bool| !part.is_empty() && part.bytes().all(|b| byte(&b));
    let mut parts = core.split('.');
    let three = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| run(part, u8::is_ascii_digit))
    }) && parts.next().is_none();
    three
        && pre.is_none_or(|pre| {
            pre.split('.')
                .all(|part| run(part, u8::is_ascii_alphanumeric))
        })
}

/// The guest's `/opt/conn-server` as pruning sees it, by absolute path.
trait Releases {
    /// The kind of `path`, never following a link at `path` itself; `None` when it is absent.
    fn kind(&mut self, path: &str) -> Result<Option<orbit_incus::FileKind>, String>;
    /// The target of the `current` link.
    fn current(&mut self) -> Result<Option<String>, String>;
    /// The names in [`ROOT`].
    fn list(&mut self) -> Result<Vec<String>, String>;
    /// Removes the folder `path` and what it holds.
    fn remove(&mut self, path: &str) -> Result<(), String>;
}

/// [`Releases`] in a container, through Incus's file API.
struct GuestReleases<'a> {
    client: &'a Local,
    project: &'a str,
    name: &'a str,
    deadline: Instant,
}

impl GuestReleases<'_> {
    fn path<'p>(&'p self, path: &'p str) -> Result<FilePath<'p>, String> {
        FilePath::new(self.project, self.name, path).map_err(failure)
    }
}

fn failure(error: orbit_incus::Failure) -> String {
    format!("{}: {}", error.code, error.detail)
}

impl Releases for GuestReleases<'_> {
    fn kind(&mut self, path: &str) -> Result<Option<orbit_incus::FileKind>, String> {
        let file = self.path(path)?;
        Ok(self
            .client
            .stat_file(file, self.deadline)
            .map_err(failure)?
            .map(|info| info.kind))
    }

    fn current(&mut self) -> Result<Option<String>, String> {
        let file = self.path(CURRENT)?;
        self.client
            .read_symlink(file, self.deadline)
            .map_err(failure)
    }

    fn list(&mut self) -> Result<Vec<String>, String> {
        let file = self.path(ROOT)?;
        self.client.list_files(file, self.deadline).map_err(failure)
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        let file = self.path(path)?;
        self.client
            .delete_tree(file, self.deadline)
            .map(drop)
            .map_err(failure)
    }
}

const CURRENT: &str = "/opt/conn-server/current";

/// What [`prune_releases_with`] did: the release folders it removed and those it could not, with why.
#[derive(Debug, Default, PartialEq, Eq)]
struct Pruned {
    removed: Vec<String>,
    failed: Vec<(String, String)>,
}

/// Removes every release folder under [`ROOT`] but `active`. It first proves that `active` is what serves, and stops
/// with the reason, removing nothing, unless all of these hold:
///
/// - [`ROOT`] is a folder, not a link elsewhere;
/// - `current` names `active`, relative (`0.7.3`, as [`install`] writes it) or resolved (`/opt/conn-server/0.7.3`, as
///   Incus reports it);
/// - `active`'s folder is a folder, and its `conn-server` a regular file, neither a link: a seed whose
///   `0.7.3/conn-server` links to `../0.7.2/conn-server` still runs `0.7.2`'s binary, and that folder must stay.
///
/// Then only an entry [`is_release_name`] accepts and that is itself a folder goes: `current`, `.stage`, hidden entries,
/// links, regular files and unknown names stay. A failed read or removal of one entry is recorded and the rest still run.
fn prune_releases_with(active: &str, guest: &mut impl Releases) -> Result<Pruned, String> {
    use orbit_incus::FileKind::{Directory, File};

    let mut expect = |path: &str, wanted: orbit_incus::FileKind| match guest.kind(path)? {
        Some(kind) if kind == wanted => Ok(()),
        held => Err(format!("{path} is {held:?}, not {wanted:?}")),
    };
    if !is_release_name(active) {
        return Err(format!("{active} is not a release name"));
    }
    expect(ROOT, Directory)?;
    let release = format!("{ROOT}/{active}");
    expect(&release, Directory)?;
    expect(&format!("{release}/conn-server"), File)?;
    let current = guest.current()?;
    let target = current.as_deref().map(|target| {
        target
            .strip_prefix(ROOT)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(target)
    });
    if target != Some(active) {
        return Err(format!("{CURRENT} names {current:?}, not {active}"));
    }
    let mut pruned = Pruned::default();
    for entry in guest.list()? {
        if entry == active || !is_release_name(&entry) {
            continue;
        }
        let path = format!("{ROOT}/{entry}");
        let outcome = match guest.kind(&path) {
            Ok(Some(Directory)) => guest.remove(&path).map(|()| true),
            Ok(_) => Ok(false),
            Err(error) => Err(error),
        };
        match outcome {
            Ok(true) => pruned.removed.push(entry),
            Ok(false) => {}
            Err(error) => pruned.failed.push((entry, error)),
        }
    }
    Ok(pruned)
}

/// Removes the release folders older than `active` from `/opt/conn-server` after the server runs `active`, so releases
/// do not pile up ([`prune_releases_with`]). Never fails: a refusal or an error is logged as a warning, and the next start
/// tries again.
fn prune_releases(client: &Local, project: &str, name: &str, active: &str) {
    let mut guest = GuestReleases {
        client,
        project,
        name,
        deadline: Instant::now() + Duration::from_secs(30),
    };
    let pruned = match prune_releases_with(active, &mut guest) {
        Ok(pruned) => pruned,
        Err(error) => {
            tracing::warn!(%project, container = %name, %error,
                "skipped pruning old Conn Server releases; continuing");
            return;
        }
    };
    for release in &pruned.removed {
        tracing::info!(%project, container = %name, %release, "pruned old Conn Server release");
    }
    for (release, error) in &pruned.failed {
        tracing::warn!(%project, container = %name, %release, %error,
            "failed to prune old Conn Server release; continuing");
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

/// `conn.session_issue`: a session that lasts until revoked, with the server's default scopes. A session an earlier run
/// left under the same subject goes first. Answers `{session_id, sealed}`, `sealed` holding `{"token"}`.
pub fn session_issue(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: IssueParams = parse(params)?;
    p.check()?;
    let _instance = instance_lock::hold(p.instance_id);
    let (project, name) = running(ctx, p.instance_id)?.ok_or_else(|| {
        format!(
            "conn.environment_missing: instance {} has no container",
            p.instance_id
        )
    })?;
    conn_guest::session_issue(&|args| cli(&project, &name, p.instance_id, args), &p)
}

/// `conn.session_revoke` ([`conn_guest::session_revoke`]) on the Instance's container. A container that is gone holds
/// none.
pub fn session_revoke(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: RevokeParams = parse(params)?;
    p.check()?;
    let _instance = instance_lock::hold(p.instance_id);
    let Some((project, name)) = running(ctx, p.instance_id)? else {
        return Ok(p.none_held());
    };
    conn_guest::session_revoke(
        &|args| cli(&project, &name, p.instance_id, args),
        &|| published(&project, &name),
        &p,
    )
}

/// Issues a short-lived `orchestration:read` session on a running Instance's Conn Server, checks whether any enabled
/// host-installed agent CLI still reports `installed != true` (or `force` after runtime CLI publication), triggers a
/// non-disruptive `server.refreshProviders` RPC only when needed, and immediately logs out the temporary session.
pub(super) fn refresh_providers_if_needed(
    project: &str,
    name: &str,
    id: u64,
    available_drivers: &[&str],
    force: bool,
) -> Result<bool, String> {
    if available_drivers.is_empty() {
        return Ok(false);
    }
    let Ok(at) = published(project, name) else {
        return Ok(false);
    };
    if conn_guest::environment(at).is_err() {
        return Ok(false);
    }
    let refresh_subject = format!("orbit-refresh-{}", uuid::Uuid::new_v4().simple());
    let args = [
        "--label",
        "Orbit provider refresh",
        "--subject",
        refresh_subject.as_str(),
        "--ttl",
        "5m",
        "--scope",
        "orchestration:read",
    ];
    let session = issue(&|a| cli(project, name, id, a), &args)?;
    let outcome =
        conn_guest::refresh_providers_if_needed(at, &session.token, available_drivers, force);
    if http(at, "POST", "/api/auth/logout", Some(&session.token), None).map(|(s, _)| s) != Ok(200) {
        tracing::warn!(
            instance = id,
            "conn: the provider refresh session did not log out; it ends in 5 minutes"
        );
    }
    outcome
}

/// Issues a short-lived session directly on a restricted guest, with scopes for this one purpose.
pub(crate) fn relay_session(
    project: &str,
    name: &str,
    id: u64,
    access: orbit_agent::conn_relay::Access,
) -> Result<orbit_agent::conn_relay::Session, String> {
    let read = incus::read(project, name)?
        .filter(super::github::restricted)
        .ok_or("conn.environment_missing: no restricted Instance on this node")?;
    let address = published_address(&read)
        .ok_or("conn.environment_missing: the Instance publishes no Conn Server")?;
    conn_guest::relay_session(
        &|args| cli(project, name, id, args),
        format!("http://{address}"),
        access,
    )
}

/// Waits until the Conn Server of a container that just woke answers: starts `conn-server.service` when it is not
/// running (a container that sleep stopped boots it, and its start waits until the server answers, see [`unit`]'s
/// `ExecStartPost`), then reads the server's environment where the node publishes it. `conn.unready` when it does not
/// answer.
pub(super) fn ensure_ready(project: &str, name: &str) -> Result<(), String> {
    exec(project, name, 75, &["systemctl", "start", "--", UNIT])
        .map_err(|error| format!("conn.unready: conn-server.service did not start: {error}"))?;
    conn_guest::environment(published(project, name)?).map(|_| ())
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
    use orbit_agent::conn_guest::session_id;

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
            "Environment=CONN_QUIC=0",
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
    fn only_a_version_names_a_release_folder() {
        for name in ["0.7.3", "10.0.12", "1.0.0-rc.1", "0.8.0-beta2"] {
            assert!(is_release_name(name), "{name}");
        }
        for name in [
            "current",
            "current.new",
            ".stage",
            ".0.7.2",
            "",
            "0.7",
            "0.7.3.1",
            "v0.7.3",
            "0.7.3-",
            "0.7.3-...",
            "0.7.3-rc..1",
            "0.7.3-.rc",
            "0.7.3-rc.",
            "0.7.3-rc/1",
            "0..3",
            "0.7.x",
            "0.7.3 ",
            "../0.7.3",
        ] {
            assert!(!is_release_name(name), "{name:?}");
        }
    }

    /// A guest's `/opt/conn-server` for [`prune_releases_with`], read as Incus reads it: a link in the middle of a path is
    /// followed, a link at its end is reported as a link.
    #[derive(Default)]
    struct Tree {
        /// Each entry by absolute path: `Ok(None)` a folder, `Ok(Some(body))` a regular file, `Err(target)` a link.
        entries: BTreeMap<String, Result<Option<String>, String>>,
        /// Paths whose read fails, and paths whose removal fails.
        unreadable: Vec<String>,
        busy: Vec<String>,
        removed: Vec<String>,
    }

    impl Tree {
        /// The usual tree: `/opt/conn-server` with each release in `releases` a folder with its own binary, and
        /// `current` naming `current`.
        fn with(releases: &[&str], current: &str) -> Self {
            let mut tree = Tree::default();
            tree.dir(ROOT);
            for release in releases {
                tree.dir(&format!("{ROOT}/{release}"));
                tree.file(&format!("{ROOT}/{release}/conn-server"));
            }
            tree.link(CURRENT, current);
            tree
        }

        fn dir(&mut self, path: &str) {
            self.entries.insert(path.into(), Ok(None));
        }

        fn file(&mut self, path: &str) {
            self.entries.insert(path.into(), Ok(Some("binary".into())));
        }

        fn link(&mut self, path: &str, target: &str) {
            self.entries.insert(path.into(), Err(target.into()));
        }

        /// `path` with every link but a final one followed.
        fn resolve(&self, path: &str) -> String {
            let mut resolved = String::new();
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            for (index, part) in parts.iter().enumerate() {
                resolved = format!("{resolved}/{part}");
                if index + 1 < parts.len()
                    && let Some(Err(target)) = self.entries.get(&resolved)
                {
                    let parent = resolved.rsplit_once('/').map_or("", |(parent, _)| parent);
                    resolved = normalize(&format!("{parent}/{target}"));
                }
            }
            resolved
        }
    }

    fn normalize(path: &str) -> String {
        let mut parts: Vec<&str> = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => drop(parts.pop()),
                part => parts.push(part),
            }
        }
        format!("/{}", parts.join("/"))
    }

    impl Releases for Tree {
        fn kind(&mut self, path: &str) -> Result<Option<orbit_incus::FileKind>, String> {
            if self.unreadable.iter().any(|p| p == path) {
                return Err(format!("incus.api_failed: stat {path}"));
            }
            Ok(self
                .entries
                .get(&self.resolve(path))
                .map(|entry| match entry {
                    Ok(None) => orbit_incus::FileKind::Directory,
                    Ok(Some(_)) => orbit_incus::FileKind::File,
                    Err(_) => orbit_incus::FileKind::Symlink,
                }))
        }

        fn current(&mut self) -> Result<Option<String>, String> {
            match self.entries.get(CURRENT) {
                Some(Err(target)) => Ok(Some(target.clone())),
                Some(_) => Err("expected an instance symlink".into()),
                None => Ok(None),
            }
        }

        fn list(&mut self) -> Result<Vec<String>, String> {
            let prefix = format!("{ROOT}/");
            Ok(self
                .entries
                .keys()
                .filter_map(|key| key.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(str::to_owned)
                .collect())
        }

        fn remove(&mut self, path: &str) -> Result<(), String> {
            if self.busy.iter().any(|p| p == path) {
                return Err(format!("incus.api_failed: busy {path}"));
            }
            self.removed.push(path.to_owned());
            let inside = format!("{path}/");
            self.entries
                .retain(|key, _| key != path && !key.starts_with(&inside));
            Ok(())
        }
    }

    fn release(name: &str) -> String {
        format!("{ROOT}/{name}")
    }

    #[test]
    fn pruning_removes_only_older_release_folders_and_survives_a_failed_removal() {
        // Incus reports the link's target resolved against its folder; `install` writes it relative. Both name 0.7.3.
        for current in ["0.7.3", "/opt/conn-server/0.7.3"] {
            let mut tree = Tree::with(&["0.7.2", "0.7.3"], current);
            let pruned = prune_releases_with("0.7.3", &mut tree).unwrap();
            assert_eq!(pruned.removed, ["0.7.2"], "{current}");
            assert!(tree.entries.contains_key(&release("0.7.3/conn-server")));
        }

        let mut tree = Tree::with(
            &["0.4.0", "0.5.0", "0.7.0", "0.7.1", "0.7.3", "1.0.0-rc.1"],
            "0.7.3",
        );
        tree.dir(&release(".stage"));
        tree.dir(&release(".0.6.0"));
        tree.dir(&release("notes"));
        tree.link(&release("current.new"), "0.7.1");
        tree.link(&release("0.6.9"), "0.7.1");
        tree.file(&release("0.6.8"));
        tree.unreadable.push(release("0.5.0"));
        tree.busy.push(release("0.7.0"));
        let pruned = prune_releases_with("0.7.3", &mut tree).unwrap();
        assert_eq!(
            pruned,
            Pruned {
                removed: vec!["0.4.0".into(), "0.7.1".into(), "1.0.0-rc.1".into()],
                failed: vec![
                    (
                        "0.5.0".into(),
                        format!("incus.api_failed: stat {}", release("0.5.0"))
                    ),
                    (
                        "0.7.0".into(),
                        format!("incus.api_failed: busy {}", release("0.7.0"))
                    ),
                ],
            }
        );
        // The active release, `current`, `.stage`, hidden entries, unknown names, links and files stay.
        for kept in [
            "0.7.3/conn-server",
            "current",
            "current.new",
            ".stage",
            ".0.6.0",
            "notes",
            "0.6.9",
            "0.6.8",
            "0.5.0",
            "0.7.0",
        ] {
            assert!(tree.entries.contains_key(&release(kept)), "{kept}");
        }
    }

    #[test]
    fn pruning_keeps_every_release_until_current_names_the_new_one() {
        for current in [
            "0.7.2",
            "/opt/conn-server/0.7.2",
            "/opt/other/0.7.3",
            "/opt/conn-server/0.7.3/",
        ] {
            let mut tree = Tree::with(&["0.7.2", "0.7.3"], current);
            assert!(
                prune_releases_with("0.7.3", &mut tree).is_err(),
                "{current}"
            );
            assert!(tree.removed.is_empty(), "{current}");
        }
        let mut tree = Tree::with(&["0.7.2", "0.7.3"], "0.7.3");
        tree.entries.remove(CURRENT);
        assert!(prune_releases_with("0.7.3", &mut tree).is_err());
        assert!(tree.removed.is_empty());
    }

    #[test]
    fn pruning_keeps_the_release_a_linked_binary_or_folder_still_runs() {
        // An imported seed's `0.7.3/conn-server` links to `0.7.2`'s binary: Incus reads the path as a link and
        // `install` accepts it, but `0.7.2` still backs the running server.
        let mut linked_binary = Tree::with(&["0.7.2"], "0.7.3");
        linked_binary.dir(&release("0.7.3"));
        linked_binary.link(&release("0.7.3/conn-server"), "../0.7.2/conn-server");
        // `0.7.3` itself links to `0.7.2`: through it, `0.7.3/conn-server` reads as a regular file.
        let mut linked_folder = Tree::with(&["0.7.2"], "0.7.3");
        linked_folder.link(&release("0.7.3"), "0.7.2");
        assert_eq!(
            linked_folder.kind(&release("0.7.3/conn-server")),
            Ok(Some(orbit_incus::FileKind::File))
        );
        // `0.7.3` holds a folder named `conn-server`, or nothing.
        let mut binary_folder = Tree::with(&["0.7.2"], "0.7.3");
        binary_folder.dir(&release("0.7.3"));
        binary_folder.dir(&release("0.7.3/conn-server"));
        let mut empty = Tree::with(&["0.7.2"], "0.7.3");
        empty.dir(&release("0.7.3"));
        // An unreadable binary, or `/opt/conn-server` a link elsewhere.
        let mut unreadable = Tree::with(&["0.7.2", "0.7.3"], "0.7.3");
        unreadable.unreadable.push(release("0.7.3/conn-server"));
        let mut linked_root = Tree::with(&[], "0.7.3");
        linked_root.link(ROOT, "/srv/elsewhere");
        for (case, mut tree) in [
            ("linked binary", linked_binary),
            ("linked folder", linked_folder),
            ("binary folder", binary_folder),
            ("empty", empty),
            ("unreadable", unreadable),
            ("linked root", linked_root),
        ] {
            assert!(prune_releases_with("0.7.3", &mut tree).is_err(), "{case}");
            assert!(tree.removed.is_empty(), "{case}");
            if case != "linked root" {
                assert!(
                    tree.entries.contains_key(&release("0.7.2/conn-server")),
                    "{case}"
                );
            }
        }
    }

    fn file_reply(method: &str, path: &str, reply: &str, fake: &orbit_incus::fake::Fake) {
        let headers: &[&str] = if method == "DELETE" {
            &["X-Incus-force: true"]
        } else {
            &[]
        };
        fake.file_exchange(
            &format!(
                "{method} /1.0/instances/instance-12/files?project=orbit-instances&path={} HTTP/1.0",
                path.replace('/', "%2F")
            ),
            headers,
            b"",
            reply.as_bytes(),
        );
    }

    fn kind_reply(kind: &str) -> String {
        format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: {kind}\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\nContent-Length: 0\r\n\r\n"
        )
    }

    /// The exchanges that prove 0.7.3 serves: the folders, the binary and `current`.
    fn expect_active(fake: &orbit_incus::fake::Fake) {
        file_reply("HEAD", ROOT, &kind_reply("directory"), fake);
        file_reply("HEAD", &release("0.7.3"), &kind_reply("directory"), fake);
        file_reply(
            "HEAD",
            &release("0.7.3/conn-server"),
            &kind_reply("file"),
            fake,
        );
        let target = "/opt/conn-server/0.7.3";
        file_reply(
            "GET",
            CURRENT,
            &format!(
                "HTTP/1.0 200 OK\r\nX-Incus-type: symlink\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0777\r\nContent-Length: {}\r\n\r\n{target}",
                target.len()
            ),
            fake,
        );
    }

    #[test]
    fn a_guest_prunes_through_incus_and_a_failure_never_fails_the_caller() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        expect_active(&fake);
        let listing = r#"{"type":"sync","metadata":["0.7.2","0.7.3","current",".stage"]}"#;
        file_reply(
            "GET",
            ROOT,
            &format!(
                "HTTP/1.0 200 OK\r\nX-Incus-type: directory\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\nContent-Length: {}\r\n\r\n{listing}",
                listing.len()
            ),
            &fake,
        );
        file_reply("HEAD", &release("0.7.2"), &kind_reply("directory"), &fake);
        file_reply(
            "DELETE",
            &release("0.7.2"),
            "HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
            &fake,
        );
        prune_releases(&client, "orbit-instances", "instance-12", "0.7.3");
        fake.assert_file_exchanges_finished();

        // Incus fails the listing with a server error (a 404 would read as an empty folder): pruning only warns.
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        expect_active(&fake);
        file_reply(
            "GET",
            ROOT,
            "HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
            &fake,
        );
        let mut guest = GuestReleases {
            client: &client,
            project: "orbit-instances",
            name: "instance-12",
            deadline: Instant::now() + Duration::from_secs(30),
        };
        assert!(prune_releases_with("0.7.3", &mut guest).is_err());
        fake.assert_file_exchanges_finished();

        // The same failure through the caller: it returns, and nothing is removed.
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        expect_active(&fake);
        file_reply(
            "GET",
            ROOT,
            "HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
            &fake,
        );
        prune_releases(&client, "orbit-instances", "instance-12", "0.7.3");
        fake.assert_file_exchanges_finished();
    }
}
