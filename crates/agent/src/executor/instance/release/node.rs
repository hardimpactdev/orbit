//! The node's release containers and files as [`Releases`]: Incus through `orbit-incus` and, where it has no primitive
//! (volumes, snapshots of a running container, device overrides, deletes), the `incus` client, as Orbit's
//! `release-container.py` did. Ported from that script (`candidate`, `wake`, `rest`, `resume`, `retire`, `address`) and
//! from `instance-release-guest.py` (`checkout`, `links`, `digest`).

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::super::super::Context;
use super::super::super::processes::{self, container::Container};
use super::super::super::roles::{Settings, instances, runtime::Flavor};
use super::super::super::{route, schedules};
use super::super::attach;
use super::super::phases::Step;
use super::super::power;
use super::super::render::{self, Names};
use super::super::{
    AGENT_UID, APP_GID, WORKSPACE, address, as_agent, bridge_gateway, create_from_image, exec,
    fetch, git_error, incus, machine::mirror_git, own_machine_id, pull_file, push_file, snapshot,
    start_container, wait_active, wait_systemd,
};
use super::ReleaseParams;
use super::flow::{Inventory, Journal, Record, Releases, Unit, UnitState, short};

const FLAVOR: Flavor = Flavor::Production;
/// Each release container's identity, as Orbit's `user.orbit.release.*` keys.
const KEY: &str = "user.orbit.release.";
/// Where the shared volume is mounted in every release container.
const SHARED: &str = "/srv/shared";
/// The answer of a production Route before its first release.
const UNAVAILABLE: &str = "respond \"Orbit Route unavailable\" 503\n";

fn project(s: &Settings) -> String {
    instances::project(s, FLAVOR)
}

fn prep_name(id: u64) -> String {
    format!("prepare-instance-{id}")
}

fn release_name(id: u64, sha: &str) -> String {
    format!("instance-{id}-{}", short(sha))
}

fn volume_name(id: u64) -> String {
    format!("instance-{id}-shared")
}

/// The node's files of one production Instance.
pub struct Paths {
    pub root: PathBuf,
    pub private: PathBuf,
}

impl Paths {
    pub fn new(s: &Settings, id: u64) -> Self {
        let root = PathBuf::from(route::production(s)).join(id.to_string());
        let private = root.join(".release");
        Self { root, private }
    }

    fn make(&self) -> Result<(), String> {
        make_dir(self.root.parent().ok_or("no production folder")?, 0o755)?;
        make_dir(&self.root, 0o755)?;
        make_dir(&self.private, 0o700)
    }

    fn upstream(&self) -> PathBuf {
        self.root.join("upstream.caddy")
    }

    /// Writes the 503 answer unless a release already wrote the file. Answers the file's path.
    pub fn ensure_upstream(&self) -> Result<String, String> {
        self.make()?;
        let path = self.upstream();
        if !path.exists() {
            atomic(&path, UNAVAILABLE.as_bytes(), 0o644)?;
        }
        Ok(path.display().to_string())
    }
}

fn make_dir(path: &Path, mode: u32) -> Result<(), String> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", path.display())),
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

/// Replaces `path` whole through a candidate only this write creates (see [`orbit_host::file_publish`]).
fn atomic(path: &Path, content: &[u8], mode: u32) -> Result<(), String> {
    orbit_host::file_publish(path, content, orbit_host::FileMode { owner: None, mode })
        .map_err(|e| format!("replace {}: {e}", path.display()))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            format!(
                "deployment.selection_invalid: {} is not readable: {e}",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let mut text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    text.push('\n');
    atomic(path, text.as_bytes(), 0o600)
}

/// An exclusive `flock` held until the guard drops.
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: the descriptor belongs to the open file this guard owns.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn lock(path: &Path) -> Result<Lock, String> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(60);
    // SAFETY: flock on a descriptor this function owns; LOCK_NB never blocks.
    while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if Instant::now() >= deadline {
            return Err("deployment.resource_busy: another release holds the Instance".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(Lock(f))
}

/// Whether `incus config device list` output names `device`.
fn has_device(listed: &str, device: &str) -> bool {
    listed.lines().any(|l| l.trim() == device)
}

/// The `incus` client in the releases project.
fn cli(s: &Settings, secs: u64, args: &[&str]) -> Result<String, String> {
    let project = project(s);
    let mut argv = vec!["incus", args[0], "--project", project.as_str()];
    argv.extend_from_slice(&args[1..]);
    incus::command(secs, &argv)
}

/// Makes the Instance's custom volume on the releases pool, once. Answers its name.
pub fn ensure_volume(s: &Settings, id: u64) -> Result<String, String> {
    let name = volume_name(id);
    orbit_incus::volume_ensure(&json!({
        "project": project(s), "pool": instances::pool(s, FLAVOR), "name": name, "state": "present",
        "timeout_ms": 120_000,
    }))
    .map_err(incus::incus_error)?;
    Ok(name)
}

/// Every release container, the volume, the mirror and the node's files of the Instance.
pub fn destroy(s: &Settings, id: u64) -> Result<Value, String> {
    let listed = cli(s, 60, &["list", "--format", "json"])?;
    let all: Value = serde_json::from_str(&listed).map_err(|e| format!("incus list: {e}"))?;
    let release = format!("instance-{id}-");
    let mut removed = Vec::new();
    for name in all
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["name"].as_str())
    {
        let mine = name == prep_name(id)
            || name.strip_prefix(&release).is_some_and(|rest| {
                rest.len() == 12 && rest.bytes().all(|b| b.is_ascii_hexdigit())
            });
        if mine {
            // The client: `orbit-incus` keeps an instance that attaches a custom volume.
            cli(s, 300, &["delete", name, "--force"])?;
            removed.push(name.to_owned());
        }
    }
    let pool = instances::pool(s, FLAVOR);
    let volume = volume_name(id);
    // Its data goes with the Instance; no snapshot or backup of it is ever taken.
    orbit_incus::volume_ensure(&json!({
        "project": project(s), "pool": pool, "name": volume, "state": "absent", "timeout_ms": 300_000,
    }))
    .map_err(incus::incus_error)?;
    let paths = Paths::new(s, id);
    for dir in [paths.root, PathBuf::from(mirror(s, id))] {
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {}: {e}", dir.display())),
        }
    }
    power::forget_production(s, id, &removed);
    Ok(json!({"removed": removed, "volume": volume}))
}

