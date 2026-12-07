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
mod shift;

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use super::roles::{Settings, instances, runtime::Flavor};
use incus::{query, run};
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
const AGENT_UID: &str = "2750";
const APP_GID: &str = "33";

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

/// Runs `argv` in the container as root.
fn exec(
    project: &str,
    name: &str,
    secs: u64,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    let mut full = vec!["incus", "exec", "--project", project, name, "--"];
    full.extend_from_slice(argv);
    run(secs, &full, stdin)
}

/// Runs `argv` in the workspace as `agent`.
fn as_agent(
    project: &str,
    name: &str,
    dir: &str,
    secs: u64,
    env: &[String],
    argv: &[&str],
) -> Result<String, String> {
    let mut full = vec![
        "incus",
        "exec",
        "--project",
        project,
        "--cwd",
        dir,
        "--env",
        "HOME=/home/agent",
        "--env",
        "USER=agent",
    ];
    for e in env {
        full.extend(["--env", e]);
    }
    full.extend([name, "--", "runuser", "-u", "agent", "--"]);
    full.extend_from_slice(argv);
    run(secs, &full, None)
}

/// Orbit's Git calls in the workspace start no hooks and no automatic maintenance.
fn git_in_workspace<'a>(rest: &[&'a str]) -> Vec<&'a str> {
    let mut argv = vec![
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
    ];
    argv.extend_from_slice(rest);
    argv
}

fn push_file(
    project: &str,
    name: &str,
    path: &str,
    uid: &str,
    gid: &str,
    mode: &str,
    content: &[u8],
) -> Result<(), String> {
    let target = format!("{name}{path}");
    run(
        60,
        &[
            "incus",
            "file",
            "push",
            "--project",
            project,
            "--create-dirs",
            "--uid",
            uid,
            "--gid",
            gid,
            "--mode",
            mode,
            "-",
            &target,
        ],
        Some(content),
    )
    .map(|_| ())
}

/// A file of the container, or `None` when it does not exist.
fn pull_file(project: &str, name: &str, path: &str) -> Result<Option<String>, String> {
    match exec(project, name, 30, &["test", "-f", path], None) {
        Ok(_) => {}
        Err(_) => return Ok(None),
    }
    let source = format!("{name}{path}");
    run(
        60,
        &["incus", "file", "pull", "--project", project, &source, "-"],
        None,
    )
    .map(Some)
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
    if query(&incus::instance_path(&project, &name))?.is_some() {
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
            s,
            &project,
            &name,
            &container_name(src.instance_id),
            &src.snapshot,
        )?,
    };
    timings.insert("container".into(), json!(seconds(t)));

    let t = Instant::now();
    start_container(&project, &name)?;
    let address = address(&project, &name)?;
    timings.insert("start".into(), json!(seconds(t)));

    let t = Instant::now();
    let commit = checkout(
        &project,
        &name,
        &mirror,
        &branch,
        fetched,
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

/// The branch the origin's `HEAD` names.
fn remote_head(url: &str) -> Result<String, String> {
    let out = run(
        60,
        &["git", "ls-remote", "--symref", "--", url, "HEAD"],
        None,
    )?;
    out.lines()
        .find_map(|l| l.strip_prefix("ref: refs/heads/"))
        .and_then(|l| l.split('\t').next())
        .filter(|b| valid_branch(b))
        .map(str::to_owned)
        .ok_or_else(|| "the origin names no default branch".into())
}

/// Fetches `branch` into the mirror. Returns false when the origin has no such branch, which only a copy accepts.
fn fetch(mirror: &str, url: &str, branch: &str, required: bool) -> Result<bool, String> {
    if !Path::new(mirror).join("HEAD").exists() {
        std::fs::create_dir_all(mirror).map_err(|e| format!("create mirror: {e}"))?;
        run(30, &["git", "init", "--quiet", "--bare", mirror], None)?;
    }
    let refname = format!("refs/heads/{branch}");
    let listed = run(
        60,
        &["git", "ls-remote", "--heads", "--", url, &refname],
        None,
    )?;
    if listed.trim().is_empty() {
        if required {
            return Err(format!("the origin has no branch {branch}"));
        }
        return Ok(false);
    }
    let refspec = format!("+{refname}:{refname}");
    run(
        600,
        &[
            "git",
            "-c",
            "core.hooksPath=/dev/null",
            "-C",
            mirror,
            "fetch",
            "--quiet",
            "--no-tags",
            "--",
            url,
            &refspec,
        ],
        None,
    )?;
    Ok(true)
}

/// Orbit's container settings: an isolated ID map, 4 CPUs, 8 GiB, 4,096 processes, and a 40 GiB root disk where the
/// pool can bound it (a btrfs pool takes no size).
fn config_args(s: &Settings) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = [
        "security.idmap.isolated=true",
        "limits.cpu=4",
        "limits.memory=8GiB",
        "limits.processes=4096",
    ]
    .iter()
    .flat_map(|c| ["--config".to_owned(), (*c).to_owned()])
    .collect();
    let pool = instances::pool(s, FLAVOR);
    let driver = query(&format!("/1.0/storage-pools/{pool}"))?
        .and_then(|p| p["driver"].as_str().map(str::to_owned))
        .ok_or_else(|| format!("pool {pool} not found: add the app-dev role first"))?;
    if driver == "zfs" {
        args.extend(["--device".into(), "root,size=40GiB".into()]);
    }
    Ok(args)
}

