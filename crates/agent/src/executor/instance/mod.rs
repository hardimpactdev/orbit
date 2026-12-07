//! The Instance actions: one action per phase of the Gateway's `instance.create`, as Orbit's engine sends one order per
//! machine phase.
//!
//! - `instance.create`: the container, from the Instance image for the Project's default (its seed) or as a copy of the
//!   default's seed snapshot for every other Instance; then its branch, fetched into the node's mirror and checked out in
//!   the workspace, and its `.env`, merged with the values the Gateway rendered.
//! - `instance.run_steps`: the Project's setup steps in the application folder, as `agent`.
//! - `instance.start`: FrankenPHP and the development Project processes as units in the container, started.
//! - `instance.seed`: the default's `seed-<commit>` snapshot, taken with its units stopped; older seeds go.
//! - `instance.destroy`: the container, the node's mirror of its repository and its sleep state.
//! - `instance.connection_environment`: an attached database's or websocket app's keys in `.env` and the container's
//!   path to its server ([`attach`]).
//! - `instance.sleep`, `instance.wake`, `instance.activity`: hibernation (see [`power`]).
//! - `instance.transfer_export`, `instance.transfer_import`, `instance.transfer_restore`: moving the container to
//!   another node (see [`transfer`]).
//!
//! The Gateway sends every value; the agent checks each one's shape and builds every command itself.

mod attach;
mod dotenv;
mod env;
pub(super) mod incus;
pub mod render;

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use super::roles::{Settings, instances, runtime::Flavor};
use incus::{exec, exec_in, push_file};
use orbit_incus::Session;
use render::{Names, Process, Web};

pub use attach::connection_environment;
mod power;
mod rootfs;
mod transfer;
pub use power::{activity, power_discard, power_forget, sleep, wake};
pub use rootfs::container_root;
pub use transfer::{transfer_export, transfer_import, transfer_restore};

/// The workspace inside the container.
const WORKSPACE: &str = instances::WORKSPACE;
/// `agent`, the workspace's owner, and the group the app account shares the files with.
const AGENT_UID: u32 = 2750;
const APP_GID: u32 = 33;

pub(super) const FLAVOR: Flavor = Flavor::Development;

pub(super) fn project(s: &Settings) -> String {
    instances::project(s, FLAVOR)
}

/// The node's bare mirror of an Instance's repository: Git fetches there, never in the container.
fn mirror(s: &Settings, id: u64) -> String {
    format!("{}/instance-repositories/{id}.git", s.lib())
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, String> {
    serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))
}

/// `instance-<id>`, the container of Instance `id`.
pub(super) fn container_name(id: u64) -> String {
    format!("instance-{id}")
}

/// A branch name Git accepts that cannot read as an option or a refspec.
fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 255
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.contains("..")
        && !b.contains("//")
        && !b.ends_with(".lock")
        && b.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
}