/// Reads production Instance `id`'s live release container from its `live` symlink without taking `.release/lock`.
/// Callers in `power.rs` hold `power.lock(id)` so they serialize with `route_switch` without deadlocking.
pub fn live_container_unlocked(s: &Settings, id: u64) -> Result<Option<(String, String)>, String> {
    let link = Paths::new(s, id).root.join("live");
    match fs::read_link(&link) {
        Ok(target) => {
            let target = target.to_string_lossy().into_owned();
            let prefix = format!("instance-{id}-");
            if !target.starts_with(&prefix) {
                return Err(
                    "deployment.selection_invalid: the live link names another Instance".into(),
                );
            }
            Ok(Some((project(s), target)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read the live link: {e}")),
    }
}

fn mirror(s: &Settings, id: u64) -> String {
    format!("{}/release-repositories/{id}.git", s.lib())
}

/// `instance.capacity_read`: the figures Orbit's capacity check reads on the node, for the Gateway's arithmetic. A
/// running container's memory is its cgroup's charge less its file cache, plus its swap; a stopped one holds none.
pub fn capacity_read(ctx: &Context, params: &Value) -> Result<Value, String> {
    let id = params["instance_id"]
        .as_u64()
        .filter(|i| *i > 0)
        .ok_or("params.instance_id is required")?;
    let s = &ctx.roles;
    let meminfo = fs::read_to_string("/proc/meminfo")
        .map_err(|e| format!("deployment.node_capacity: {e}"))?;
    let field = |key: &str| -> Result<u64, String> {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kb| kb * 1024)
            .ok_or_else(|| format!("deployment.node_capacity: no {key} in /proc/meminfo"))
    };
    let swaps = fs::read_to_string("/proc/swaps").unwrap_or_default();
    let pool = instances::pool(s, FLAVOR);
    let resources: Value = serde_json::from_str(&incus::command(
        30,
        &[
            "incus",
            "query",
            &format!("/1.0/storage-pools/{pool}/resources"),
        ],
    )?)
    .map_err(|e| format!("deployment.node_capacity: {e}"))?;
    let inventory: Inventory =
        read_json(&Paths::new(s, id).private.join("inventory.json"))?.unwrap_or_default();
    let project = project(s);

    let measure = |name: &str| -> Result<Value, String> {
        let Some(c) = incus::read(&project, name)? else {
            return Ok(Value::Null);
        };
        let limit = c["expanded_config"]["limits.memory"]
            .as_str()
            .map(str::to_owned);
        if c["status"] == "Stopped" {
            return Ok(json!({"status": "Stopped", "held": 0, "swap": 0, "limit": limit}));
        }
        let group = format!("/sys/fs/cgroup/lxc.payload.{project}_{name}");
        let read =
            |f: &str| fs::read_to_string(format!("{group}/{f}")).map_err(|e| format!("{f}: {e}"));
        let stat = read("memory.stat")
            .map_err(|e| format!("deployment.node_capacity: cannot measure {name}: {e}"))?;
        let stat_of = |k: &str| {
            stat.lines()
                .find_map(|l| {
                    l.strip_prefix(k)?
                        .strip_prefix(' ')?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
                .unwrap_or(0)
        };
        let current: u64 = read("memory.current")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .ok_or_else(|| format!("deployment.node_capacity: cannot measure {name}"))?;
        let swap: u64 = read("memory.swap.current")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let held = current.saturating_sub(stat_of("active_file") + stat_of("inactive_file"));
        Ok(json!({"status": c["status"], "held": held, "swap": swap, "limit": limit}))
    };
    let live = match &inventory.live {
        Some(sha) => measure(&release_name(id, sha))?,
        None => Value::Null,
    };
    let record: Option<Record> = match &inventory.live {
        Some(sha) => read_json(
            &Paths::new(s, id)
                .private
                .join(format!("{}.json", release_name(id, sha))),
        )?,
        None => None,
    };
    Ok(json!({
        "mem_available": field("MemAvailable")?,
        "swap_free": field("SwapFree")?,
        "swap": swaps.lines().count() > 1,
        "pool": {"total": resources["space"]["total"], "used": resources["space"]["used"]},
        "preparation": measure(&prep_name(id))?,
        "live": live,
        "live_build_bytes": record.map(|r| r.build_bytes),
    }))
}

/// One production Instance's release containers and files, for one action.
pub struct Node<'a> {
    ctx: &'a Context,
    id: u64,
    project: String,
    paths: Paths,
    plan: Option<&'a ReleaseParams>,
}

impl<'a> Node<'a> {
    pub fn new(ctx: &'a Context, id: u64, plan: Option<&'a ReleaseParams>) -> Result<Self, String> {
        let paths = Paths::new(&ctx.roles, id);
        paths.make()?;
        Ok(Self {
            ctx,
            id,
            project: project(&ctx.roles),
            paths,
            plan,
        })
    }

    /// The releases project and the container the live link names.
    pub fn live_container(&mut self) -> Result<Option<(String, String)>, String> {
        Ok(self
            .live_link()?
            .map(|sha| (self.project.clone(), format!("instance-{}-{sha}", self.id))))
    }

    /// The Instance's release lock (`.release/lock`), held for the whole action.
    pub fn lock(&self) -> Result<Lock, String> {
        lock(&self.paths.private.join("lock"))
    }

    fn s(&self) -> &Settings {
        &self.ctx.roles
    }

    fn plan(&self) -> Result<&'a ReleaseParams, String> {
        self.plan
            .ok_or_else(|| "this action has no release plan".into())
    }

    fn prep(&self) -> String {
        prep_name(self.id)
    }

    pub fn name(&self, sha: &str) -> String {
        release_name(self.id, sha)
    }

    fn sha(&self) -> Result<&'a str, String> {
        Ok(&self.plan()?.commit)
    }

    fn operation(&self) -> Result<&'a str, String> {
        Ok(&self.plan()?.operation)
    }

    fn record_path(&self, sha: &str) -> PathBuf {
        self.paths.private.join(format!("{}.json", self.name(sha)))
    }

    fn web_unit(&self) -> String {
        format!("{}-frankenphp.service", self.s().prefix)
    }

    /// Writes the Gateway's `.env` into the live release and refreshes its runtime (Orbit's production `env:sync`): when
    /// the release caches its configuration, `php artisan config:cache` again as `agent`; then the web server reloads
    /// (a fresh PHP worker reads the new values), and the running Processes in `restart` restart. Answers the live commit,
    /// whether the cache was built, and the restarted units.
    pub fn sync_environment(
        &mut self,
        application: &str,
        environment: &str,
        restart: &[String],
    ) -> Result<Value, String> {
        let failed = |e: String| format!("env.runtime_refresh_failed: {e}");
        let live = Releases::inventory(self)?
            .live
            .ok_or_else(|| failed("the Instance has no live release".into()))?;
        let name = self.name(&live);
        if self.status(&name)?.as_deref() != Some("Running") {
            return Err("process.target_inactive: the live release is not running".into());
        }
        push_file(
            &self.project,
            &name,
            &format!("{application}/.env"),
            AGENT_UID,
            APP_GID,
            "0640",
            environment.as_bytes(),
        )?;
        let cached = format!("{application}/bootstrap/cache/config.php");
        let cache = pull_file(&self.project, &name, &cached)?.is_some();
        if cache {
            as_agent(
                &self.project,
                &name,
                application,
                120,
                &[],
                &["php", "artisan", "config:cache", "--no-interaction"],
            )
            .map_err(|e| failed(format!("config:cache: {e}")))?;
        }
        exec(
            &self.project,
            &name,
            60,
            &["systemctl", "reload-or-restart", &self.web_unit()],
        )
        .map_err(|e| failed(format!("web server reload: {e}")))?;
        let mut restarted = Vec::new();
        for unit in restart {
            let active = exec(&self.project, &name, 30, &["systemctl", "is-active", unit])
                .is_ok_and(|o| o.trim() == "active");
            if !active {
                continue;
            }
            exec(&self.project, &name, 120, &["systemctl", "restart", unit])
                .map_err(|e| failed(format!("restart {unit}: {e}")))?;
            restarted.push(unit.clone());
        }
        Ok(json!({
            "live": live,
            "runtime": if cache { "refreshed" } else { "uncached" },
            "restarted": restarted,
        }))
    }

    fn sh(&self, name: &str, secs: u64, script: &str, args: &[&str]) -> Result<String, String> {
        let mut argv = vec!["bash", "-euc", script, "bash"];
        argv.extend_from_slice(args);
        exec(&self.project, name, secs, &argv)
    }

    fn config_set(&self, name: &str, pairs: &[(&str, &str)]) -> Result<(), String> {
        let kv: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut args = vec!["config", "set", name];
        args.extend(kv.iter().map(String::as_str));
        cli(self.s(), 60, &args).map(drop)
    }

    fn status(&self, name: &str) -> Result<Option<String>, String> {
        Ok(incus::instance(&self.project, name)?.map(|c| c.status))
    }

    /// Starts `name` and waits for its systemd; `degraded` counts as up.
    fn start(&self, name: &str) -> Result<(), String> {
        incus::ensure(&self.project, name, 120, json!({"state": "running"}))?;
        wait_systemd(&self.project, name)
    }

    /// The `.env`, FrankenPHP's configuration and unit, and the Processes (installed stopped and disabled) in `name`.
    /// Answers the Processes' units and whether each runs.
    fn install(&self, name: &str) -> Result<Vec<Unit>, String> {
        let p = self.plan()?;
        let s = self.s();
        // The attachments' access first, so the release reaches its servers once `.env` names them.
        attach::converge(s, self.id, &self.project, name, &p.access)?;
        push_file(
            &self.project,
            name,
            &format!("{}/.env", p.application),
            AGENT_UID,
            APP_GID,
            "0640",
            p.environment.as_bytes(),
        )?;
        let path = instances::path(s, FLAVOR);
        let php_bin = instances::php_bin(s, FLAVOR);
        let n = Names {
            prefix: &s.prefix,
            path: &path,
            php_bin: &php_bin,
        };
        let proxy = bridge_gateway(s)?;
        push_file(
            &self.project,
            name,
            &n.web_config(),
            0,
            0,
            "0644",
            render::web_config(&p.web, &proxy).as_bytes(),
        )?;
        push_file(
            &self.project,
            name,
            &format!("/etc/systemd/system/{}", n.web_unit()),
            0,
            0,
            "0644",
            render::web_unit(&n, &p.web).as_bytes(),
        )?;
        exec(&self.project, name, 60, &["systemctl", "daemon-reload"])?;
        let container = Container {
            project: self.project.clone(),
            name: name.to_owned(),
        };
        let installed =
            processes::install_release_definitions(self.ctx, &container, self.id, &p.processes)?;
        let mut units = Vec::new();
        for (spec, done) in p
            .processes
            .iter()
            .zip(installed["installed"].as_array().into_iter().flatten())
        {
            units.push(Unit {
                name: done["unit"].as_str().unwrap_or_default().to_owned(),
                running: spec["start"].as_bool() == Some(true),
            });
        }
        for (timer_unit, enabled) in
            schedules::install_release_definitions(self.ctx, &self.project, name, &p.schedules)?
        {
            units.push(Unit {
                name: timer_unit,
                running: enabled,
            });
        }
        Ok(units)
    }

    /// Brings `sha` from the node's mirror into preparation's workspace, as Orbit's guest checkout: fresh index, every
    /// untracked file but the warm dependency folders gone, a hard reset to the commit.
    fn checkout(&self, sha: &str) -> Result<(), String> {
        let p = self.plan()?;
        let mirror = mirror(self.s(), self.id);
        let head = fetch(
            &mirror,
            &p.repository_url,
            &p.branch,
            true,
            p.source_token.as_deref(),
        )
        .map_err(|e| format!("deployment.fetch_failed: {e}"))?
        .ok_or("the origin has no such branch")?;
        let refname = format!("refs/heads/{}", p.branch);
        let (code, chain) = mirror_git(&mirror, &["rev-list", "--first-parent", &refname])?;
        if code != 0 || !chain.lines().any(|c| c == sha) {
            return Err(format!(
                "deployment.commit_not_on_branch: {sha} is not on {}'s first-parent chain (head {head})",
                p.branch
            ));
        }
        let prep = self.prep();
        let bundle = format!("/tmp/{prep}-{}.bundle", std::process::id());
        let made = orbit_git::bundle_ensure(
            &orbit_git::NodeSystem::new(),
            &json!({"repository": mirror, "ref": refname, "path": bundle, "mode": "0600"}),
        )
        .map_err(git_error);
        let pushed = made.and_then(|_| {
            incus::push_node_file(
                &self.project,
                &prep,
                &bundle,
                "/tmp/release.bundle",
                (AGENT_UID, AGENT_UID, "0600"),
            )
        });
        let _ = fs::remove_file(&bundle);
        pushed?;
        let script = r#"[ -d .git ] || git init -q --initial-branch orbit/unborn
git fetch -q /tmp/release.bundle "+refs/heads/$1:refs/remotes/origin/$1"
git read-tree "$2"
git update-index -q --refresh >/dev/null 2>&1 || true
git clean -qffdx -e /vendor/ -e /node_modules/
git update-ref --no-deref HEAD "$2"
git reset -q --hard "$2"
test "$(git rev-parse HEAD)" = "$2""#;
        let done = as_agent(
            &self.project,
            &prep,
            WORKSPACE,
            600,
            &[],
            &["bash", "-euc", script, "bash", &p.branch, sha],
        );
        incus::remove_file(&self.project, &prep, "/tmp/release.bundle")?;
        done.map(drop)
            .map_err(|e| format!("deployment.step_failed: checkout: {e}"))
    }

    /// Each shared path becomes a link into the volume, seeded once from the checkout; a Laravel application with a
    /// shared `storage` gets `public/storage`, as Orbit's `link_public_storage`.
    fn shared_links(&self) -> Result<(), String> {
        let p = self.plan()?;
        let script = r#"app=$1; shift
install -d -o agent -g www-data -m 2770 /srv/shared
setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX /srv/shared
for p in "$@"; do
  here=/srv/workspace/$p; there=/srv/shared/$p
  if [ ! -d "$there" ]; then install -d -o agent -g www-data -m 2770 "$there"; fi
  if [ -d "$here" ] && [ ! -L "$here" ]; then cp -a --update=none "$here/." "$there/"; fi
  rm -rf "$here"; install -d -o agent -g www-data "$(dirname "$here")"; ln -s "$there" "$here"; chown -h agent:www-data "$here"
done
if [ -f "$app/artisan" ] && [ -d "$app/public" ] && [ -L "$app/storage" ] && [ ! -e "$app/public/storage" ] && [ ! -L "$app/public/storage" ]; then
  install -d -o agent -g www-data "$app/storage/app/public"
  ln -s ../storage/app/public "$app/public/storage"; chown -h agent:www-data "$app/public/storage"
fi"#;
        let mut args = vec![p.application.as_str()];
        args.extend(p.shared_paths.iter().map(String::as_str));
        self.sh(&self.prep(), 300, script, &args).map(drop)
    }

    /// Probes the release at `address` with each Route's `Host` until three rounds in a row answer an exact 200, within
    /// 60 seconds and 5 seconds per request (Orbit's readiness probe).
    fn probe(&self, address: &str) -> Result<(), String> {
        let p = self.plan()?;
        let deadline = Instant::now() + Duration::from_secs(60);
        let url = format!("http://{address}:{}{}", render::WEB_PORT, p.health_path);
        let mut streak = 0;
        let mut last = String::new();
        while Instant::now() < deadline {
            let mut round = true;
            for r in &p.routes {
                let host = format!("Host: {}", r.domain);
                let code = curl(&["-H", &host, "-H", "X-Forwarded-Proto: https", &url]);
                if code != "200" {
                    last = format!("{} answered {code}", r.domain);
                    round = false;
                    break;
                }
            }
            streak = if round { streak + 1 } else { 0 };
            if streak >= 3 {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(if round { 200 } else { 1000 }));
        }
        Err(format!(
            "deployment.not_ready: the candidate gave no three exact 200s within 60s ({last})"
        ))
    }

    /// Each Route's answer through the node's Caddy, as a visitor gets it (marked as a probe so it never resets idle).
    fn public(&self, r: &super::RouteSpec) -> String {
        let p = self.plan.map(|p| p.health_path.as_str()).unwrap_or("/");
        let s = self.s();
        let port = s.https_port;
        let resolve = format!("{}:{port}:127.0.0.1", r.domain);
        let url = format!("https://{}:{port}{p}", r.domain);
        let root = format!("{}/caddy/pki/authorities/local/root.crt", s.lib());
        let mut args = vec!["--resolve", resolve.as_str(), "-H", "X-Orbit-Probe: 1"];
        if r.publication == "private" {
            args.extend(["--cacert", root.as_str()]);
        }
        args.push(&url);
        curl(&args)
    }

    fn unit_names(units: &[Unit]) -> Vec<String> {
        units.iter().map(|u| u.name.clone()).collect()
    }
}