fn create_from_image(s: &Settings, project: &str, name: &str) -> Result<&'static str, String> {
    let image = instances::image(s);
    let config = config_args(s)?;
    let mut argv = vec!["incus", "init", "--project", project, &image, name];
    argv.extend(config.iter().map(String::as_str));
    run(600, &argv, None)?;
    Ok("image")
}

/// Copies the seed snapshot: a clone on a ZFS or btrfs pool. The copy gets its own machine id before its first start.
fn copy_seed(
    s: &Settings,
    project: &str,
    name: &str,
    source: &str,
    snapshot: &str,
) -> Result<&'static str, String> {
    let listed = query(&format!(
        "/1.0/instances/{source}/snapshots?project={project}&recursion=1"
    ))?
    .ok_or_else(|| format!("instance.default_seed_missing: {source} not found"))?;
    let held = listed
        .as_array()
        .is_some_and(|rows| rows.iter().any(|r| r["name"] == snapshot));
    if !held {
        return Err(format!(
            "instance.default_seed_moved: {source} has no snapshot {snapshot}"
        ));
    }
    let config = config_args(s)?;
    let from = format!("{source}/{snapshot}");
    let mut argv = vec!["incus", "copy", "--project", project, &from, name];
    argv.extend(config.iter().map(String::as_str));
    run(600, &argv, None)?;
    if let Err(e) = unshift(project, name, source) {
        // A chown may clear modes or capabilities before a restore fails; the copy goes, as in Orbit.
        let _ = run(
            120,
            &["incus", "delete", "--force", "--project", project, name],
            None,
        );
        return Err(format!("instance.clone_idmap_unshift_failed: {e}"));
    }
    // The copy's own machine id, from its Incus UUID, as Orbit's create writes it before the first start.
    let copied = query(&incus::instance_path(project, name))?
        .ok_or_else(|| format!("the copy {name} is missing"))?;
    let id = copied["config"]["volatile.uuid"]
        .as_str()
        .map(|u| u.replace('-', ""))
        .filter(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| format!("the copy {name} has no Incus UUID"))?;
    push_file(
        project,
        name,
        "/etc/machine-id",
        "0",
        "0",
        "0444",
        format!("{id}\n").as_bytes(),
    )?;
    Ok("seed")
}

/// One range of an Incus ID map, as Incus records it in `volatile.last_state.idmap`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Range {
    isuid: bool,
    isgid: bool,
    hostid: u32,
    nsid: u32,
    maprange: u32,
}

impl shift::Map for Range {
    fn back(&self, id: u32) -> Option<u32> {
        (self.hostid <= id && id - self.hostid < self.maprange)
            .then(|| id - self.hostid + self.nsid)
    }
}

fn idmap(instance: &Value) -> Result<Vec<Range>, String> {
    let text = instance
        .pointer("/config/volatile.last_state.idmap")
        .and_then(Value::as_str)
        .unwrap_or("[]");
    serde_json::from_str(text).map_err(|e| format!("invalid idmap: {e}"))
}