/// A seed snapshot, `seed-<commit>`.
fn valid_seed(s: &str) -> bool {
    s.strip_prefix("seed-")
        .is_some_and(|c| (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// An absolute path inside the workspace without `..`.
pub(super) fn in_workspace(p: &str) -> bool {
    (p == WORKSPACE || p.starts_with(&format!("{WORKSPACE}/")))
        && !p.split('/').any(|s| s == "..")
        && !p.contains(['\n', '\r', '\0'])
}

/// Runs `argv` in `dir` as `agent`, through `runuser` so it gets agent's groups.
fn as_agent(
    project: &str,
    name: &str,
    dir: &str,
    secs: u64,
    env: &[(&str, &str)],
    argv: &[&str],
) -> Result<String, String> {
    let mut environment = vec![("HOME", "/home/agent"), ("USER", "agent")];
    environment.extend_from_slice(env);
    let session = Session {
        cwd: Some(dir),
        environment: &environment,
        ..Session::default()
    };
    let mut full = vec!["runuser", "-u", "agent", "--"];
    full.extend_from_slice(argv);
    exec_in(project, name, secs, &session, &full)
}

/// A file of the container, or `None` when it does not exist.
fn pull_file(project: &str, name: &str, path: &str) -> Result<Option<String>, String> {
    Ok(incus::pull_file(project, name, path)?
        .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned()))
}

/// A `orbit-git` failure as an action error; its detail masks any credential.
fn git_error(failure: orbit_git::Failure) -> String {
    format!("{}: {}", failure.code, failure.detail)
}

/// Git as `agent` inside the container.
fn git_at(project: &str, name: &str) -> Value {
    json!({"instance": {"project": project, "name": name}, "user": "agent"})
}

fn seconds(since: Instant) -> f64 {
    (since.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

// ---- instance.create ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateParams {
    instance_id: u64,
    repository_url: String,
    /// The branch to check out; none means the repository's default branch.
    #[serde(default)]
    branch: Option<String>,
    /// The default's seed to copy; none makes the container from the Instance image.
    #[serde(default)]
    source: Option<Source>,
    /// The application folder, which holds `.env`.
    application: String,
    /// The `.env` the Gateway rendered and how it merges into the file already there. Secrets.
    environment: Environment,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Environment {
    content: String,
    #[serde(default)]
    merge: Option<env::Merge>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    instance_id: u64,
    snapshot: String,
}

/// Params [`CreateParams`]. Answers `{container, address, branch, commit, from}`.
pub fn create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: CreateParams = parse(params)?;
    if p.branch.as_deref().is_some_and(|b| !valid_branch(b)) {
        return Err("params.branch is not a branch name".into());
    }
    if p.source.as_ref().is_some_and(|s| !valid_seed(&s.snapshot)) {
        return Err("params.source.snapshot is not seed-<commit>".into());
    }
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    if p.repository_url.starts_with('-') || p.repository_url.contains(['\n', '\0', ' ']) {
        return Err("params.repository_url is not a repository URL".into());
    }
    let s = &ctx.roles;
    let project = project(s);
    let name = container_name(p.instance_id);
    if incus::exists(&project, &name)? {
        return Err(format!("container {name} already exists"));
    }
    let mut timings = serde_json::Map::new();

    // The branch, in the node's mirror. A copy's branch that the origin lacks starts from the seed's commit.
    let t = Instant::now();
    let mirror = mirror(s, p.instance_id);
    let branch = match &p.branch {
        Some(b) => b.clone(),
        None => remote_head(&p.repository_url)?,
    };
    let fetched = fetch(&mirror, &p.repository_url, &branch, p.source.is_none())?;
    timings.insert("fetch".into(), json!(seconds(t)));

    let t = Instant::now();
    let from = match &p.source {
        None => create_from_image(s, &project, &name)?,
        Some(src) => copy_seed(
            &project,
            &name,
            &container_name(src.instance_id),
            &src.snapshot,
        )?,
    };
    timings.insert("container".into(), json!(seconds(t)));

    let t = Instant::now();
    let unshift = p.source.as_ref().map(|src| container_name(src.instance_id));
    start_container(&project, &name, unshift.as_deref())?;
    let address = address(&project, &name)?;
    timings.insert("start".into(), json!(seconds(t)));

    let t = Instant::now();
    let commit = checkout(
        &project,
        &name,
        &mirror,
        &branch,
        fetched.as_deref(),
        p.source.is_none(),
    )?;
    let keys = write_env(
        &project,
        &name,
        &p.application,
        &p.environment,
        p.source.is_none(),
    )?;
    mark_checkout(&ctx.roles, &project, &name, p.instance_id, &commit)?;
    timings.insert("checkout".into(), json!(seconds(t)));

    Ok(json!({
        "container": name,
        "address": address,
        "branch": branch,
        "commit": commit,
        "from": from,
        "environment": keys,
        "seconds": timings,
    }))
}

/// The branch the origin's `HEAD` names (`git ls-remote --symref`; `orbit-git` reads only named refs).
fn remote_head(url: &str) -> Result<String, String> {
    if !url.starts_with("https://") {
        return Err("params.repository_url must be an https URL".into());
    }
    let out = std::process::Command::new("timeout")
        .args(["60", "git", "ls-remote", "--symref", "--", url, "HEAD"])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git ls-remote: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-remote exited with {}: {}",
            out.status,
            incus::tail(&String::from_utf8_lossy(&out.stderr), 3)
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("ref: refs/heads/"))
        .and_then(|l| l.split('\t').next())
        .filter(|b| valid_branch(b))
        .map(str::to_owned)
        .ok_or_else(|| "the origin names no default branch".into())
}

/// Fetches `branch` into the node's mirror, a bare repository made on the first fetch. Answers the commit, or `None` when
/// the origin has no such branch, which only a copy accepts.
fn fetch(mirror: &str, url: &str, branch: &str, required: bool) -> Result<Option<String>, String> {
    if let Some(parent) = Path::new(mirror).parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create mirror folder: {e}"))?;
    }
    let refname = format!("refs/heads/{branch}");
    let fetched = orbit_git::fetch(
        &orbit_git::NodeSystem::new(),
        &json!({"repository": mirror, "source": {"url": {"url": url}}, "ref": refname, "into": refname,
            "create": true}),
    )
    .map_err(git_error)?;
    match fetched.commit {
        None if required => Err(format!("the origin has no branch {branch}")),
        commit => Ok(commit),
    }
}

/// Orbit's container settings: an isolated ID map, 4 CPUs, 8 GiB and 4,096 processes, for a create and a copy alike.
fn settings() -> Value {
    json!({"security.idmap.isolated": "true", "limits.cpu": "4", "limits.memory": "8GiB", "limits.processes": "4096"})
}

/// Makes the container from the Instance image, with [`settings`] and a 40 GiB root disk where the pool can bound it (a
/// btrfs pool takes no size).
fn create_from_image(s: &Settings, project: &str, name: &str) -> Result<&'static str, String> {
    let pool = instances::pool(s, FLAVOR);
    let driver = orbit_incus::pool_read(&json!({"pool": pool, "timeout_ms": 30_000}))
        .map_err(|f| match f.code {
            "incus.pool_missing" => format!("pool {pool} not found: add the app-dev role first"),
            _ => incus::incus_error(f),
        })?
        .driver;
    let mut input = json!({
        "project": project, "name": name, "image": instances::image(s), "timeout_seconds": 600,
        "config": settings(),
    });
    if driver == "zfs" {
        input["root"] = json!({"pool": pool, "size": "40GiB"});
    }
    orbit_incus::instance_create(&input).map_err(incus::incus_error)?;
    Ok("image")
}