/// `curl` from the node, without a proxy; answers the HTTP status, or `000` when there was none.
fn curl(args: &[&str]) -> String {
    let out = Command::new("curl")
        .args([
            "-sS",
            "--noproxy",
            "*",
            "--max-time",
            "5",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|_| "000".into())
}

impl Releases for Node<'_> {
    fn journal(&mut self) -> Result<Option<Journal>, String> {
        read_json(&self.paths.private.join("operation.json"))
    }

    fn save_journal(&mut self, j: &Journal) -> Result<(), String> {
        write_json(&self.paths.private.join("operation.json"), j)
    }

    fn inventory(&mut self) -> Result<Inventory, String> {
        Ok(read_json(&self.paths.private.join("inventory.json"))?.unwrap_or_default())
    }

    fn save_inventory(&mut self, inventory: &Inventory) -> Result<(), String> {
        write_json(&self.paths.private.join("inventory.json"), inventory)
    }

    fn live_link(&mut self) -> Result<Option<String>, String> {
        let link = self.paths.root.join("live");
        match fs::read_link(&link) {
            Ok(target) => {
                let target = target.to_string_lossy().into_owned();
                let prefix = format!("instance-{}-", self.id);
                target
                    .strip_prefix(&prefix)
                    .map(|sha| Some(sha.to_owned()))
                    .ok_or_else(|| {
                        "deployment.selection_invalid: the live link names another Instance".into()
                    })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) if link.exists() => {
                Err("deployment.selection_invalid: live is not a link".into())
            }
            Err(e) => Err(format!("read the live link: {e}")),
        }
    }

    fn upstream(&mut self) -> Result<String, String> {
        fs::read_to_string(self.paths.upstream()).map_err(|e| format!("read upstream.caddy: {e}"))
    }

    fn proxy_to(&self, address: &str) -> String {
        format!(
            "{}\n",
            route::proxy(&format!("http://{address}:{}", render::WEB_PORT))
        )
    }

    fn record(&mut self, sha: &str) -> Result<Option<Record>, String> {
        read_json(&self.record_path(sha))
    }

    fn save_record(&mut self, sha: &str, record: &Record) -> Result<(), String> {
        write_json(&self.record_path(sha), record)
    }

    fn wake_preparation(&mut self) -> Result<(), String> {
        let prep = self.prep();
        let op = self.operation()?;
        if self.status(&prep)?.is_none() {
            let target = format!("instance-{}", self.id);
            create_from_image(self.s(), FLAVOR, &prep, &json!({}))?;
            // `orbit-incus` sets no `user.*` key; the client does.
            self.config_set(
                &prep,
                &[
                    ("boot.autostart", "false"),
                    (&format!("{KEY}target"), &target),
                    (&format!("{KEY}role"), "prepare"),
                ],
            )?;
            let pool = instances::pool(self.s(), FLAVOR);
            let source = format!("source={}", volume_name(self.id));
            let pool_arg = format!("pool={pool}");
            let path_arg = format!("path={SHARED}");
            cli(
                self.s(),
                60,
                &[
                    "config", "device", "add", &prep, "shared", "disk", &pool_arg, &source,
                    &path_arg,
                ],
            )?;
        }
        self.config_set(&prep, &[(&format!("{KEY}operation"), op)])?;
        power::wake_preparation(self.s(), &self.project, &prep)
    }

    fn prepare_checkout(&mut self) -> Result<Vec<Unit>, String> {
        let sha = self.sha()?;
        self.checkout(sha)?;
        self.shared_links()?;
        self.install(&self.prep())
    }

    fn run_step(&mut self, release: Option<&str>, step: &Step) -> Result<(), String> {
        let container = release.map_or_else(|| self.prep(), |sha| self.name(sha));
        let p = self.plan()?;
        let id = self.id.to_string();
        let env = [
            ("ORBIT_INSTANCE_ID", id.as_str()),
            ("ORBIT_INSTANCE_NAME", p.instance_name.as_str()),
        ];
        let secs = step.timeout_seconds.to_string();
        // Standard output is dropped, as in Orbit; a failing step answers the tail of its standard error.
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
            &self.project,
            &container,
            &p.application,
            step.timeout_seconds + 30,
            &env,
            &argv,
        )
        .map(drop)
    }

    fn digest(&mut self, release: Option<&str>) -> Result<String, String> {
        let name = release.map_or_else(|| self.prep(), |sha| self.name(sha));
        // Names, types, modes and link targets, then each file's content; links are hashed as links, so the shared
        // volume does not belong to the artifact (Orbit's `content_digest`).
        let script = r#"cd /srv/workspace
{ LC_ALL=C find . -path ./.git -prune -o -printf '%P %y %m %l\n' | LC_ALL=C sort
  LC_ALL=C find . -path ./.git -prune -o -type f -print0 | LC_ALL=C sort -z | xargs -0r sha256sum; } | sha256sum | cut -d' ' -f1"#;
        let hex = self.sh(&name, 600, script, &[])?;
        Ok(format!("sha256:{}", hex.trim()))
    }

    fn build_bytes(&mut self) -> Result<u64, String> {
        let out = self.sh(
            &self.prep(),
            300,
            "du -scxb /srv/workspace | tail -n1 | cut -f1",
            &[],
        )?;
        out.trim()
            .parse()
            .map_err(|_| "deployment.step_failed: cannot measure the build".into())
    }

    fn clone_candidate(&mut self, artifact: &str) -> Result<(), String> {
        let sha = self.sha()?;
        let op = self.operation()?;
        let prep = self.prep();
        let name = self.name(sha);
        let seal = format!("built-{op}");
        let target = format!("instance-{}", self.id);
        let identity = [
            (format!("{KEY}target"), target.as_str()),
            (format!("{KEY}operation"), op),
            (format!("{KEY}commit"), sha),
            (format!("{KEY}artifact"), artifact),
        ];
        let present = incus::instance(&self.project, &name)?;
        if present.is_none() {
            let held = incus::instance(&self.project, &prep)?
                .ok_or("deployment.selection_invalid: preparation is gone")?;
            if !held.snapshots.contains(&seal) {
                if held.status != "Running"
                    || held
                        .config
                        .get(&format!("{KEY}operation"))
                        .map(String::as_str)
                        != Some(op)
                {
                    return Err("deployment.selection_invalid: preparation changed".into());
                }
                let pairs: Vec<(&str, &str)> =
                    identity.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                self.config_set(&prep, &pairs)?;
                snapshot(&self.project, &prep, &seal, "present")?;
            }
            let mut config = super::super::release_settings();
            config["boot.autostart"] = json!("false");
            incus::ensure(
                &self.project,
                &name,
                600,
                json!({"state": "stopped", "profiles": ["default"], "config": config,
                    "source": {"project": self.project, "instance": prep, "snapshot": seal}}),
            )?;
        }
        // The copy carries the seal's identity; it becomes the candidate here, also when a crash came between.
        let mut held = incus::instance(&self.project, &name)?.ok_or("the candidate is gone")?;
        let key = |k: &str| held.config.get(&format!("{KEY}{k}")).map(String::as_str);
        if key("role") != Some("candidate")
            && key("commit") == Some(sha)
            && key("operation") == Some(op)
        {
            self.config_set(&name, &[(&format!("{KEY}role"), "candidate")])?;
            held = incus::instance(&self.project, &name)?.ok_or("the candidate is gone")?;
        }
        if held.config.get(&format!("{KEY}commit")).map(String::as_str) != Some(sha)
            || held.config.get(&format!("{KEY}role")).map(String::as_str) != Some("candidate")
        {
            return Err("deployment.selection_invalid: the candidate's identity differs".into());
        }
        if held.status != "Running" {
            // A copy gets its own machine id before its first start, and its files shifted back by preparation's map:
            // Incus copies them as they are on disk but drops the copy's record of the map (as a development clone).
            if held.config.contains_key("volatile.last_state.power") {
                self.start(&name)?;
            } else {
                own_machine_id(&self.project, &name)?;
                start_container(&self.project, &name, Some(&prep))?;
            }
        }
        // The copy owns its root disk now: the seal goes, also on a resumed run.
        if incus::instance(&self.project, &prep)?.is_some_and(|p| p.snapshots.contains(&seal)) {
            snapshot(&self.project, &prep, &seal, "absent")?;
        }
        Ok(())
    }

    fn candidate_access(&mut self, sha: &str) -> Result<(), String> {
        let name = self.name(sha);
        attach::converge(
            self.s(),
            self.id,
            &self.project,
            &name,
            &self.plan()?.access,
        )
        .map(drop)
    }

    fn park_preparation(&mut self) -> Result<(), String> {
        // ADR 0265: freeze preparation into swap when swap is configured (stopping on swap full), or stop without swap.
        let prep = self.prep();
        if self.status(&prep)?.is_some_and(|s| s != "Stopped") {
            let op = self.plan.map_or("park-preparation", |p| p.operation.as_str());
            power::sleep_preparation(self.s(), &self.project, &prep, op)?;
        } else {
            let _ = power::discard_preparation(self.s(), &self.project, &prep);
        }
        Ok(())
    }

    fn reawaken(&mut self, sha: &str) -> Result<Vec<Unit>, String> {
        let name = self.name(sha);
        self.resume(sha)?;
        let units = self.install(&name)?;
        let p = self.plan()?;
        // The cached configuration would keep the old values (Orbit's rollback `config:cache`).
        let cached = format!("{}/bootstrap/cache/config.php", p.application);
        if pull_file(&self.project, &name, &cached)?.is_some() {
            as_agent(
                &self.project,
                &name,
                &p.application,
                120,
                &[],
                &["php", "artisan", "config:cache", "--no-interaction"],
            )
            .map_err(|e| format!("deployment.step_failed: config:cache: {e}"))?;
        }
        Ok(units)
    }

    fn resume(&mut self, sha: &str) -> Result<(), String> {
        let name = self.name(sha);
        match self.status(&name)?.as_deref() {
            None => Err(format!(
                "deployment.selection_invalid: release {name} is gone"
            )),
            Some("Running") | Some("Frozen") => {
                power::wake_release_lifecycle(self.s(), self.id, &self.project, &name)
            }
            Some(_) => {
                let _ = power::discard_release_state(self.s(), self.id, &self.project, &name);
                self.start(&name)
            }
        }
    }

    fn ready(&mut self, sha: &str, check_links: bool) -> Result<String, String> {
        let p = self.plan()?;
        let name = self.name(sha);
        let head = as_agent(
            &self.project,
            &name,
            WORKSPACE,
            60,
            &[],
            &["git", "--no-replace-objects", "rev-parse", "HEAD"],
        )?;
        if head.trim() != sha {
            return Err("deployment.selection_invalid: different revision in the candidate".into());
        }
        if check_links {
            let script =
                r#"l="$1/public/storage"; if [ -L "$l" ] && [ ! -e "$l" ]; then exit 3; fi"#;
            self.sh(&name, 30, script, &[&p.application]).map_err(|_| {
                "deployment.not_ready: the candidate's public storage link does not resolve"
                    .to_owned()
            })?;
        }
        let web = self.web_unit();
        exec(
            &self.project,
            &name,
            120,
            &["systemctl", "start", "--", &web],
        )?;
        wait_active(&self.project, &name, std::slice::from_ref(&web))
            .map_err(|e| format!("deployment.not_ready: {e}"))?;
        as_agent(
            &self.project,
            &name,
            WORKSPACE,
            30,
            &[],
            &[
                "php",
                "-r",
                "exit(extension_loaded('pcov') || extension_loaded('php_data_bridge') ? 1 : 0);",
            ],
        )
        .map_err(|_| {
            "deployment.not_ready: the release loads PCOV or the PHP Data Bridge".to_owned()
        })?;
        let ip = address(&self.project, &name)?;
        // Caddy and the upstream file name this address: the bridge keeps it across reboots (Orbit's reservation).
        let devices = incus::read(&self.project, &name)?.ok_or("the candidate is gone")?;
        match devices["expanded_devices"]["eth0"]["ipv4.address"].as_str() {
            Some(pinned) if pinned == ip => {}
            Some(_) => return Err("release.container_address_changed".into()),
            None => {
                // The read answers expanded devices only; the container's own list says whether `eth0` is its own (the
                // attachments' NIC with their ACL) or the profile's.
                let own = cli(self.s(), 60, &["config", "device", "list", &name])?;
                let verb = if has_device(&own, "eth0") {
                    "set"
                } else {
                    "override"
                };
                let pin = format!("ipv4.address={ip}");
                cli(
                    self.s(),
                    60,
                    &["config", "device", verb, &name, "eth0", &pin],
                )?;
            }
        }
        self.probe(&ip)?;
        Ok(ip)
    }

    fn capture_work(&mut self, sha: &str) -> Result<Vec<UnitState>, String> {
        let name = self.name(sha);
        let prefix = &self.s().prefix;
        let listed = exec(
            &self.project,
            &name,
            30,
            &["systemctl", "list-unit-files", "--plain", "--no-legend"],
        )?;
        let mut units = Vec::new();
        for unit in listed.lines().filter_map(|l| l.split_whitespace().next()) {
            let ours = unit.starts_with(&format!("{prefix}-process-"))
                || unit.starts_with(&format!("{prefix}-schedule-"));
            if !ours {
                continue;
            }
            let ask = |verb: &str| {
                exec(
                    &self.project,
                    &name,
                    15,
                    &["systemctl", verb, "--quiet", "--", unit],
                )
                .is_ok()
            };
            units.push(UnitState {
                name: unit.to_owned(),
                active: ask("is-active"),
                enabled: ask("is-enabled"),
            });
        }
        Ok(units)
    }

    fn public_statuses(&mut self) -> Result<Vec<u16>, String> {
        let p = self.plan()?;
        p.routes
            .iter()
            .map(|r| {
                let code = self.public(r);
                code.parse::<u16>()
                    .ok()
                    .filter(|c| (100..600).contains(c))
                    .ok_or_else(|| format!("deployment.not_ready: cannot observe {}", r.domain))
            })
            .collect()
    }

    fn route_switch(&mut self, upstream: &str, live: Option<&str>) -> Result<(), String> {
        let ctx = self.ctx;
        let s = &ctx.roles;
        // Lock ordering (ADR 0265): .release/lock -> power.lock -> route::LOCK -> .routing.lock.
        let power_lock = power::lock_instance(s, self.id)?;
        let _power = power_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The node-wide routing lock: one Caddy publication at a time, in this agent and across releases.
        let _publication = route::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _routing = lock(&Path::new(&route::production(s)).join(".routing.lock"))?;
        let saved =
            fs::read(self.paths.upstream()).map_err(|e| format!("read upstream.caddy: {e}"))?;
        let saved_link = fs::read_link(self.paths.root.join("live")).ok();
        let apply = |content: &[u8], link: Option<PathBuf>| -> Result<(), String> {
            atomic(&self.paths.upstream(), content, 0o644)?;
            let path = self.paths.root.join("live");
            match link {
                None => match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("remove the live link: {e}")),
                },
                Some(target) => {
                    let next = self.paths.root.join(".live.next");
                    let _ = fs::remove_file(&next);
                    symlink(&target, &next).map_err(|e| format!("link: {e}"))?;
                    fs::rename(&next, &path).map_err(|e| format!("link: {e}"))?;
                }
            }
            File::open(&self.paths.root)
                .and_then(|d| d.sync_all())
                .map_err(|e| e.to_string())
        };
        let wanted = live.map(|sha| PathBuf::from(self.name(sha)));
        let switched = apply(upstream.as_bytes(), wanted)
            .and_then(|()| route::validate_live(s))
            .and_then(|()| route::reload(s));
        if let Err(e) = switched {
            let restored = apply(&saved, saved_link).and_then(|()| route::reload(s));
            return Err(match restored {
                Ok(()) => e,
                Err(r) => format!("{e}; putting the previous upstream back failed too: {r}"),
            });
        }
        // A newly switched live release is awake; clear any asleep marker left by its predecessor.
        if live.is_some() {
            power::remove_marker(s, self.id)?;
        }
        Ok(())
    }

    fn set_autostart(&mut self, sha: &str, on: bool) -> Result<(), String> {
        self.config_set(
            &self.name(sha),
            &[("boot.autostart", if on { "true" } else { "false" })],
        )
    }

    fn stop_work(&mut self, sha: &str, units: &[String]) -> Result<(), String> {
        let name = self.name(sha);
        // Timers first; a run already in progress finishes before the other release takes over.
        let script = r#"for t in "$@"; do case "$t" in *.timer) systemctl disable --now -- "$t";; esac; done
for t in "$@"; do case "$t" in *.timer)
  s=${t%.timer}.service; i=0
  while systemctl is-active --quiet -- "$s"; do i=$((i+1)); [ $i -le 120 ] || { echo "$s still runs" >&2; exit 4; }; sleep 1; done;; esac; done