/// Shifts a stopped copy's files back when its source's files were shifted (Orbit's `unshift`): Incus copies them as
/// they are on disk but strips the copy's record of the map, so its first start would shift them again from the wrong
/// base. A source on idmapped mounts records no map and needs nothing. Answers whether a file changed.
fn unshift(project: &str, name: &str, source: &str) -> Result<bool, String> {
    let copy =
        query(&incus::instance_path(project, name))?.ok_or_else(|| format!("{name} not found"))?;
    if !idmap(&copy)?.is_empty() {
        return Ok(false);
    }
    let src = query(&incus::instance_path(project, source))?
        .ok_or_else(|| format!("{source} not found"))?;
    let ranges = idmap(&src)?;
    if ranges.is_empty() {
        return Ok(false);
    }
    let pool_name = copy
        .pointer("/expanded_devices/root/pool")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let pool = query(&format!("/1.0/storage-pools/{pool_name}"))?
        .ok_or_else(|| format!("pool {pool_name} not found"))?;
    if pool["driver"] != "btrfs" {
        return Err(format!(
            "instance.clone_idmap_unshift_unsupported: {pool_name}"
        ));
    }
    let base = pool
        .pointer("/config/source")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let root = Path::new(base)
        .join("containers")
        .join(format!("{project}_{name}"))
        .join("rootfs");
    let uids: Vec<&Range> = ranges.iter().filter(|r| r.isuid).collect();
    let gids: Vec<&Range> = ranges.iter().filter(|r| r.isgid).collect();
    shift::back(&root, &uids, &gids).map_err(|e| format!("{}: {e}", root.display()))
}

fn start_container(project: &str, name: &str) -> Result<(), String> {
    run(120, &["incus", "start", "--project", project, name], None)?;
    // Wait for systemd; `degraded` still counts as up.
    let _ = exec(
        project,
        name,
        90,
        &["systemctl", "is-system-running", "--wait"],
        None,
    );
    Ok(())
}