/// Copies the seed snapshot: a clone on a ZFS or btrfs pool, with the seed's own configuration and devices. The copy
/// gets its own machine id before its first start, which shifts its files back ([`start_container`]).
fn copy_seed(
    project: &str,
    name: &str,
    source: &str,
    snapshot: &str,
) -> Result<&'static str, String> {
    let seed = incus::instance(project, source)?
        .ok_or_else(|| format!("instance.default_seed_missing: {source} not found"))?;
    if !seed.snapshots.iter().any(|s| s == snapshot) {
        return Err(format!(
            "instance.default_seed_moved: {source} has no snapshot {snapshot}"
        ));
    }
    incus::ensure(
        project,
        name,
        600,
        json!({"state": "stopped", "profiles": ["default"], "config": settings(),
            "source": {"project": project, "instance": source, "snapshot": snapshot}}),
    )?;
    // The copy's own machine id, from its Incus UUID, as Orbit's create writes it before the first start.
    let copied =
        incus::instance(project, name)?.ok_or_else(|| format!("the copy {name} is missing"))?;
    let id = copied
        .config
        .get("volatile.uuid")
        .map(|u| u.replace('-', ""))
        .filter(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| format!("the copy {name} has no Incus UUID"))?;
    push_file(
        project,
        name,
        "/etc/machine-id",
        0,
        0,
        "0444",
        format!("{id}\n").as_bytes(),
    )?;
    Ok("seed")
}

/// Starts the container. A copy of `unshift`'s seed first has its files shifted back by the seed's ID map (Orbit's
/// `unshift`): Incus copies them as they are on disk but drops the copy's record of the map, so the first start would
/// shift them again from the wrong base. A failed unshift deletes the copy, as in Orbit.
fn start_container(project: &str, name: &str, unshift: Option<&str>) -> Result<(), String> {
    let mut order = json!({"state": "running"});
    if let Some(source) = unshift {
        order["unshift"] = json!({"project": project, "instance": source});
    }
    if let Err(e) = incus::ensure(project, name, 120, order) {
        if unshift.is_some() && e.starts_with("incus.idmap_unshift") {
            let _ = incus::ensure(
                project,
                name,
                120,
                json!({"state": "absent", "force": true}),
            );
            return Err(format!("instance.clone_idmap_unshift_failed: {e}"));
        }
        return Err(e);
    }
    // Wait for systemd; `degraded` still counts as up.
    let _ = exec(
        project,
        name,
        90,
        &["systemctl", "is-system-running", "--wait"],
    );
    Ok(())
}