for u in "$@"; do case "$u" in *.timer) ;; *) systemctl disable --now -- "$u" >/dev/null 2>&1 || true
  if systemctl is-active --quiet -- "$u"; then echo "$u still runs" >&2; exit 5; fi;; esac; done"#;
        let args: Vec<&str> = units.iter().map(String::as_str).collect();
        self.sh(&name, 300, script, &args)
            .map(drop)
            .map_err(|e| format!("deployment.step_failed: {e}"))
    }

    fn restore_work(&mut self, sha: &str, units: &[UnitState]) -> Result<(), String> {
        let name = self.name(sha);
        for u in units {
            if u.enabled {
                exec(
                    &self.project,
                    &name,
                    60,
                    &["systemctl", "enable", "--", &u.name],
                )?;
            }
            if u.active {
                exec(
                    &self.project,
                    &name,
                    120,
                    &["systemctl", "start", "--", &u.name],
                )?;
            }
        }
        let active: Vec<String> = units
            .iter()
            .filter(|u| u.active)
            .map(|u| u.name.clone())
            .collect();
        wait_active(&self.project, &name, &active)
    }

    fn enable(&mut self, sha: &str, units: &[Unit]) -> Result<(), String> {
        let name = self.name(sha);
        let running: Vec<String> = units
            .iter()
            .filter(|u| u.running)
            .map(|u| u.name.clone())
            .collect();
        for unit in running.iter().chain(std::iter::once(&self.web_unit())) {
            exec(
                &self.project,
                &name,
                120,
                &["systemctl", "enable", "--now", "--", unit],
            )?;
        }
        let mut all = running;
        all.push(self.web_unit());
        wait_active(&self.project, &name, &all)?;
        self.set_autostart(sha, true)
    }

    fn stop_web(&mut self, sha: &str) -> Result<(), String> {
        let name = self.name(sha);
        if self.status(&name)?.as_deref() != Some("Running") {
            return Ok(());
        }
        let web = self.web_unit();
        exec(
            &self.project,
            &name,
            180,
            &["systemctl", "disable", "--now", "--", &web],
        )?;
        if exec(
            &self.project,
            &name,
            15,
            &["systemctl", "is-active", "--quiet", "--", &web],
        )
        .is_ok()
        {
            return Err(format!(
                "deployment.response_wait: the web server in {name} still runs"
            ));
        }
        Ok(())
    }

    fn public_probe(&mut self) -> Result<(), String> {
        let p = self.plan()?;
        let deadline = Instant::now() + Duration::from_secs(60);
        for r in &p.routes {
            loop {
                let code = self.public(r);
                if code == "200" {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "deployment.not_ready: {} answered {code} through Caddy",
                        r.domain
                    ));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        Ok(())
    }

    fn units_active(&mut self, sha: &str, units: &[Unit]) -> Result<(), String> {
        let mut names: Vec<String> = Self::unit_names(
            &units
                .iter()
                .filter(|u| u.running)
                .cloned()
                .collect::<Vec<_>>(),
        );
        names.push(self.web_unit());
        wait_active(&self.project, &self.name(sha), &names)
            .map_err(|e| format!("deployment.not_ready: {e}"))
    }

    fn drained(&mut self, sha: &str) -> Result<bool, String> {
        let name = self.name(sha);
        if self.status(&name)?.as_deref() != Some("Running") {
            return Ok(true);
        }
        let port = format!("( sport = :{} )", render::WEB_PORT);
        let Ok(listed) = exec(&self.project, &name, 15, &["ss", "-tanH", &port]) else {
            return Ok(false);
        };
        Ok(!listed.lines().any(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            f.len() > 2
                && !matches!(f[0], "LISTEN" | "TIME-WAIT")
                && f[2].parse::<u64>().is_ok_and(|q| q > 0)
        }))
    }

    fn now(&mut self) -> i64 {
        chrono::Utc::now().timestamp()
    }

    fn pause(&mut self) {
        std::thread::sleep(Duration::from_secs(1));
    }

    fn parked(&mut self, sha: &str) -> Result<bool, String> {
        Ok(match incus::instance(&self.project, &self.name(sha))? {
            None => true,
            Some(c) => {
                c.status == "Stopped"
                    && c.config.get("boot.autostart").map(String::as_str) == Some("false")
            }
        })
    }

    fn running(&mut self, sha: &str) -> Result<bool, String> {
        Ok(self
            .status(&self.name(sha))?
            .is_some_and(|s| s != "Stopped"))
    }

    fn retire(&mut self, sha: &str) -> Result<(), String> {
        let name = self.name(sha);
        self.set_autostart(sha, false)?;
        if self.status(&name)?.as_deref() == Some("Frozen") {
            // Thaw first; Incus cannot shut down a frozen container cleanly (ADR 0265).
            power::wake_release_lifecycle(self.s(), self.id, &self.project, &name)?;
        }
        if self.status(&name)?.as_deref() != Some("Stopped") {
            // The handover already drained it; a guest that ignores the shutdown must not hold the release open.
            if cli(self.s(), 180, &["stop", &name, "--timeout", "120"]).is_err() {
                cli(self.s(), 180, &["stop", &name, "--force"])?;
            }
        }
        if self.status(&name)?.as_deref() != Some("Stopped") {
            return Err("release.container_not_stopped".into());
        }
        let _ = power::discard_release_state(self.s(), self.id, &self.project, &name);
        Ok(())
    }

    fn discard(&mut self, sha: &str) -> Result<(), String> {
        let name = self.name(sha);
        if let Some(c) = incus::instance(&self.project, &name)? {
            if c.config.get("boot.autostart").map(String::as_str) != Some("false") {
                return Err(
                    "deployment.selection_invalid: refusing to remove an autostart release".into(),
                );
            }
            // The client: `orbit-incus` keeps an instance that attaches a custom volume.
            cli(self.s(), 300, &["delete", &name, "--force"])?;
        }
        let _ = power::discard_release_state(self.s(), self.id, &self.project, &name);
        match fs::remove_file(self.record_path(sha)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove the release record: {e}")),
        }
    }

    fn discard_seal(&mut self) -> Result<(), String> {
        let seal = format!("built-{}", self.operation()?);
        let prep = self.prep();
        if incus::instance(&self.project, &prep)?.is_some_and(|p| p.snapshots.contains(&seal)) {
            snapshot(&self.project, &prep, &seal, "absent")?;
        }
        Ok(())
    }

    fn address(&mut self, sha: &str) -> Result<String, String> {
        let read = incus::read(&self.project, &self.name(sha))?
            .ok_or("deployment.selection_invalid: the live release is gone")?;
        read["expanded_devices"]["eth0"]["ipv4.address"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| {
                "deployment.selection_invalid: the live release has no reserved address".into()
            })
    }

    fn artifact(&mut self, sha: &str) -> Result<String, String> {
        let c = incus::instance(&self.project, &self.name(sha))?
            .ok_or("deployment.selection_invalid: the release is gone")?;
        if c.config.get(&format!("{KEY}commit")).map(String::as_str) != Some(sha) {
            return Err("deployment.selection_invalid: release identity mismatch".into());
        }
        c.config
            .get(&format!("{KEY}artifact"))
            .cloned()
            .ok_or_else(|| "deployment.selection_invalid: the release has no artifact".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_sets_an_own_nic_and_overrides_the_profiles() {
        assert!(has_device("eth0\nshared\n", "eth0"));
        assert!(!has_device("shared\n", "eth0"));
        assert!(!has_device("eth0-old\n", "eth0"));
    }

    #[test]
    fn names_follow_orbits_release_containers() {
        assert_eq!(prep_name(7), "prepare-instance-7");
        assert_eq!(release_name(7, &"ab".repeat(20)), "instance-7-abababababab");
        assert_eq!(volume_name(7), "instance-7-shared");
        assert_eq!(short("c1"), "c1");
    }

    #[test]
    fn writes_replace_files_whole() {
        let dir = std::env::temp_dir().join(format!("orbit-release-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inventory.json");
        write_json(
            &path,
            &Inventory {
                live: Some("a".into()),
                old: None,
            },
        )
        .unwrap();
        let read: Inventory = read_json(&path).unwrap().unwrap();
        assert_eq!(read.live.as_deref(), Some("a"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            read_json::<Inventory>(&dir.join("absent.json"))
                .unwrap()
                .is_none()
        );
        let held = lock(&dir.join("lock")).unwrap();
        drop(held);
        lock(&dir.join("lock")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