/// The container's IPv4 address on eth0, once DHCP gave it one.
fn address(project: &str, name: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = query(&format!("/1.0/instances/{name}/state?project={project}"))?
            .unwrap_or(Value::Null);
        let found = state["network"]["eth0"]["addresses"]
            .as_array()
            .and_then(|a| a.iter().find(|a| a["family"] == "inet"))
            .and_then(|a| a["address"].as_str())
            .map(str::to_owned);
        if let Some(addr) = found {
            return Ok(addr);
        }
        if Instant::now() >= deadline {
            return Err(format!("container {name} got no IPv4 address within 60s"));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Brings the branch into the workspace through a bundle from the mirror. The default's workspace starts empty; a copy's
/// holds the seed's checkout and moves to its own branch. Returns the checked-out commit.
fn checkout(
    project: &str,
    name: &str,
    mirror: &str,
    branch: &str,
    fetched: bool,
    fresh: bool,
) -> Result<String, String> {
    let git = |args: &[&str]| as_agent(project, name, WORKSPACE, 300, &[], &git_in_workspace(args));
    let refname = format!("refs/heads/{branch}");
    // The commit the branch must hold: the mirror's branch after a fetch, or the seed's commit.
    let expected = if fetched {
        run(
            30,
            &["git", "-C", mirror, "rev-parse", "--verify", &refname],
            None,
        )?
    } else {
        git(&["rev-parse", "HEAD"])?
    };
    let expected = expected.trim().to_owned();
    if fresh {
        git(&["init", "--quiet", "--initial-branch", branch])?;
    }
    if fetched {
        let bundle = format!("/tmp/{name}-{}.bundle", std::process::id());
        let made = run(
            300,
            &[
                "git", "-C", mirror, "bundle", "create", "--quiet", &bundle, &refname,
            ],
            None,
        );
        let pushed = made.and_then(|_| {
            let content = std::fs::read(&bundle).map_err(|e| format!("read bundle: {e}"));
            let _ = std::fs::remove_file(&bundle);
            push_file(
                project,
                name,
                "/tmp/workspace.bundle",
                AGENT_UID,
                AGENT_UID,
                "0600",
                &content?,
            )
        });
        let _ = std::fs::remove_file(&bundle);
        pushed?;
        git(&[
            "fetch",
            "--quiet",
            "--no-tags",
            "/tmp/workspace.bundle",
            &refname,
        ])?;
        git(&["checkout", "--quiet", "-B", branch, "FETCH_HEAD"])?;
        exec(
            project,
            name,
            30,
            &["rm", "-f", "/tmp/workspace.bundle"],
            None,
        )?;
    } else {
        git(&["checkout", "--quiet", "-B", branch])?;
    }
    let head = git(&["rev-parse", "HEAD"])?.trim().to_owned();
    let on = git(&["symbolic-ref", "--short", "HEAD"])?.trim().to_owned();
    if head != expected || on != branch {
        return Err(format!(
            "the workspace is at {head} on {on}, not {expected} on {branch}"
        ));
    }
    Ok(head)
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
        "0",
        "0",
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
    let env = [
        format!("ORBIT_INSTANCE_ID={}", p.instance_id),
        format!("ORBIT_INSTANCE_NAME={}", p.instance_name),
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
            "0",
            "0",
            "0644",
            render::web_config(web, &proxy).as_bytes(),
        )?;
        push_file(
            &project,
            &name,
            &format!("{unit_dir}/{}", n.web_unit()),
            "0",
            "0",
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
                "0",
                "0",
                "0600",
                render::process_env(process).as_bytes(),
            )?;
        }
        push_file(
            &project,
            &name,
            &format!("{unit_dir}/{unit}"),
            "0",
            "0",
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
        None,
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
            None,
        )?;
        exec(
            &project,
            &name,
            30,
            &["rm", "-f", "--", &format!("{unit_dir}/{stale}")],
            None,
        )?;
    }
    exec(&project, &name, 60, &["systemctl", "daemon-reload"], None)?;
    if !units.is_empty() {
        let mut enable = vec!["systemctl", "enable", "--quiet", "--"];
        enable.extend(units.iter().map(String::as_str));
        exec(&project, &name, 60, &enable, None)?;
        let mut restart = vec!["systemctl", "restart", "--"];
        restart.extend(units.iter().map(String::as_str));
        exec(&project, &name, 120, &restart, None)?;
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
    let cidr = run(
        30,
        &["incus", "network", "get", &bridge, "ipv4.address"],
        None,
    )?;
    cidr.trim()
        .split('/')
        .next()
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("bridge {bridge} has no IPv4 address"))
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
                None,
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
    while exec(project, name, 10, &["bash", "-c", &probe], None).is_err() {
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
        None,
    )?;
    let units: Vec<&str> = listed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let snapshots = query(&format!(
        "/1.0/instances/{name}/snapshots?project={project}&recursion=1"
    ))?
    .unwrap_or(json!([]));
    let names: Vec<String> = snapshots
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if !names.contains(&p.snapshot) {
        if !units.is_empty() {
            let mut stop = vec!["systemctl", "stop", "--"];
            stop.extend(&units);
            exec(&project, &name, 120, &stop, None)?;
        }
        let taken = run(
            300,
            &[
                "incus",
                "snapshot",
                "create",
                "--project",
                &project,
                &name,
                &p.snapshot,
            ],
            None,
        );
        if !units.is_empty() {
            let mut start = vec!["systemctl", "start", "--"];
            start.extend(&units);
            exec(&project, &name, 120, &start, None)?;
        }
        taken?;
    }
    for old in names
        .iter()
        .filter(|n| n.starts_with("seed-") && **n != p.snapshot)
    {
        run(
            120,
            &[
                "incus",
                "snapshot",
                "delete",
                "--project",
                &project,
                &name,
                old,
            ],
            None,
        )?;
    }
    Ok(json!({"snapshot": p.snapshot}))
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
    let existed = query(&incus::instance_path(&project, &name))?.is_some();
    if existed {
        run(
            300,
            &["incus", "delete", "--force", "--project", &project, &name],
            None,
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
    fn params_refuse_unknown_members() {
        let err = parse::<DestroyParams>(&json!({"instance_id": 1, "x": 1})).unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn git_calls_run_no_hooks() {
        let argv = git_in_workspace(&["status"]);
        assert_eq!(argv[..3], ["git", "-c", "core.hooksPath=/dev/null"]);
        assert_eq!(argv.last(), Some(&"status"));
    }
}