/// The container's IPv4 address on eth0, once DHCP gave it one.
fn address(project: &str, name: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(addr) = incus::address(project, name)? {
            return Ok(addr);
        }
        if Instant::now() >= deadline {
            return Err(format!("container {name} got no IPv4 address within 60s"));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The branch a fresh workspace's `HEAD` names until the checkout; no Instance branch is valid under this name.
const UNBORN: &str = "orbit/unborn";

/// Brings the branch into the workspace through a bundle from the mirror: fetched into `refs/remotes/origin/<branch>` and
/// checked out with `orbit-git` as `agent`. The default's workspace starts empty; a copy's holds the seed's checkout and
/// moves to its own branch, at `fetched`, or at the seed's commit when the origin lacks the branch. Returns the commit.
fn checkout(
    project: &str,
    name: &str,
    mirror: &str,
    branch: &str,
    fetched: Option<&str>,
    fresh: bool,
) -> Result<String, String> {
    let system = orbit_git::NodeSystem::new();
    let at = git_at(project, name);
    // A fresh workspace starts on an unborn placeholder branch: `orbit-git` makes the real branch at its commit and refuses
    // a `HEAD` that already names the wanted branch without one. The placeholder never holds a commit, so it leaves no ref.
    if fresh {
        as_agent(
            project,
            name,
            WORKSPACE,
            60,
            &[],
            &["git", "init", "--quiet", "--initial-branch", UNBORN],
        )?;
    }
    let order = match fetched {
        Some(commit) => {
            let refname = format!("refs/heads/{branch}");
            let remote = format!("refs/remotes/origin/{branch}");
            let bundle = format!("/tmp/{name}-{}.bundle", std::process::id());
            let made = orbit_git::bundle_ensure(
                &system,
                &json!({"repository": mirror, "ref": refname, "path": bundle, "mode": "0600"}),
            )
            .map_err(git_error);
            let pushed = made.and_then(|_| {
                incus::push_node_file(
                    project,
                    name,
                    &bundle,
                    "/tmp/workspace.bundle",
                    (AGENT_UID, AGENT_UID, "0600"),
                )
            });
            let _ = std::fs::remove_file(&bundle);
            pushed?;
            let into = orbit_git::fetch(
                &system,
                &json!({"repository": WORKSPACE, "source": {"bundle": {"path": "/tmp/workspace.bundle"}},
                    "ref": refname, "into": remote, "at": at}),
            )
            .map_err(git_error);
            incus::remove_file(project, name, "/tmp/workspace.bundle")?;
            if into?.commit.as_deref() != Some(commit) {
                return Err(format!("the bundle did not bring {commit}"));
            }
            json!({"worktree": WORKSPACE, "branch": branch, "start": remote, "reset": commit,
                "destructive": true, "at": at})
        }
        None => {
            let read = orbit_git::worktree_read(
                &system,
                &json!({"worktree": WORKSPACE, "counts_only": true, "at": at}),
            )
            .map_err(git_error)?;
            let head = serde_json::to_value(read).map_err(|e| e.to_string())?["head"]
                .as_str()
                .map(str::to_owned)
                .ok_or("the seed's workspace has no commit")?;
            json!({"worktree": WORKSPACE, "branch": branch, "start": head, "at": at})
        }
    };
    let done = orbit_git::checkout(&system, &order).map_err(git_error)?;
    match (done.branch.as_deref(), done.head) {
        (Some(on), Some(head)) if on == branch => Ok(head),
        (on, head) => Err(format!(
            "the workspace is at {head:?} on {on:?}, not on {branch}"
        )),
    }
}

/// Records which Instance the workspace was checked out for and at which commit (Orbit's `workspace-checkout` mark).
fn mark_checkout(
    s: &Settings,
    project: &str,
    name: &str,
    id: u64,
    commit: &str,
) -> Result<(), String> {
    let mark = json!({"instance_id": id, "commit": commit}).to_string() + "\n";
    push_file(
        project,
        name,
        &format!("/var/lib/{}/workspace-checkout", s.prefix),
        0,
        0,
        "0600",
        mark.as_bytes(),
    )
}

/// The `.git/info/exclude` line of a workspace path, with Git's pattern characters escaped.
fn exclude_line(relative: &str) -> String {
    let mut line = String::from("/");
    for c in relative.chars() {
        if "\\*?[".contains(c) {
            line.push('\\');
        }
        line.push(c);
    }
    line
}

/// Writes `.env`: the file already there (a copy's from its seed), else the checkout's `.env.example`, merged with the
/// Gateway's render (Orbit's merge: the keys the Instance owns from the render, dropped and credential keys removed, the
/// default's hosts rewritten); and keeps `.env` out of Git. Answers the merge's key names, never a value.
fn write_env(
    project: &str,
    name: &str,
    app: &str,
    rendered: &Environment,
    fresh: bool,
) -> Result<Value, String> {
    let path = format!("{app}/.env");
    let base = match pull_file(project, name, &path)? {
        Some(existing) => existing,
        None if fresh => {
            pull_file(project, name, &format!("{app}/.env.example"))?.unwrap_or_default()
        }
        None => String::new(),
    };
    let (merged, keys) = env::merge(&base, &rendered.content, rendered.merge.as_ref());
    push_file(
        project,
        name,
        &path,
        AGENT_UID,
        APP_GID,
        "0640",
        merged.as_bytes(),
    )?;
    let exclude = format!("{WORKSPACE}/.git/info/exclude");
    let held = pull_file(project, name, &exclude)?.unwrap_or_default();
    let rel = path
        .strip_prefix(&format!("{WORKSPACE}/"))
        .unwrap_or(".env");
    let entry = exclude_line(rel);
    if !held.lines().any(|l| l.trim() == entry) {
        let mut next = held;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(&entry);
        next.push('\n');
        push_file(
            project,
            name,
            &exclude,
            AGENT_UID,
            AGENT_UID,
            "0644",
            next.as_bytes(),
        )?;
    }
    serde_json::to_value(keys).map_err(|e| e.to_string())
}

// ---- instance.run_steps ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunStepsParams {
    instance_id: u64,
    instance_name: String,
    directory: String,
    steps: Vec<SetupStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupStep {
    name: String,
    /// A bash script. It may hold secrets: it never reaches a log or an error.
    command: String,
    timeout_seconds: u64,
}

/// Runs each setup step in order in the application folder, as `agent`, under `bash -eu` within its timeout. Its standard
/// output is dropped, as in Orbit; a failing step stops the run with the tail of its standard error.
pub fn run_steps(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: RunStepsParams = parse(params)?;
    if !in_workspace(&p.directory) {
        return Err("params.directory must be inside the workspace".into());
    }
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    let id = p.instance_id.to_string();
    let env = [
        ("ORBIT_INSTANCE_ID", id.as_str()),
        ("ORBIT_INSTANCE_NAME", p.instance_name.as_str()),
    ];
    let mut report = Vec::new();
    for step in &p.steps {
        if !(1..=540).contains(&step.timeout_seconds) {
            return Err(format!("setup step {}: timeout out of range", step.name));
        }
        let t = Instant::now();
        let secs = step.timeout_seconds.to_string();
        let argv = [
            "timeout",
            "--kill-after=10",
            &secs,
            "bash",
            "-eu",
            "-c",
            "exec >/dev/null; eval \"$1\"",
            "bash",
            &step.command,
        ];
        as_agent(
            &project,
            &name,
            &p.directory,
            step.timeout_seconds + 30,
            &env,
            &argv,
        )
        .map_err(|e| format!("setup step {} failed: {e}", step.name))?;
        report.push(json!({"name": step.name, "seconds": seconds(t)}));
    }
    Ok(json!({"steps": report}))
}

// ---- instance.start ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartParams {
    instance_id: u64,
    /// FrankenPHP's root and application folder; none for a Project that serves no web.
    #[serde(default)]
    web: Option<Web>,
    /// The development Project processes. Their environment values are secrets.
    #[serde(default)]
    processes: Vec<Process>,
}

/// Installs FrankenPHP and the Process units, removes Process units the Project no longer has, and (re)starts every unit,
/// then waits until each is active and FrankenPHP answers. Answers `{address, units, web_port}`.
pub fn start(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: StartParams = parse(params)?;
    for process in &p.processes {
        process.check()?;
    }
    if let Some(w) = &p.web
        && (!in_workspace(&w.root) || !in_workspace(&w.application))
    {
        return Err("params.web paths must be inside the workspace".into());
    }
    let s = &ctx.roles;
    let project = project(s);
    let name = container_name(p.instance_id);
    let path = instances::path(s, FLAVOR);
    let php_bin = instances::php_bin(s, FLAVOR);
    let n = Names {
        prefix: &s.prefix,
        path: &path,
        php_bin: &php_bin,
    };
    let unit_dir = "/etc/systemd/system";
    let mut units = Vec::new();

    if let Some(web) = &p.web {
        let proxy = bridge_gateway(s)?;
        push_file(
            &project,
            &name,
            &n.web_config(),
            0,
            0,
            "0644",
            render::web_config(web, &proxy).as_bytes(),
        )?;
        push_file(
            &project,
            &name,
            &format!("{unit_dir}/{}", n.web_unit()),
            0,
            0,
            "0644",
            render::web_unit(&n, web).as_bytes(),
        )?;
        units.push(n.web_unit());
    }
    let mut wanted = Vec::new();
    for process in &p.processes {
        let command = resolve(s, &process.command);
        let unit = n.process_unit(process);
        if !process.environment.is_empty() {
            push_file(
                &project,
                &name,
                &n.process_env(process),
                0,
                0,
                "0600",
                render::process_env(process).as_bytes(),
            )?;
        }
        push_file(
            &project,
            &name,
            &format!("{unit_dir}/{unit}"),
            0,
            0,
            "0644",
            render::process_unit(&n, process, &command).as_bytes(),
        )?;
        wanted.push(unit.clone());
        units.push(unit);
    }
    // A copy holds its seed's units; any the Project no longer defines goes.
    let listed = exec(
        &project,
        &name,
        30,
        &[
            "sh",
            "-c",
            "cd /etc/systemd/system && ls -1 -- \"$1\"*.service 2>/dev/null || true",
            "sh",
            &n.process_unit_prefix(),
        ],
    )?;
    for stale in listed
        .lines()
        .map(str::trim)
        .filter(|u| !u.is_empty() && !wanted.iter().any(|w| w == u))
    {
        exec(
            &project,
            &name,
            60,
            &["systemctl", "disable", "--now", "--quiet", "--", stale],
        )?;
        exec(
            &project,
            &name,
            30,
            &["rm", "-f", "--", &format!("{unit_dir}/{stale}")],
        )?;
    }
    exec(&project, &name, 60, &["systemctl", "daemon-reload"])?;
    if !units.is_empty() {
        let mut enable = vec!["systemctl", "enable", "--quiet", "--"];
        enable.extend(units.iter().map(String::as_str));
        exec(&project, &name, 60, &enable)?;
        let mut restart = vec!["systemctl", "restart", "--"];
        restart.extend(units.iter().map(String::as_str));
        exec(&project, &name, 120, &restart)?;
    }
    wait_active(&project, &name, &units)?;
    if p.web.is_some() {
        wait_port(&project, &name, render::WEB_PORT)?;
    }
    Ok(json!({
        "address": address(&project, &name)?,
        "units": units,
        "web_port": p.web.as_ref().map(|_| render::WEB_PORT),
    }))
}

/// A bare program name resolves to the runtime folder's PHP build or programs, as Orbit's container commands do; any
/// other name stays for systemd's own search path.
fn resolve(s: &Settings, command: &[String]) -> Vec<String> {
    let mut out = command.to_vec();
    if let Some(first) = out.first_mut()
        && !first.contains('/')
    {
        let candidates = [
            format!("{}/{first}", instances::php_bin(s, FLAVOR)),
            format!(
                "{}/current/bin/{first}",
                super::roles::runtime::root(s, FLAVOR)
            ),
        ];
        if let Some(found) = candidates.into_iter().find(|c| Path::new(c).exists()) {
            *first = found;
        }
    }
    out
}

/// The bridge's own address, the one the node's Caddy reaches containers from.
fn bridge_gateway(s: &Settings) -> Result<String, String> {
    let bridge = instances::bridge(s);
    incus::bridge_address(&bridge)?.ok_or_else(|| format!("bridge {bridge} has no IPv4 address"))
}

fn wait_active(project: &str, name: &str, units: &[String]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    for unit in units {
        loop {
            if exec(
                project,
                name,
                15,
                &["systemctl", "is-active", "--quiet", "--", unit],
            )
            .is_ok()
            {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!("{unit} did not become active within 30s"));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    Ok(())
}

fn wait_port(project: &str, name: &str, port: u16) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    while exec(project, name, 10, &["bash", "-c", &probe]).is_err() {
        if Instant::now() >= deadline {
            return Err(format!("nothing answers on port {port} within 30s"));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

// ---- instance.seed ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedParams {
    instance_id: u64,
    snapshot: String,
}

/// Takes the default's seed with its units stopped, then starts them again and deletes older seeds. Answers `{snapshot}`.
pub fn seed(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: SeedParams = parse(params)?;
    if !valid_seed(&p.snapshot) {
        return Err("params.snapshot is not seed-<commit>".into());
    }
    let s = &ctx.roles;
    let project = project(s);
    let name = container_name(p.instance_id);
    let pattern = format!("{}-*.service", s.prefix);
    let listed = exec(
        &project,
        &name,
        30,
        &[
            "systemctl",
            "list-units",
            "--plain",
            "--no-legend",
            "--state=active",
            "--",
            &pattern,
        ],
    )?;
    let units: Vec<&str> = listed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let names = incus::instance(&project, &name)?
        .ok_or_else(|| format!("container {name} not found"))?
        .snapshots;
    if !names.contains(&p.snapshot) {
        if !units.is_empty() {
            let mut stop = vec!["systemctl", "stop", "--"];
            stop.extend(&units);
            exec(&project, &name, 120, &stop)?;
        }
        let taken = snapshot(&project, &name, &p.snapshot, "present");
        if !units.is_empty() {
            let mut start = vec!["systemctl", "start", "--"];
            start.extend(&units);
            exec(&project, &name, 120, &start)?;
        }
        taken?;
    }
    for old in names
        .iter()
        .filter(|n| n.starts_with("seed-") && **n != p.snapshot)
    {
        snapshot(&project, &name, old, "absent")?;
    }
    Ok(json!({"snapshot": p.snapshot}))
}

/// One snapshot of the container, `present` or `absent`.
fn snapshot(project: &str, name: &str, snapshot: &str, state: &str) -> Result<u32, String> {
    let mut order = json!({
        "project": project, "instance": name, "name": snapshot, "state": state, "timeout_ms": 300_000,
    });
    // A seed is a stopped-units filesystem snapshot, never the running state.
    if state == "present" {
        order["stateful"] = json!(false);
    }
    orbit_incus::snapshot_ensure(&order).map_err(incus::incus_error)
}

// ---- instance.destroy ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DestroyParams {
    instance_id: u64,
}

/// Deletes the container with its snapshots and the node's mirror. Answers `{container, removed}`; a container that is
/// already gone counts as removed.
pub fn destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: DestroyParams = parse(params)?;
    let s = &ctx.roles;
    let project = project(s);
    let name = container_name(p.instance_id);
    let existed = incus::exists(&project, &name)?;
    if existed {
        incus::ensure(
            &project,
            &name,
            300,
            json!({"state": "absent", "force": true}),
        )?;
    }
    let mirror = mirror(s, p.instance_id);
    match std::fs::remove_dir_all(&mirror) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove mirror: {e}")),
    }
    // A slept Instance's plan, limits record, asleep marker and access logs go with its container.
    power_forget(ctx, p.instance_id)?;
    Ok(json!({"container": name, "removed": existed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes() {
        assert!(valid_branch("main"));
        assert!(valid_branch("feature/x-1"));
        for bad in ["", "-x", "a..b", "a b", "x.lock", "/a", "a/"] {
            assert!(!valid_branch(bad), "{bad}");
        }
        assert!(valid_seed("seed-0123abc"));
        assert!(!valid_seed("seed-xyz1234"));
        assert!(!valid_seed("next-0123abc"));
        assert!(in_workspace("/srv/workspace/apps/web"));
        assert!(!in_workspace("/srv/workspace/../etc"));
        assert!(!in_workspace("/srv/workspaces"));
        assert_eq!(container_name(7), "instance-7");
        assert_eq!(exclude_line(".env"), "/.env");
        assert_eq!(exclude_line("apps/[x]/.env"), "/apps/\\[x]/.env");
    }

    #[test]
    fn the_placeholder_branch_is_never_an_instance_branch_name_git_would_hold() {
        // Valid for Git, so `git init` takes it; it cannot be asked for as an Instance branch that is also unborn there.
        assert!(valid_branch(UNBORN));
        assert_ne!(UNBORN, "main");
    }

    #[test]
    fn params_refuse_unknown_members() {
        let err = parse::<DestroyParams>(&json!({"instance_id": 1, "x": 1})).unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }
}
