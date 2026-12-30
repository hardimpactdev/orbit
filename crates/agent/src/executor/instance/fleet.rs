//! The `fleet` phase of a nested-fleet Instance: its inner Orbit fleet brought onto the Instance's commit and proved,
//! before any seed is taken and before a copy counts as created.
//!
//! In order, through [`Inside`]: the inner Incus through its own socket under the container's root (typed, no `incus`
//! command), and the fleet tooling as root in the container:
//!
//! 0. Before the phase, the Machine grows a default's inner volume to the fleet's size where it is smaller
//!    ([`super::nested::Inner::grow`]): the room is there when the phase reads it, and the seed has that size.
//! 1. The inner Incus is ready and every inner guest runs (a stopped one is started). The inner volume and the Hub
//!    guest's root have room ([`MIN_FREE`]), read here and again before the proof: a fleet about to run out of disk
//!    fails naming what is full, not as an unhealthy Hub.
//! 2. **Runtime** ([`runtime`]): the Hub's guest must hold and run one runtime (its units on `current`'s binaries,
//!    `orbit-bus` among them when the runtime has one, and an agent beside it). It is kept for the commit when its provenance record names that identity and the commit (a
//!    copy of a seed, on any branch), when `VERSION` names the commit and `current` holds the workspace's own build, or
//!    when the release planner of a trusted main commit finds no binary changed since the recorded one, and never while
//!    its Hub could run beside a message bus it does not have. Otherwise a
//!    pending publish of the commit is completed, or the runtime is published with the fan-out tooling the fleet carries
//!    ([`RUNTIME_REFRESH`]) from the recorded binaries and verified `builds-main` binaries. A commit on `main` has no
//!    other source: a pair that is missing or does not verify fails the phase, and nothing is built in its place. Only
//!    a commit that is not on `main` (or a checkout the published builds do not fit) builds the rest locally.
//!    A published runtime must then name the commit and the guest must hold and run exactly what was handed over.
//!    A new task copy ([`prove_seed`]) is checked out at a newer commit than its seed and keeps the seed's fleet: the
//!    record must name the seed's commit and the identity that runs, else the phase fails here, before any change.
//! 3. The inner Hub answers `/api/v1/hub/status` with its database up, and `/api/v1/realtime` names a message bus that can
//!    be used. A runtime without `orbit-bus` shows NATS up in its status instead; one from before that route answers
//!    `/api/v1/gateway/status`.
//! 4. **Agents:** every node runs the Hub's agent (the SHA-256 of its running process's executable is that of
//!    `/opt/orbit-agent/current/bin/orbit-agent` in the Hub's guest). Every guest mounts the container's one
//!    `/srv/orbit-agent` read-only there, so a publish reaches them all. The nodes that run another agent restart at
//!    once (`agents` of [`runtime::RUNTIME_REFRESH_SCRIPT`]), and the phase waits until each runs it and the Hub heard
//!    from it since. A node that still has its own folder is converted first: the folder moves aside, and stays there
//!    until 7. After a runtime switch, the inner nodes are then joined again ([`FLEET_TOOL`] `join`, which changes
//!    nothing for a joined fleet and finds every agent already in place).
//! 5. **Converge:** after any change in 2 or 4 (a conversion that is not finished yet counts), or when the fleet was never converged with this runtime and agent, one
//!    full `node.converge` of every node ([`FLEET_TOOL`] `converge`), which brings each node's own `/opt/orbit-runtime`
//!    and roles onto the new agent. A healthy Hub or a new agent binary alone does not show that.
//! 6. **Proof:** every node is online, every role it holds is active, its health is `healthy` (the inner Hub found
//!    every item it reported, its runtimes included, as wanted) and it runs the Hub's agent. Only then is the
//!    converged runtime and agent recorded ([`marker`]), with the identity proved and where each binary came from
//!    ([`provenance`]), so the seed and its copies carry the record; the pending publish is then dropped.
//! 7. Only then finish the conversions and delete the builds that nothing uses (`collect` of the same script), so
//!    `/srv/orbit-runtime` and `/srv/orbit-agent` hold one build each. A build that a draining proxy still runs stays,
//!    and the next phase collects it, also when that phase changes nothing.
//!
//! Every step is bounded ([`orbit_proto::nested_fleet::budget`]) and the phase as a whole is bounded by
//! [`orbit_proto::nested_fleet::PHASE_SECONDS`], which the Hub's wait for the order covers with a margin.
//!
//! The fleet tooling's paths are fixed and the agent picks the arguments; nothing a Project or a request names runs.
//! Only a deploy of hardimpactdev/orbit's main tip or a verified first-parent commit may update the helpers from
//! Git. The agent reads the commit's regular files from the node's mirror, so workspace edits cannot run as root.
//! Publishes without a trusted refresh script retain the agent's bundled
//! `orbit-runtime-refresh`, which re-renders the inner broker's config with `orbit-hub nats-config` and restarts
//! `nats-server` when it changes before restarting `orbit-hub`. It then starts `orbit-bus` on the config that
//! `orbit-hub bus-config` prints, once the new Hub migrated its database, and brings the former runtime back when the Hub
//! does not get on it. Only the one-time host-side bootstrap steps
//! (`hub_db_ready`, initial `nats_auth_ensure` seed and include setup) stay outside the phase; a fleet that lacks
//! them fails the Hub status check instead of being taken into a seed.
//! The inner Hub is a separate fleet the outer agent has no NATS link to, so its health is read over its API with
//! a bounded wait.

mod published;
mod runtime;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_proto::ActionError;
use orbit_proto::nested_fleet::{NestedFleet, PHASE_SECONDS, budget};
use orbit_proto::phases::millis;
use serde_json::{Value, json};

pub use published::{BRANCH, GitHub, Releases, github_repository};
pub use runtime::{Origin, compact_segments, trim};

use super::incus;

/// The fan-out tooling the fleet carries (dev/fanout `orbit-runtime-refresh` and `fanout-fleet.py`).
pub const RUNTIME_REFRESH: &str = "/usr/local/sbin/orbit-runtime-refresh";
pub const FLEET_TOOL: &str = "/usr/local/sbin/fanout-fleet";
/// The inner Hub guest's runtime and agent folders.
const RUNTIME_VERSION: &str = "/opt/orbit-runtime/current/VERSION";
const RUNTIME_CURRENT: &str = "/opt/orbit-runtime/current";
const AGENT_BINARY: &str = "/opt/orbit-agent/current/bin/orbit-agent";
/// A node's boot state, its agent unit's `ActiveState`, and the SHA-256 of the executable the unit's main process runs.
/// As [`runtime::IDENTITY`]: a main process still in `systemd-executor` (read mid-restart) runs no agent yet.
const RUNNING_AGENT: &str = r#"echo "system $(systemctl is-system-running 2>/dev/null)"
echo "state $(systemctl show --value -p ActiveState orbit-agent.service 2>/dev/null)"
pid=$(systemctl show --value -p MainPID orbit-agent.service 2>/dev/null)
if [ "${pid:-0}" -gt 0 ] && link=$(readlink "/proc/$pid/exe" 2>/dev/null); then
  case "${link% (deleted)}" in
    */bin/orbit-agent) echo "running $(sha256sum "/proc/$pid/exe" 2>/dev/null | cut -d' ' -f1)" ;;
  esac
fi
true
"#;

/// The least free space the inner volume and the Hub guest's root may have. NATS JetStream stops below 512 MiB, and
/// the inner Hub then cannot start: the phase names the full disk before that shows as an unhealthy Hub.
const MIN_FREE: u64 = 1 << 30;

pub(super) const UNHEALTHY: &str = "instance.nested_fleet_unhealthy";

/// Maximum interval between probes and cumulative sleep budgets, excluding the reads themselves.
const HEALTH_PAUSE: Duration = Duration::from_secs(5);
const HUB_WAIT: Duration = Duration::from_secs(60);
const HEALTH_WAIT: Duration = Duration::from_secs(175);
/// How often, and how many times, a node is read again after its agent switched (it reports every 5 s).
const SWITCH_PAUSE: Duration = Duration::from_millis(250);
const SWITCH_READS: u32 = 240;
const READY_WAIT: Duration = Duration::from_secs(90);

/// Where the container records the runtime and agent its fleet last converged with.
pub fn marker(prefix: &str) -> String {
    format!("/var/lib/{prefix}/nested-fleet-converged")
}

/// Where the container records the commit its runtime was last proved for and each binary's source
/// ([`runtime::Record`]).
pub fn provenance(prefix: &str) -> String {
    format!("/var/lib/{prefix}/nested-fleet-runtime")
}

/// Where a published build waits in the container while it is checked.
fn staging(prefix: &str) -> String {
    format!("/var/lib/{prefix}/nested-fleet-builds")
}

/// The Instance container, as the fleet phase reaches into it.
pub trait Inside {
    /// Each named guest's state in the inner Incus once it answers (`Running`, `Stopped`, ...; none when it does not
    /// hold it).
    fn guests(&mut self, names: &[&str]) -> Result<Vec<Option<String>>, String>;
    /// Starts (`true`) or stops one inner guest and waits for it.
    fn set_running(&mut self, guest: &str, running: bool) -> Result<(), String>;
    /// Change independent guests together, returning every result in input order.
    fn set_running_many(
        &mut self,
        guests: &[&str],
        running: bool,
    ) -> Vec<(String, Result<(), String>)> {
        guests
            .iter()
            .map(|&g| (g.to_owned(), self.set_running(g, running)))
            .collect()
    }
    /// Runs `argv` in an inner guest within `secs`; answers its output, or why it failed or exited non-zero.
    fn in_guest(&mut self, guest: &str, secs: u64, argv: &[&str]) -> Result<String, String>;
    /// Runs `argv` as root in the Instance container itself.
    fn outer(&mut self, secs: u64, argv: &[&str]) -> Result<String, String>;
    /// Copies the agent's local file `local` to `path` in the Instance container (root, `0600`).
    fn push(&mut self, local: &Path, path: &str) -> Result<(), String>;
    /// Installs `content` atomically at `path` in the Instance container (root, `0755`).
    fn push_tool(&mut self, path: &str, content: &[u8]) -> Result<(), String>;
    /// Waits before reading the inner fleet again.
    fn pause(&mut self, wait: Duration);
    /// The clock the phase's budget is read on.
    fn now(&mut self) -> Instant {
        Instant::now()
    }
    /// The wall clock, as the inner Hub stamps a node's `last_seen`.
    fn wall(&mut self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// The inner Incus's socket inside the container.
const INNER_SOCKET: &str = "/var/lib/incus/unix.socket";
/// The inner Incus's project of the fleet's guests.
const INNER_PROJECT: &str = "default";

/// The real container, its root folder on the node ([`super::rootfs::container_root`]) holding the inner socket.
pub struct Container<'a> {
    pub project: &'a str,
    pub name: &'a str,
}

impl<'a> Container<'a> {
    pub fn session(&self) -> Session<'a> {
        Session {
            project: self.project,
            name: self.name,
            root: None,
            files: orbit_incus::Local::default(),
        }
    }
}

/// Keep the outer root only for this operation. A failed lookup can be retried.
pub(super) struct Session<'a> {
    project: &'a str,
    name: &'a str,
    root: Option<String>,
    files: orbit_incus::Local,
}

impl Session<'_> {
    fn root(&mut self) -> Result<&str, String> {
        match &mut self.root {
            Some(root) => Ok(root),
            slot @ None => Ok(slot.insert(super::rootfs::container_root(self.project, self.name)?)),
        }
    }

    fn inner(&mut self) -> Result<orbit_incus::Inner, String> {
        orbit_incus::Inner::open(self.root()?, INNER_SOCKET).map_err(incus::incus_error)
    }
}

fn change_guest(root: &str, guest: &str, running: bool) -> Result<(), String> {
    let state = if running {
        orbit_incus::InstanceState::Running
    } else {
        orbit_incus::InstanceState::Stopped
    };
    let mut order = orbit_incus::InstanceRequest::new(INNER_PROJECT, guest, 180, state)
        .map_err(incus::incus_error)?;
    order.socket = orbit_incus::Socket::Path(INNER_SOCKET.into());
    order.socket_root = Some(root.to_owned());
    orbit_incus::instance_ensure(&order)
        .map(drop)
        .map_err(incus::incus_error)
}

fn parallel_guests(
    guests: &[&str],
    change: impl Fn(&str) -> Result<(), String> + Sync,
) -> Vec<(String, Result<(), String>)> {
    std::thread::scope(|scope| {
        let change = &change;
        let jobs: Vec<_> = guests
            .iter()
            .map(|&g| (g, scope.spawn(move || change(g))))
            .collect();
        jobs.into_iter()
            .map(|(g, job)| {
                let result = job
                    .join()
                    .unwrap_or_else(|_| Err("guest worker panicked".into()));
                (g.to_owned(), result)
            })
            .collect()
    })
}

impl Inside for Session<'_> {
    fn guests(&mut self, names: &[&str]) -> Result<Vec<Option<String>>, String> {
        let root = self.root()?;
        names
            .iter()
            .enumerate()
            .map(|(i, guest)| {
                let mut query = orbit_incus::InstanceQuery::new(INNER_PROJECT, guest, 90)
                    .map_err(incus::incus_error)?;
                query.socket = orbit_incus::Socket::Path(INNER_SOCKET.into());
                query.socket_root = Some(root.to_owned());
                // The first read waits for the inner Incus to answer.
                if i == 0 {
                    query.ready = orbit_incus::Readiness::Wait;
                }
                // `None` only where the inner Incus answered that it holds no such guest.
                match orbit_incus::instance_read(&query).map_err(incus::incus_error)? {
                    orbit_incus::InstanceRead::Present { status, .. } => Ok(Some(status)),
                    orbit_incus::InstanceRead::Absent => Ok(None),
                    // Any later answer is not an inventory: fail rather than count the guest absent.
                    _ => Err(format!("the inner Incus gave no state for {guest}")),
                }
            })
            .collect()
    }

    fn set_running(&mut self, guest: &str, running: bool) -> Result<(), String> {
        change_guest(self.root()?, guest, running)
    }

    fn set_running_many(
        &mut self,
        guests: &[&str],
        running: bool,
    ) -> Vec<(String, Result<(), String>)> {
        if let [guest] = guests {
            return vec![(guest.to_string(), self.set_running(guest, running))];
        }
        if guests.is_empty() {
            return Vec::new();
        }
        let root = self.root();
        parallel_guests(guests, |guest| change_guest(root.clone()?, guest, running))
    }

    fn in_guest(&mut self, guest: &str, secs: u64, argv: &[&str]) -> Result<String, String> {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        let done = self
            .inner()?
            .exec(
                INNER_PROJECT,
                guest,
                &argv,
                std::time::Instant::now() + Duration::from_secs(secs),
            )
            .map_err(incus::incus_error)?;
        if done.code == 0 {
            Ok(String::from_utf8_lossy(&done.stdout).into_owned())
        } else {
            Err(format!(
                "{} exited with {}: {}",
                argv.first().map_or("", String::as_str),
                done.code,
                incus::tail(&String::from_utf8_lossy(&done.stderr), 5)
            ))
        }
    }

    fn outer(&mut self, secs: u64, argv: &[&str]) -> Result<String, String> {
        incus::exec(self.project, self.name, secs, argv)
    }

    fn push(&mut self, local: &Path, path: &str) -> Result<(), String> {
        let file = std::fs::File::open(local).map_err(|e| format!("{}: {e}", local.display()))?;
        let length = file
            .metadata()
            .map_err(|e| format!("{}: {e}", local.display()))?
            .len();
        let target = orbit_incus::FilePath::new(self.project, self.name, path)
            .map_err(incus::incus_error)?;
        self.files
            .put_file(
                target,
                orbit_incus::FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o600,
                },
                length,
                std::io::BufReader::new(file),
                Instant::now() + Duration::from_secs(300),
            )
            .map_err(incus::incus_error)
    }

    fn push_tool(&mut self, path: &str, content: &[u8]) -> Result<(), String> {
        let target = orbit_incus::FilePath::new(self.project, self.name, path)
            .map_err(incus::incus_error)?;
        self.files
            .publish_file(
                target,
                orbit_incus::FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                },
                content,
                Instant::now() + Duration::from_secs(60),
            )
            .map_err(incus::incus_error)
    }

    fn pause(&mut self, wait: Duration) {
        std::thread::sleep(wait);
    }
}

pub(super) fn unhealthy(check: &str, detail: impl std::fmt::Display) -> ActionError {
    ActionError::coded(UNHEALTHY, format_args!("{check}: {detail}"))
}

/// The published builds of the repository at `url`, read with `token`; none for a repository outside github.com, which
/// has none.
///
/// # Errors
///
/// When a github.com repository's builds cannot be read at all: counting it as a repository without published builds
/// would build in the Instance what CI published.
pub fn published_builds(url: &str, token: Option<&str>) -> Result<Option<GitHub>, ActionError> {
    github_repository(url)
        .map(|repository| GitHub::new(&repository, token).map_err(|e| unhealthy("published", e)))
        .transpose()
}

/// Every guest of the fleet with its state; refuses a guest the inner Incus does not hold.
fn states<'a>(
    sh: &mut impl Inside,
    fleet: &'a NestedFleet,
) -> Result<Vec<(&'a str, String)>, ActionError> {
    let names: Vec<&str> = fleet.guests().collect();
    let read = sh.guests(&names).map_err(|e| unhealthy("incus", e))?;
    let missing: Vec<&str> = names
        .iter()
        .zip(&read)
        .filter(|(_, s)| s.is_none())
        .map(|(n, _)| *n)
        .collect();
    if !missing.is_empty() {
        return Err(unhealthy(
            "guests",
            format_args!("the inner Incus has no {}", missing.join(", ")),
        ));
    }
    Ok(names.into_iter().zip(read.into_iter().flatten()).collect())
}

/// The commit `VERSION` names (`commit=<sha>`).
fn version_commit(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.strip_prefix("commit="))
        .map(str::trim)
}

fn runtime_commit(sh: &mut impl Inside, fleet: &NestedFleet) -> Option<String> {
    let text = sh
        .in_guest(&fleet.hub, 30, &["cat", RUNTIME_VERSION])
        .unwrap_or_default();
    version_commit(&text).map(str::to_owned)
}

/// The SHA-256 of the agent a guest holds as `current`; none when it has none.
fn agent_digest(sh: &mut impl Inside, guest: &str) -> Option<String> {
    sh.in_guest(guest, 30, &["sha256sum", AGENT_BINARY])
        .ok()
        .and_then(|out| first_word(&out))
}

/// A node's agent as [`RUNNING_AGENT`] reads it.
#[derive(Debug, Default)]
struct NodeAgent {
    system: String,
    state: String,
    /// The SHA-256 of the executable the unit runs; none when it runs none.
    running: Option<String>,
}

impl NodeAgent {
    /// Parses [`RUNNING_AGENT`]'s output.
    fn parse(out: &str) -> Self {
        let mut read = Self::default();
        for line in out.lines() {
            match line.split_once(' ') {
                Some(("system", v)) => read.system = v.trim().to_owned(),
                Some(("state", v)) => read.state = v.trim().to_owned(),
                Some(("running", v)) => read.running = first_word(v),
                _ => {}
            }
        }
        read
    }

    /// As [`runtime::Identity::starting`]: the node may still be bringing its agent up.
    fn starting(&self) -> bool {
        self.running.is_none()
            && (matches!(self.system.as_str(), "" | "initializing" | "starting")
                || matches!(self.state.as_str(), "activating" | "reloading" | "active"))
    }
}

fn node_agent(sh: &mut impl Inside, node: &str) -> NodeAgent {
    sh.in_guest(node, 30, &["sh", "-c", RUNNING_AGENT])
        .map(|out| NodeAgent::parse(&out))
        .unwrap_or_default()
}

/// Refuses a fleet about to run out of disk ([`MIN_FREE`]): the inner volume every guest lives on, and the Hub
/// guest's own root, where NATS JetStream stores.
fn storage(sh: &mut impl Inside, fleet: &NestedFleet) -> Result<(), ActionError> {
    let mount = orbit_proto::nested_fleet::MOUNT;
    // The bytes still free on the file system that holds `path`, after a header line.
    let df = |path: &'static str| ["df", "-B1", "--output=avail", "--", path];
    let reads = [
        (
            format!("the inner volume {mount}"),
            sh.outer(30, &df(mount)),
        ),
        (
            format!("{}'s root", fleet.hub),
            sh.in_guest(&fleet.hub, 30, &df("/")),
        ),
    ];
    for (what, read) in reads {
        let out = read.map_err(|e| {
            unhealthy(
                "storage",
                format_args!("cannot read the free space of {what}: {e}"),
            )
        })?;
        let free: u64 = out
            .lines()
            .last()
            .and_then(|bytes| bytes.trim().parse().ok())
            .ok_or_else(|| {
                unhealthy("storage", format_args!("df gave no free space for {what}"))
            })?;
        if free < MIN_FREE {
            return Err(unhealthy(
                "storage",
                format_args!(
                    "{what} has {} MiB free, less than the {} MiB the fleet needs: below 512 MiB NATS JetStream stops and the inner Hub cannot start",
                    free >> 20,
                    MIN_FREE >> 20
                ),
            ));
        }
    }
    Ok(())
}

/// The SHA-256 of the agent a node actually runs: its unit's main process's executable; none when it runs none.
fn running_agent(sh: &mut impl Inside, node: &str) -> Option<String> {
    node_agent(sh, node).running
}

#[derive(Default)]
struct SettleStats {
    retries: u32,
    sleep: Duration,
}

fn startup_waits() -> impl Iterator<Item = Duration> {
    let mut remaining = READY_WAIT;
    let mut pause = Duration::from_millis(100);
    std::iter::from_fn(move || {
        let wait = pause.min(remaining);
        remaining -= wait;
        pause = (pause * 2).min(Duration::from_millis(500));
        (!wait.is_zero()).then_some(wait)
    })
}

/// Return the last observation once startup ends or the sleep budget runs out.
fn settled<S: Inside, T>(
    sh: &mut S,
    budget: &Budget,
    check: &str,
    stats: &mut SettleStats,
    mut read: impl FnMut(&mut S) -> T,
    starting: impl Fn(&T) -> bool,
) -> Result<T, ActionError> {
    let mut last = read(sh);
    for wait in startup_waits() {
        if !starting(&last) {
            break;
        }
        budget.secs(sh, 0, check)?;
        sh.pause(wait);
        stats.retries += 1;
        stats.sleep += wait;
        last = read(sh);
    }
    Ok(last)
}

fn first_word(out: &str) -> Option<String> {
    out.split_whitespace()
        .next()
        .filter(|d| published::is_hex(d, 64))
        .map(str::to_owned)
}

fn api_get(sh: &mut impl Inside, fleet: &NestedFleet, path: &str) -> Result<Value, String> {
    let url = format!("{}/api/v1{path}", fleet.api);
    let out = sh.in_guest(
        &fleet.hub,
        40,
        &[
            "curl",
            "--fail",
            "--silent",
            "--show-error",
            "--noproxy",
            "*",
            "--max-time",
            "30",
            "--",
            &url,
        ],
    )?;
    serde_json::from_str(&out).map_err(|e| format!("GET {path}: {e}"))
}

/// Why a node is not proved, or none: online, every role active, health `healthy`.
fn node_problem(node: &Value) -> Option<String> {
    let data = &node["data"];
    if data["online"] != true {
        return Some("offline".into());
    }
    let inactive: Vec<String> = data["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["status"] != "active")
        .map(|r| {
            format!(
                "{}={}",
                r["role"].as_str().unwrap_or("?"),
                r["status"].as_str().unwrap_or("?")
            )
        })
        .collect();
    if !inactive.is_empty() {
        return Some(format!("roles {}", inactive.join(" ")));
    }
    if data["health"] != "healthy" {
        return Some(format!("health {}", data["health"]));
    }
    None
}

fn proof_waits() -> impl Iterator<Item = Duration> {
    let fast = Duration::from_secs(10);
    [Duration::from_millis(250); 2]
        .into_iter()
        .chain([Duration::from_millis(500); 19])
        .chain(ProbeBackoff {
            pause: Duration::from_secs(1),
            remaining: HEALTH_WAIT - fast,
        })
}

struct ProbeBackoff {
    pause: Duration,
    remaining: Duration,
}

impl ProbeBackoff {
    fn new(remaining: Duration) -> Self {
        Self {
            pause: Duration::from_millis(250),
            remaining,
        }
    }
}

impl Iterator for ProbeBackoff {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        if self.remaining.is_zero() {
            return None;
        }
        let wait = self.pause.min(self.remaining);
        self.remaining -= wait;
        self.pause = (self.pause * 2).min(HEALTH_PAUSE);
        Some(wait)
    }
}

/// The phase's deadline: each step gets at most its own budget and never more than what is left.
struct Budget(Instant);

impl Budget {
    fn secs(&self, sh: &mut impl Inside, cap: u64, check: &str) -> Result<u64, ActionError> {
        let left = self.0.saturating_duration_since(sh.now()).as_secs();
        if left < 30 {
            return Err(unhealthy(
                check,
                format_args!("the fleet phase used its {PHASE_SECONDS} s"),
            ));
        }
        Ok(cap.min(left))
    }
}

/// The inner Hub is ready: it answers, its database is up, and so is what its fleet runs on. In a runtime with a message
/// `bus` that is a bus the Hub can use now, whatever it says of NATS; in one from before it, NATS. The runtime step may
/// keep a recorded runtime from before `/hub/status`, which serves the same status at `/gateway/status`: only a 404 asks
/// there.
fn hub_ready(sh: &mut impl Inside, fleet: &NestedFleet, bus: bool) -> Result<(), String> {
    let status = match api_get(sh, fleet, "/hub/status") {
        Err(error) if error.contains("returned error: 404") => {
            api_get(sh, fleet, "/gateway/status")?
        }
        answer => answer?,
    };
    let data = &status["data"];
    let database = data["database_ok"] == true;
    if bus && database {
        let realtime = api_get(sh, fleet, "/realtime")?;
        return if usable_bus(&realtime["data"]["bus"]) {
            Ok(())
        } else {
            Err("database_ok true, and no usable message bus".into())
        };
    }
    if database && data["nats_connected"] == true {
        Ok(())
    } else if bus {
        Err(format!("database_ok {}", data["database_ok"]))
    } else {
        Err(format!(
            "database_ok {}, nats_connected {}",
            data["database_ok"], data["nats_connected"]
        ))
    }
}

/// Whether the Hub's `bus` says where the message bus is and what to trust it by. It is null while the Hub cannot use it.
fn usable_bus(bus: &Value) -> bool {
    bus["endpoints"]
        .as_array()
        .is_some_and(|endpoints| !endpoints.is_empty())
        && bus["root"].as_str().is_some_and(|root| !root.is_empty())
}

/// Waits for [`hub_ready`] within [`HUB_WAIT`].
fn wait_hub(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    bus: bool,
    budget: &Budget,
) -> Result<(), ActionError> {
    let mut ready = hub_ready(sh, fleet, bus);
    for wait in ProbeBackoff::new(HUB_WAIT) {
        if ready.is_ok() {
            break;
        }
        budget.secs(sh, 0, "gateway")?;
        sh.pause(wait);
        ready = hub_ready(sh, fleet, bus);
    }
    ready.map_err(|e| unhealthy("gateway", e))
}

fn tool(sh: &mut impl Inside, path: &str, check: &str) -> Result<(), ActionError> {
    sh.outer(30, &["test", "-x", path])
        .map(drop)
        .map_err(|_| unhealthy(check, format_args!("the fleet has no {path}")))
}

/// Only these regular files from the verified deploy commit may become root executables.
#[derive(Default)]
pub(super) struct Tools {
    fleet: Option<String>,
    refresh: Option<String>,
}

impl Tools {
    pub(super) fn for_deploy(
        url: &str,
        mirror: &str,
        verified_main: Option<&str>,
        commit: &str,
    ) -> Result<Self, ActionError> {
        if verified_main != Some(commit)
            || github_repository(url).as_deref() != Some("hardimpactdev/orbit")
        {
            return Ok(Self::default());
        }
        let paths = [
            "dev/fanout/fanout-fleet.py",
            "dev/fanout/orbit-runtime-refresh",
        ]
        .map(String::from);
        let mut files =
            orbit_git::source_files(&orbit_git::NodeSystem::new(), mirror, commit, &paths)
                .map_err(|e| unhealthy("tooling", e))?;
        // Missing paths and symlinks have no content. Never follow a link or consult the work tree.
        let [fleet, refresh] = paths.map(|path| files.remove(&path).flatten()?.content);
        Ok(Self { fleet, refresh })
    }
}

fn sync_tool(
    sh: &mut impl Inside,
    path: &str,
    content: &[u8],
    batch: Option<&str>,
) -> Result<(), ActionError> {
    use sha2::{Digest, Sha256};
    let read;
    let installed = match batch {
        Some(output) => output,
        None => {
            read = sh
                .outer(30, &["sh", "-c", READ_RECORDS, "sh", path])
                .map_err(|e| unhealthy("tooling", e))?;
            &read
        }
    };
    let expected = format!("{:x}  {path}", Sha256::digest(content));
    if !installed.lines().any(|line| line == expected) {
        sh.push_tool(path, content)
            .map_err(|e| unhealthy("tooling", e))?;
    }
    Ok(())
}

/// Where the fleet phase reads and writes its records in the container.
pub struct Records {
    /// [`marker`]: the runtime and agent the fleet last converged with.
    pub marker: String,
    /// [`provenance`]: the commit they were proved for, and each binary's source.
    pub provenance: String,
    /// A publish not proved yet ([`runtime::Pending`]), which a retry of the same commit completes.
    pub pending: String,
    /// Where a published build is checked before it goes into `target/release`.
    pub staging: String,
}

impl Records {
    #[must_use]
    pub fn of(prefix: &str) -> Self {
        Self {
            marker: marker(prefix),
            provenance: provenance(prefix),
            pending: format!("{}.pending", provenance(prefix)),
            staging: staging(prefix),
        }
    }
}

// NUL cannot occur in JSON or a marker. Reject a malformed batch and read separately.
// A batch starts with three record paths. A standalone retry probes just one helper.
const READ_RECORDS: &str = r#"if [ "$#" -ge 3 ]; then
    for path in "$1" "$2" "$3"; do cat -- "$path" 2>/dev/null; printf '\0'; done
    shift 3
fi
for p do
    if [ ! -L "$p" ] && [ -f "$p" ] && [ "$(stat -c '%u:%g:%a' -- "$p")" = 0:0:755 ]; then
        sha256sum -- "$p" || exit 1
    fi
done"#;

fn read_records_and_sync_tools(
    sh: &mut impl Inside,
    records: &Records,
    tools: &Tools,
) -> Result<[String; 3], ActionError> {
    let paths = [&*records.provenance, &*records.pending, &*records.marker];
    let mut args = vec!["sh", "-c", READ_RECORDS, "sh", paths[0], paths[1], paths[2]];
    // Hash only the installed counterparts of available Git blobs, in the existing record read.
    let scripts = [
        (FLEET_TOOL, &tools.fleet),
        (RUNTIME_REFRESH, &tools.refresh),
    ]
    .into_iter()
    .filter_map(|(path, script)| Some((path, script.as_ref()?.as_bytes())));
    args.extend(scripts.clone().map(|(path, _)| path));
    if let Ok(out) = sh.outer(30, &args)
        && let [record, pending, marker, installed] = out.split('\0').collect::<Vec<_>>().as_slice()
    {
        for (path, script) in scripts {
            sync_tool(sh, path, script, Some(installed))?;
        }
        return Ok([record, pending, marker].map(|s| (*s).to_owned()));
    }
    for (path, script) in scripts {
        sync_tool(sh, path, script, None)?;
    }
    Ok(paths.map(|path| sh.outer(30, &["cat", path]).unwrap_or_default()))
}

const PERSIST: &str = r#"set -e
write() {
    mkdir -p "$(dirname "$1")"
    printf '%s\n' "$2" > "$1.new"
    mv -f "$1.new" "$1"
}
write "$1" "$2"
if [ "$#" -eq 5 ]; then
    write "$3" "$4"
    rm -f -- "$5"
fi
"#;

/// Runs a mode of the fleet's builds (`reserve`, `agents` or `collect`) on every node, always from this agent's own
/// script: the one in the container can be from a commit or a seed before the shared mount.
fn builds(sh: &mut impl Inside, nodes: &[String], secs: u64, mode: &str) -> Result<String, String> {
    let script = runtime::RUNTIME_REFRESH_SCRIPT;
    let mut argv = vec!["bash", "-c", script, RUNTIME_REFRESH, mode];
    argv.extend(nodes.iter().map(String::as_str));
    sh.outer(secs, &argv)
}

/// Whether the inner Hub shows `node` online and heard from it after `since`; a node it does not know (404) counts,
/// as the join adds it.
fn heard_since(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    node: &str,
    since: DateTime<Utc>,
) -> bool {
    match api_get(sh, fleet, &format!("/nodes/{node}")) {
        Ok(state) => {
            state["data"]["online"] == true
                && state["data"]["last_seen"]
                    .as_str()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .is_some_and(|t| t > since)
        }
        Err(e) => e.contains("error: 404"),
    }
}

/// Puts every node on the Hub's agent `wanted` through the shared mount (`agents` in [`builds`], which refuses a wrong
/// mount of any guest before it stops anything); then waits until each node that changed runs it and the Hub heard from
/// it since. A unit of the Hub's guest that a kept runtime still ran from the previous build moves first, and the Hub is ready again
/// before anything else. `behind` are the nodes that ran another agent, with what they ran. Answers whether an agent
/// changed: an unfinished conversion counts, also where the agent already matched, so the roles converge after it.
fn switch_agents(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    behind: &[(&str, Option<String>)],
    wanted: &str,
    bus: bool,
    budget: &Budget,
) -> Result<bool, ActionError> {
    let secs = budget.secs(sh, budget::AGENTS, "agent")?;
    let output = builds(sh, &fleet.nodes, secs, "agents").map_err(|e| unhealthy("agent", e))?;
    let fallback = sh.wall();
    // The guests share CLOCK_REALTIME. The old process was gone before this stamp.
    let mut stopped = BTreeMap::new();
    let mut moved = false;
    for line in output.lines() {
        match line.split(' ').collect::<Vec<_>>()[..] {
            // A node that was converted and then switched prints both, the later time last.
            ["switched" | "converted", node, stamp] => {
                let stamp: DateTime<Utc> = stamp
                    .parse()
                    .map_err(|_| unhealthy("agent", format_args!("{node} gave no stop time")))?;
                stopped.insert(node, stamp);
            }
            ["moved", _] => moved = true,
            _ => {}
        }
    }
    if moved {
        wait_hub(sh, fleet, bus, budget)?;
    }
    let before = |node: &str| behind.iter().find(|(n, _)| *n == node);
    let mut pending: Vec<&str> = fleet
        .nodes
        .iter()
        .map(String::as_str)
        .filter(|n| before(n).is_some() || stopped.contains_key(n))
        .collect();
    let changed = !pending.is_empty();
    for read in 0..SWITCH_READS {
        pending.retain(|node| {
            // Only a node without an agent unit yet, which the join adds, has none to run.
            let absent = matches!(before(node), Some((_, None))) && !stopped.contains_key(node);
            let runs = absent || running_agent(sh, node).as_deref() == Some(wanted);
            let since = stopped.get(node).copied().unwrap_or(fallback);
            !(runs && heard_since(sh, fleet, node, since))
        });
        if pending.is_empty() || read + 1 == SWITCH_READS {
            break;
        }
        budget.secs(sh, 0, "agent")?;
        sh.pause(SWITCH_PAUSE);
    }
    if pending.is_empty() {
        Ok(changed)
    } else {
        Err(unhealthy(
            "agent",
            format_args!(
                "{} did not run the Hub's agent and report with it",
                pending.join(", ")
            ),
        ))
    }
}

/// Finishes the conversions and deletes the builds nothing uses, once the fleet is proved and recorded. Answers whether
/// each folder now holds one build. What stays is safe and the next phase tries again, so it never fails a proved fleet.
fn collect_builds(sh: &mut impl Inside, fleet: &NestedFleet, budget: &Budget) -> bool {
    let done = budget
        .secs(sh, 120, "builds")
        .map_err(|e| e.to_string())
        .and_then(|secs| builds(sh, &fleet.nodes, secs, "collect"));
    match done {
        Ok(out) if out.trim().is_empty() => true,
        Ok(out) => {
            tracing::info!(builds = %out.trim(), "previous fleet builds are still in use");
            false
        }
        Err(error) => {
            tracing::warn!(%error, "previous fleet builds were not collected");
            false
        }
    }
}

/// Brings the fleet onto `commit` and proves it; see the module. `origin` is what the Machine knows of the commit
/// ([`runtime::Origin`]).
pub fn converge(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    commit: &str,
    records: &Records,
    origin: Origin<'_>,
) -> Result<Value, ActionError> {
    phase(sh, fleet, commit, records, Some(origin))
}

/// Proves that a new task copy's fleet is the one its seed of `commit` was proved with ([`runtime::seeded`]) and is
/// healthy, whatever commit the workspace is at.
pub fn prove_seed(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    commit: &str,
    records: &Records,
) -> Result<Value, ActionError> {
    phase(sh, fleet, commit, records, None)
}

/// The phase of [`converge`] and, without an `origin` to take a runtime from, of [`prove_seed`].
fn phase(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    commit: &str,
    records: &Records,
    origin: Option<Origin<'_>>,
) -> Result<Value, ActionError> {
    let mut last = sh.now();
    let budget = Budget(last + Duration::from_secs(PHASE_SECONDS));
    let mut lap = |now: Instant| {
        let elapsed = millis(now.duration_since(last));
        last = now;
        elapsed
    };
    // 1. The inner Incus and its guests.
    let started: Vec<_> = states(sh, fleet)?
        .into_iter()
        .filter_map(|(g, state)| (state != "Running").then_some(g))
        .collect();
    start(sh, &fleet.hub, &started)?;
    storage(sh, fleet)?;

    let start_ms = lap(sh.now());
    // 2. The runtime for the commit, kept or published, and the Hub's guest then holding and running it.
    // Read once the Hub's guest has brought its units up: a guest just started is Running in Incus before systemd
    // starts the Hub and NATS, and that moment must not count as an unfinished publish.
    let before = settled(
        sh,
        &budget,
        "runtime",
        &mut SettleStats::default(),
        |sh| identity(sh, fleet),
        runtime::Identity::starting,
    )?;
    let version = runtime_commit(sh, fleet);
    let no_tools = Tools::default();
    let tools = origin.as_ref().map_or(&no_tools, |o| &o.tools);
    let [record, pending, recorded] = read_records_and_sync_tools(sh, records, tools)?;
    let rt = match origin {
        None => runtime::seeded(commit, &before, &record)?,
        Some(origin) => runtime::ensure(
            sh,
            &budget,
            commit,
            runtime::Found {
                version: version.as_deref(),
                identity: &before,
                record: serde_json::from_str(record.trim()).ok(),
                pending: serde_json::from_str(pending.trim()).ok(),
                nodes: &fleet.nodes,
            },
            origin,
            &records.staging,
            &records.pending,
        )?,
    };
    let mut changed = Vec::new();
    let mut bus = before.bus.is_some();
    if let Some(files) = &rt.expected {
        changed.push("runtime");
        let built = runtime_commit(sh, fleet);
        if built.as_deref() != Some(commit) {
            return Err(unhealthy(
                "runtime",
                format_args!(
                    "the inner Hub runs the build of {}, not {commit}",
                    built.as_deref().unwrap_or("nothing")
                ),
            ));
        }
        let after = settled(
            sh,
            &budget,
            "runtime",
            &mut SettleStats::default(),
            |sh| identity(sh, fleet),
            runtime::Identity::starting,
        )?;
        if !after.consistent() || after.files() != *files {
            return Err(unhealthy(
                "runtime",
                format_args!(
                    "the Hub's guest does not hold and run the published binaries (orbit-hub {} runs {}, orbit-bus {} runs {}, agent {}); a retry publishes them again",
                    short(&after.hub),
                    short(&after.running_hub),
                    short(after.bus.as_ref().map_or("", |bus| &bus.binary)),
                    short(&after.running_bus),
                    short(&after.agent),
                ),
            ));
        }
        bus = after.bus.is_some();
    }

    let runtime_ms = lap(sh.now());
    // 3. The inner Hub answers with its database up, on the message bus or, without one, on NATS.
    wait_hub(sh, fleet, bus, &budget)?;

    let hub_ready_ms = lap(sh.now());
    // 4. Every node runs the Hub's agent from the shared mount; after a runtime switch, the join.
    let wanted = if rt.expected.is_none() && !before.agent.is_empty() {
        Some(before.agent)
    } else {
        agent_digest(sh, &fleet.hub)
    }
    .ok_or_else(|| unhealthy("agent", format_args!("the inner Hub has no {AGENT_BINARY}")))?;
    let mut agent_stats = SettleStats::default();
    let mut behind = Vec::new();
    for node in &fleet.nodes {
        // As for the Hub: a node just started runs its agent a moment after Incus reports it Running.
        let runs = settled(
            sh,
            &budget,
            "agent",
            &mut agent_stats,
            |sh| node_agent(sh, node),
            NodeAgent::starting,
        )?
        .running;
        if runs.as_deref() != Some(wanted.as_str()) {
            behind.push((node.as_str(), runs));
        }
    }
    if switch_agents(sh, fleet, &behind, &wanted, bus, &budget)? {
        changed.push("agents");
    }
    let agents_ms = lap(sh.now());
    // A publish that completed before an earlier attempt failed is joined again too: its join may not have run.
    if rt.published || rt.kept == Some("pending") {
        tool(sh, FLEET_TOOL, "join")?;
        let secs = budget.secs(sh, budget::JOIN, "join")?;
        // The flag leaves the agents, which are in place, to this phase.
        sh.outer(secs, &[FLEET_TOOL, "join", "--defer-prune"])
            .map_err(|e| unhealthy("join", e))?;
    }

    let join_ms = lap(sh.now());
    // 5. One full converge after any change, or when this runtime and agent were never converged here.
    let runtime_id = if rt.expected.is_none() && !before.runtime_id.is_empty() {
        before.runtime_id
    } else {
        runtime_id(sh, fleet).map_err(|e| unhealthy("runtime", e))?
    };
    let marked = format!("{runtime_id}:{wanted}");
    let converged = !changed.is_empty() || recorded.trim() != marked;
    if converged {
        tool(sh, FLEET_TOOL, "converge")?;
        let secs = budget.secs(sh, budget::CONVERGE, "converge")?;
        sh.outer(secs, &[FLEET_TOOL, "converge"])
            .map_err(|e| unhealthy("converge", e))?;
    }

    let converge_ms = lap(sh.now());
    // 6. Proof, read until every node reported after the converge, within a bound. The publish and the converge wrote
    // to the inner volume: a fleet they left without room is not proved.
    storage(sh, fleet)?;
    let mut waits = proof_waits();
    let mut proof_rounds = 0;
    let mut proof_sleep = Duration::ZERO;
    let mut problems = Vec::new();
    loop {
        proof_rounds += 1;
        problems.clear();
        for node in &fleet.nodes {
            match api_get(sh, fleet, &format!("/nodes/{node}")) {
                Ok(state) => {
                    if let Some(p) = node_problem(&state) {
                        problems.push(format!("{node}: {p}"));
                    }
                }
                Err(e) => problems.push(format!("{node}: {e}")),
            }
        }
        if problems.is_empty() {
            for node in &fleet.nodes {
                if running_agent(sh, node).as_deref() != Some(wanted.as_str()) {
                    problems.push(format!("{node}: runs another agent than the Hub's"));
                }
            }
            if problems.is_empty() {
                match hub_ready(sh, fleet, bus) {
                    Ok(()) => break,
                    Err(e) => problems.push(format!("gateway: {e}")),
                }
            }
        }
        let Some(wait) = waits.next() else {
            return Err(unhealthy("nodes", problems.join("; ")));
        };
        budget.secs(sh, 0, "nodes")?;
        proof_sleep += wait;
        sh.pause(wait);
    }
    // The record names what was proved: the identity read now, which must still be the one the step settled on.
    let proved = identity(sh, fleet);
    if !proved.consistent()
        || proved.runtime_id != runtime_id
        || proved.agent != wanted
        || proved.bus.is_some() != bus
    {
        return Err(unhealthy(
            "runtime",
            "the Hub's guest changed its runtime during the proof",
        ));
    }
    let proof_ms = lap(sh.now());
    let provenance = runtime::Record {
        commit: commit.to_owned(),
        runtime_id,
        hub_sha256: proved.hub,
        agent_sha256: wanted,
        hub: rt.hub.clone(),
        agent: rt.agent.clone(),
        bus: proved
            .bus
            .zip(rt.bus.clone())
            .map(|(files, built)| runtime::BusRecord { files, built }),
    };
    let provenance = serde_json::to_string(&provenance).map_err(|e| unhealthy("record", e))?;
    sh.outer(
        30,
        &[
            "sh",
            "-c",
            PERSIST,
            "sh",
            &records.provenance,
            &provenance,
            &records.marker,
            &marked,
            &records.pending,
        ],
    )
    .map_err(|e| unhealthy("record", e))?;
    let record_ms = lap(sh.now());
    let collected = collect_builds(sh, fleet, &budget);
    Ok(json!({
        "commit": commit,
        "started": started,
        "changed": changed,
        "converged": converged,
        "runtime": rt.value(),
        "collected": collected,
        "nodes": fleet.nodes,
        "timings": {
            "start_ms": start_ms,
            "runtime_ms": runtime_ms,
            "hub_ready_ms": hub_ready_ms,
            "agents_ms": agents_ms,
            "agent_settle_retries": agent_stats.retries,
            "agent_settle_sleep_ms": millis(agent_stats.sleep),
            "join_ms": join_ms,
            "converge_ms": converge_ms,
            "proof_ms": proof_ms,
            "proof_rounds": proof_rounds,
            "proof_sleep_ms": millis(proof_sleep),
            "record_ms": record_ms,
        },
    }))
}

/// What the Hub's guest holds and runs ([`runtime::Identity`]); empty members where a read fails.
fn identity(sh: &mut impl Inside, fleet: &NestedFleet) -> runtime::Identity {
    sh.in_guest(&fleet.hub, 60, &["sh", "-c", runtime::IDENTITY])
        .map(|out| runtime::Identity::parse(&out))
        .unwrap_or_default()
}

/// The first 12 hex digits of a digest, or `none`.
fn short(digest: &str) -> &str {
    if digest.is_empty() {
        "none"
    } else {
        &digest[..digest.len().min(12)]
    }
}

/// The id of the runtime the inner Hub's guest runs (`readlink /opt/orbit-runtime/current`).
fn runtime_id(sh: &mut impl Inside, fleet: &NestedFleet) -> Result<String, String> {
    sh.in_guest(&fleet.hub, 30, &["readlink", RUNTIME_CURRENT])
        .map(|id| id.trim().to_owned())
}

/// Stops the fleet's running guests for a consistent seed pair, the nodes before the Hub; answers them so [`start`]
/// brings them back. A stop that fails starts every guest it had stopped again before it answers.
pub fn stop(sh: &mut impl Inside, fleet: &NestedFleet) -> Result<Vec<String>, ActionError> {
    let running: Vec<&str> = states(sh, fleet)?
        .into_iter()
        .filter(|(_, s)| s == "Running")
        .map(|(g, _)| g)
        .collect();
    stop_running(sh, &fleet.hub, running).map_err(|e| {
        ActionError::coded(
            "instance.container_seed_failed",
            format!("stop the inner fleet: {e}"),
        )
    })
}

/// Stops the inner guests before the container goes (a destroy, or a failed create's cleanup); unlike [`stop`] it
/// accepts a partly provisioned fleet. On an inventory the inner Incus answered, a configured guest it holds no such
/// guest for and a stopped one are skipped, and every present running one is stopped, nodes before the Hub. It
/// fails when the inventory cannot be read, a present guest is in any other state, or a stop fails (the guests it
/// stopped are started again), so the caller detaches nothing. Answers the guests it stopped.
pub fn stop_for_teardown(
    container: &mut Container<'_>,
    fleet: &NestedFleet,
) -> Result<Vec<String>, ActionError> {
    stop_present(&mut container.session(), fleet)
}

fn stop_present(sh: &mut impl Inside, fleet: &NestedFleet) -> Result<Vec<String>, ActionError> {
    let names: Vec<&str> = fleet.guests().collect();
    let read = sh
        .guests(&names)
        .map_err(|e| unhealthy("incus", format_args!("the inner inventory is unknown: {e}")))?;
    let mut running = Vec::new();
    for (guest, state) in names.iter().zip(read) {
        match state.as_deref() {
            None | Some("Stopped") => {}
            Some("Running") => running.push(*guest),
            Some(other) => {
                return Err(unhealthy(
                    "guests",
                    format_args!("{guest} is {other}, neither running nor stopped"),
                ));
            }
        }
    }
    stop_running(sh, &fleet.hub, running).map_err(|e| unhealthy("guests", format!("stop {e}")))
}

fn stop_running(
    sh: &mut impl Inside,
    hub: &str,
    mut running: Vec<&str>,
) -> Result<Vec<String>, String> {
    let has_hub = running.contains(&hub);
    running.retain(|&g| g != hub);
    let mut stopped = Vec::new();
    let mut failed = Vec::new();
    for (guest, result) in sh.set_running_many(&running, false) {
        match result {
            Ok(()) => stopped.push(guest),
            Err(e) => failed.push(format!("{guest}: {e}")),
        }
    }
    if failed.is_empty() && has_hub {
        match sh.set_running(hub, false) {
            Ok(()) => stopped.insert(0, hub.to_owned()),
            Err(e) => failed.push(format!("{hub}: {e}")),
        }
    }
    if failed.is_empty() {
        return Ok(stopped);
    }
    let mut error = failed.join("; ");
    if let Err(e) = start(
        sh,
        hub,
        &stopped.iter().map(String::as_str).collect::<Vec<_>>(),
    ) {
        error.push_str(&format!(". Starting the others again failed too: {e}"));
    }
    Err(error)
}

/// Both inventories put the Hub first when present. Try every guest even after a failure.
pub fn start(sh: &mut impl Inside, hub: &str, mut guests: &[&str]) -> Result<(), ActionError> {
    let mut failed = Vec::new();
    if guests.first() == Some(&hub) {
        if let Err(e) = sh.set_running(hub, true) {
            failed.push(format!("{hub}: {e}"));
        }
        guests = &guests[1..];
    }
    for (g, result) in sh.set_running_many(guests, true) {
        if let Err(e) = result {
            failed.push(format!("{g}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(unhealthy("start", failed.join("; ")))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::published::{Binary, Fetched};
    use super::*;
    use std::collections::BTreeMap;

    const C1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
    const C2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";
    const C3: &str = "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3";
    const RECORD: &str = "/var/lib/orbit/nested-fleet-runtime";
    const PENDING: &str = "/var/lib/orbit/nested-fleet-runtime.pending";
    const MARKER: &str = "/var/lib/orbit/nested-fleet-converged";
    /// The SHA-256 of the Hub binaries in play: the one a fixture starts with, a local build, a published one; the
    /// local and published agent; NATS.
    const G0: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const BUILT_GW: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const BUILT_AG: &str = "3333333333333333333333333333333333333333333333333333333333333333";
    const BUILT_BUS: &str = "7777777777777777777777777777777777777777777777777777777777777777";
    const PUB_BUS: &str = "8888888888888888888888888888888888888888888888888888888888888888";
    const UNIT: &str = "9999999999999999999999999999999999999999999999999999999999999999";
    const PUB_GW: &str = "4444444444444444444444444444444444444444444444444444444444444444";
    const PUB_AG: &str = "5555555555555555555555555555555555555555555555555555555555555555";
    const NATS: &str = "6666666666666666666666666666666666666666666666666666666666666666";
    /// The free space a fixture has unless it names less.
    const PLENTY: u64 = 20 << 30;

    fn records() -> Records {
        Records::of("orbit")
    }

    #[test]
    fn record_scripts_frame_missing_files_and_commit_in_order() {
        use std::{fs, process::Command};
        let dir = tempfile::tempdir().unwrap();
        let run = |script: &str, args: &[&str]| {
            Command::new("sh")
                .current_dir(dir.path())
                .args(["-c", script, "sh"])
                .args(args)
                .output()
                .unwrap()
        };
        let paths = ["record", "pending", "marker"];
        for mask in 0..8 {
            let mut expected = String::new();
            for (i, path) in paths.iter().enumerate() {
                let file = dir.path().join(path);
                if mask & (1 << i) != 0 {
                    let content = format!("{path}\nline two\n");
                    fs::write(file, &content).unwrap();
                    expected.push_str(&content);
                } else if file.exists() {
                    fs::remove_file(file).unwrap();
                }
                expected.push('\0');
            }
            let out = run(READ_RECORDS, &paths);
            assert!(out.status.success());
            assert_eq!(out.stdout, expected.as_bytes());
        }
        // The temporary files belong to the test user. Simulate the installed helpers' metadata.
        let out = run(
            &format!("stat() {{ echo 0:0:755; }}\n{READ_RECORDS}"),
            &["record", "pending", "marker", "record", "marker"],
        );
        assert!(out.status.success());
        let out = String::from_utf8(out.stdout).unwrap();
        let (_, hashes) = out.rsplit_once('\0').unwrap();
        let mut sh = Fleet::default();
        for path in ["record", "marker"] {
            let bytes = fs::read(dir.path().join(path)).unwrap();
            sync_tool(&mut sh, path, &bytes, Some(hashes)).unwrap();
        }
        assert!(sh.pushed_tools.is_empty());

        let args = ["record", "proved", "marker", "live", "pending"];
        let marker = dir.path().join("marker");
        let old = dir.path().join("old");
        fs::hard_link(&marker, &old).unwrap();
        fs::create_dir(dir.path().join("marker.new")).unwrap();
        assert!(!run(PERSIST, &args).status.success());
        assert!(dir.path().join("pending").exists());
        assert_eq!(fs::read(&marker).unwrap(), fs::read(&old).unwrap());
        fs::remove_dir(dir.path().join("marker.new")).unwrap();
        assert!(run(PERSIST, &args).status.success());
        assert_eq!(
            fs::read_to_string(dir.path().join("record")).unwrap(),
            "proved\n"
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "live\n");
        assert_eq!(fs::read_to_string(old).unwrap(), "marker\nline two\n");
        assert!(!dir.path().join("pending").exists());
    }

    /// The real probe over a folder: `current` holds the units' binaries and `exe-<unit>` is the link
    /// `/proc/<MainPID>/exe` would be.
    #[cfg(target_os = "linux")]
    #[test]
    fn identity_counts_only_a_units_own_executable_and_hashes_it_unless_the_live_inode_matches() {
        use std::{fs, os::unix::fs::symlink, process::Command};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["bin", "old/bin", "moved/bin", "lib/systemd"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        symlink(".", root.join("current")).unwrap();
        for (file, content) in [
            ("agent", "agent"),
            ("bin/orbit-hub", "live"),
            ("bin/nats-server", "nats"),
            ("old/bin/orbit-hub", "old"),
            ("lib/systemd/systemd-executor", "systemd"),
        ] {
            fs::write(root.join(file), content).unwrap();
        }
        // An unlinked executable reads as `<path> (deleted)`.
        for (source, deleted) in [
            ("old/bin/orbit-hub", "old/bin/orbit-hub (deleted)"),
            ("bin/orbit-hub", "moved/bin/orbit-hub (deleted)"),
        ] {
            fs::hard_link(root.join(source), root.join(deleted)).unwrap();
        }
        symlink("./bin/nats-server", root.join("exe-nats-server")).unwrap();
        let script = format!(
            r#"
systemctl() {{
  case "$*" in
    is-system-running) echo running ;;
    *ActiveState*orbit-hub.service | *ActiveState*nats-server.service) echo active ;;
    *MainPID*) echo 1 ;;
    *) echo inactive ;;
  esac
}}
sha256sum() {{ echo "$1" >> calls; command sha256sum "$@"; }}
{}
"#,
            runtime::IDENTITY
                .replace("/opt/orbit-runtime/current", "current")
                .replace("/opt/orbit-agent/current/bin/orbit-agent", "agent")
                .replace("/proc/$pid/exe", "exe-$u")
        );
        // The Hub unit's executable, the hashes taken, and whether it runs `current`'s binary (none: it runs nothing).
        for (target, calls, runs) in [
            ("./bin/orbit-hub", 3, Some(true)),
            ("./old/bin/orbit-hub", 4, Some(false)),
            ("./old/bin/orbit-hub (deleted)", 4, Some(false)),
            ("./moved/bin/orbit-hub (deleted)", 4, Some(true)),
            // Read between fork and exec, the main process is still systemd's own executor.
            ("./lib/systemd/systemd-executor", 3, None),
        ] {
            symlink(target, root.join("exe-orbit-hub")).unwrap();
            fs::write(root.join("calls"), "").unwrap();
            let out = Command::new("sh")
                .current_dir(root)
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success());
            let id = runtime::Identity::parse(&String::from_utf8(out.stdout).unwrap());
            assert_eq!(id.running_nats, id.nats, "{target}");
            match runs {
                Some(current) => {
                    assert!(!id.running_hub.is_empty() && !id.starting(), "{target}");
                    assert_eq!(id.running_hub == id.hub, current, "{target}");
                    assert_eq!(id.consistent(), current, "{target}");
                }
                None => {
                    assert!(id.running_hub.is_empty() && !id.consistent(), "{target}");
                    assert!(
                        id.starting(),
                        "an active unit that runs nothing yet is waited on"
                    );
                }
            }
            assert_eq!(
                fs::read_to_string(root.join("calls"))
                    .unwrap()
                    .lines()
                    .count(),
                calls,
                "{target}"
            );
            fs::remove_file(root.join("exe-orbit-hub")).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nodes_agent_runs_only_once_its_main_process_is_the_agent() {
        use sha2::{Digest, Sha256};
        use std::{fs, os::unix::fs::symlink, process::Command};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (file, content) in [
            ("v1/bin/orbit-agent", "agent"),
            ("lib/systemd/systemd-executor", "systemd"),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), content).unwrap();
        }
        let script = format!(
            r#"
systemctl() {{
  case "$*" in
    is-system-running) echo running ;;
    *ActiveState*) echo active ;;
    *MainPID*) echo 1 ;;
  esac
}}
{}
"#,
            RUNNING_AGENT.replace("/proc/$pid/exe", "exe")
        );
        for (target, running) in [
            (
                "./v1/bin/orbit-agent",
                Some(format!("{:x}", Sha256::digest(b"agent"))),
            ),
            // Read between fork and exec: the node is waited on, never switched as if it ran another agent.
            ("./lib/systemd/systemd-executor", None),
        ] {
            symlink(target, root.join("exe")).unwrap();
            let out = Command::new("sh")
                .current_dir(root)
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success());
            let read = NodeAgent::parse(&String::from_utf8(out.stdout).unwrap());
            assert_eq!(read.starting(), running.is_none(), "{target}");
            assert_eq!(read.running, running, "{target}");
            fs::remove_file(root.join("exe")).unwrap();
        }
    }

    /// An inner fleet in memory: what each request answers, and every request made.
    #[derive(Default)]
    pub(in super::super) struct Fleet {
        runtime_commit: String,
        runtime_id: String,
        hub_agent: String,
        /// The agent each node runs.
        node_agents: BTreeMap<String, String>,
        health: BTreeMap<String, Vec<&'static str>>,
        marker: String,
        provenance: String,
        built: Vec<String>,
        installed: Vec<String>,
        pushed: Vec<String>,
        pushed_tools: Vec<(String, Vec<u8>)>,
        tools: BTreeMap<String, Vec<u8>>,
        push_tool_error: Option<String>,
        pub(in super::super) ran: Vec<String>,
        pauses: u32,
        stopped: Vec<String>,
        /// Guests whose start or stop fails.
        stuck: Vec<String>,
        /// The inner Hub's NATS stays down.
        nats_down: bool,
        /// The inner Hub is a build from before `/hub/status`.
        former_routes: bool,
        stale_once_at_proof: bool,
        /// Guests the inner Incus holds no such guest for, guests in another state, and an inventory it cannot answer.
        absent: Vec<String>,
        odd: Vec<(String, &'static str)>,
        inventory_unreadable: bool,
        /// The fake clock: how long the build takes, and the time passed.
        build_takes: Duration,
        clock: Duration,
        start: Option<Instant>,
        /// The checked-out commit (what `orbit-runtime-refresh` names), its cleanliness, and the container's arch.
        head: String,
        dirty: bool,
        arch: Option<&'static str>,
        /// `git rev-list --first-parent` of the head, and what the planner answers per base.
        chain: Vec<String>,
        plans: BTreeMap<String, Vec<&'static str>>,
        /// Exercise the actual launcher against a legacy planner and this target blob.
        target_plan: Option<&'static str>,
        /// Staged builds that fail the container's check.
        bad_staged: Vec<Binary>,
        /// Nodes whose agent never reports after a switch.
        silent: Vec<String>,
        fail_switch: bool,
        fail_converge: bool,
        fail_persist: bool,
        /// What `agents` prints instead of the switches it made.
        switch_output: Option<String>,
        /// Nodes whose conversion to the shared mount is not finished: `collect` finishes them.
        pub(in super::super) converting: Vec<String>,
        /// What `collect` prints, or why it fails.
        pub(in super::super) collects: Option<Result<String, String>>,
        /// A guest's mount is not the read-only outer folder.
        wrong_mount: bool,
        /// The Hub's guest runs NATS from the previous build, with the bytes of the current one.
        pinned_nats: bool,
        /// Status reads that find the Hub without NATS after it moved.
        nats_moves: u32,
        /// `reserve` finds no room.
        no_room: bool,
        seen: BTreeMap<String, DateTime<Utc>>,
        batches: Vec<(bool, Vec<String>)>,
        /// Health reads move on only after a converge.
        converged: bool,
        /// The runtime's `orbit-gateway` (empty: [`G0`]) and what its unit runs (none: the same).
        hub_bin: String,
        running_hub: Option<String>,
        /// The SHA-256 of `target/release/orbit-hub` and `orbit-agent`, when both are there.
        target: Option<(String, String)>,
        /// The checkout has the message bus, and the SHA-256 of the unit it has for it.
        bus_unit: Option<&'static str>,
        /// `target/release/orbit-bus` and `orbit-bus.service`.
        target_bus: Option<String>,
        target_bus_unit: Option<String>,
        /// The runtime's Hub has `bus-config`, and its message bus with what its unit runs (none: the same).
        bus_hub: bool,
        bus: Option<runtime::BusFiles>,
        running_bus: Option<String>,
        /// The Hub says that it cannot use the message bus.
        bus_down: bool,
        /// The Hub is one that no longer speaks NATS.
        bus_only: bool,
        pending: String,
        /// How many publishes fail after `current` and `VERSION` moved, before the Hub restarts and the agent
        /// folder moves; and whether the units never pick up a new runtime.
        refresh_breaks: u32,
        units_stuck: bool,
        /// The bases the planner ran from, each run with its own copy of the planner.
        planned: Vec<String>,
        /// After a guest starts, how many reads still find systemd starting its units (no main process yet).
        boot_reads: u32,
        booting: BTreeMap<String, u32>,
        /// The Hub's units fail to start: the guest is booted, the units failed.
        units_failed: bool,
        /// Every read of a guest's units.
        unit_reads: u32,
        /// Per guest, the reads that find a unit mid-restart: active, its main process still `systemd-executor`.
        restarting: BTreeMap<String, u32>,
        /// The bytes free on the inner volume and in the Hub guest's root (none: plenty), what a converge writes to
        /// the latter, and an inner volume `df` cannot read.
        pool_free: Option<u64>,
        hub_free: Option<u64>,
        converge_uses: u64,
        pool_unreadable: bool,
    }

    impl Fleet {
        fn tool_digest(&self, path: &str) -> String {
            use sha2::{Digest, Sha256};
            let bytes = self
                .tools
                .get(path)
                .map_or(b"old".as_slice(), Vec::as_slice);
            format!("{:x}  {path}\n", Sha256::digest(bytes))
        }

        fn current_hub(&self) -> String {
            if self.hub_bin.is_empty() {
                G0.into()
            } else {
                self.hub_bin.clone()
            }
        }

        /// `target/release` holds what the runtime holds: a runtime the workspace built.
        fn settled(mut self) -> Self {
            self.target = Some((self.current_hub(), self.hub_agent.clone()));
            self
        }

        /// Whether `guest` is still bringing its units up: each read moves its boot on.
        fn boots(&mut self, guest: &str) -> bool {
            self.unit_reads += 1;
            match self.booting.get_mut(guest) {
                Some(left) if *left > 0 => {
                    *left -= 1;
                    true
                }
                _ => false,
            }
        }

        /// Whether this read finds `guest`'s unit mid-restart.
        fn restarts(&mut self, guest: &str) -> bool {
            match self.restarting.get_mut(guest) {
                Some(left) if *left > 0 => {
                    *left -= 1;
                    true
                }
                _ => false,
            }
        }

        fn set_target(&mut self, binary: Binary, digest: &str) {
            let (g, a) = self
                .target
                .clone()
                .unwrap_or_else(|| (G0.into(), OLD.into()));
            self.target = Some(match binary {
                Binary::Hub => (digest.into(), a),
                Binary::Agent => (g, digest.into()),
                Binary::Bus => {
                    self.target_bus = Some(digest.into());
                    return;
                }
            });
        }

        fn wall_now(&mut self) -> DateTime<Utc> {
            DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap()
                + chrono::Duration::from_std(self.clock).unwrap()
        }
    }

    impl Inside for Fleet {
        fn guests(&mut self, names: &[&str]) -> Result<Vec<Option<String>>, String> {
            if self.inventory_unreadable {
                return Err("the inner Incus did not answer".into());
            }
            Ok(names
                .iter()
                .map(|g| {
                    if self.absent.iter().any(|a| a == g) {
                        None
                    } else if let Some((_, s)) = self.odd.iter().find(|(o, _)| o == g) {
                        Some((*s).into())
                    } else {
                        Some(
                            if self.stopped.iter().any(|s| s == g) {
                                "Stopped"
                            } else {
                                "Running"
                            }
                            .into(),
                        )
                    }
                })
                .collect())
        }

        fn set_running(&mut self, guest: &str, running: bool) -> Result<(), String> {
            self.ran.push(format!(
                "{} {guest}",
                if running { "start" } else { "stop" }
            ));
            if self.stuck.iter().any(|s| s == guest) {
                return Err("stuck".into());
            }
            if running {
                self.stopped.retain(|s| s != guest);
                self.booting.insert(guest.into(), self.boot_reads);
            } else {
                self.stopped.push(guest.into());
            }
            Ok(())
        }

        fn set_running_many(
            &mut self,
            guests: &[&str],
            running: bool,
        ) -> Vec<(String, Result<(), String>)> {
            self.batches
                .push((running, guests.iter().map(|g| g.to_string()).collect()));
            guests
                .iter()
                .map(|&g| (g.into(), self.set_running(g, running)))
                .collect()
        }

        fn in_guest(&mut self, guest: &str, _secs: u64, argv: &[&str]) -> Result<String, String> {
            self.ran.push(format!("{guest}: {}", argv.join(" ")));
            match argv {
                ["cat", RUNTIME_VERSION] => Ok(format!("commit={}\n", self.runtime_commit)),
                ["df", "-B1", "--output=avail", "--", "/"] => Ok(format!(
                    "       Avail\n{}\n",
                    self.hub_free.unwrap_or(PLENTY)
                )),
                ["readlink", _] => Ok(format!("{}\n", self.runtime_id)),
                ["sha256sum", _] if guest == "gateway" => {
                    Ok(format!("{}  {AGENT_BINARY}\n", self.hub_agent))
                }
                ["sh", "-c", runtime::IDENTITY] => {
                    let current = self.current_hub();
                    let files = format!(
                        "runtime_id {}\ncurrent_orbit-gateway {current}\ncurrent_nats-server {NATS}\nagent {}\n",
                        self.runtime_id, self.hub_agent
                    );
                    if self.boots(guest) {
                        return Ok(format!(
                            "system starting\n{files}state_orbit-gateway activating\nstate_nats-server activating\n"
                        ));
                    }
                    if self.units_failed {
                        return Ok(format!(
                            "system degraded\n{files}state_orbit-gateway failed\nstate_nats-server failed\n"
                        ));
                    }
                    let running = self.running_hub.clone().unwrap_or_else(|| current.clone());
                    let mut files = files;
                    if self.bus_hub {
                        files += "bus_hub yes\n";
                    }
                    if let Some(bus) = &self.bus {
                        let running = self.running_bus.as_ref().unwrap_or(&bus.binary);
                        files += &format!(
                            "current_orbit-bus {}\nbus_unit {}\nstate_orbit-bus active\nrunning_orbit-bus {running}\n",
                            bus.binary, bus.unit
                        );
                    }
                    let mut out = format!(
                        "system running\n{files}state_orbit-gateway active\nrunning_orbit-gateway {running}\nstate_nats-server active\nrunning_nats-server {NATS}\n"
                    );
                    // Mid-restart the Hub's unit is active and runs nothing of its own yet.
                    if self.restarts(guest) {
                        out = out
                            .lines()
                            .filter(|line| !line.starts_with("running_orbit-"))
                            .map(|line| format!("{line}\n"))
                            .collect();
                    }
                    Ok(out)
                }
                ["sh", "-c", RUNNING_AGENT] => {
                    if self.boots(guest) {
                        return Ok("system starting\nstate inactive\n".into());
                    }
                    if self.restarts(guest) {
                        return Ok("system running\nstate active\n".into());
                    }
                    if self.stale_once_at_proof
                        && guest == "app-prod"
                        && self.ran.iter().any(|r| r.ends_with("/nodes/app-prod"))
                    {
                        self.stale_once_at_proof = false;
                        return Ok(format!("system running\nstate active\nrunning {OLD}\n"));
                    }
                    let digest = self.node_agents[guest].clone();
                    Ok(format!("system running\nstate active\nrunning {digest}\n"))
                }
                ["curl", .., url] => {
                    if self.former_routes && url.ends_with("/hub/status") {
                        return Err(
                            "curl exited with 22: curl: (22) The requested URL returned error: 404"
                                .into(),
                        );
                    }
                    if url.ends_with("/hub/status")
                        || (self.former_routes && url.ends_with("/gateway/status"))
                    {
                        let nats = !self.nats_down && self.nats_moves == 0;
                        self.nats_moves = self.nats_moves.saturating_sub(1);
                        if self.bus_only {
                            return Ok(json!({"data": {"database_ok": true}}).to_string());
                        }
                        return Ok(
                            json!({"data": {"database_ok": true, "nats_connected": nats}})
                                .to_string(),
                        );
                    }
                    if url.ends_with("/realtime") {
                        let bus = (self.bus.is_some() && !self.bus_down).then(|| {
                            json!({"endpoints": ["quic://10.232.2.11:4470"], "root": "synthetic root"})
                        });
                        return Ok(json!({"data": {"bus": bus}}).to_string());
                    }
                    let node = url.rsplit('/').next().unwrap().to_owned();
                    let seen = if let Some(seen) = self.seen.get(&node) {
                        *seen
                    } else if self.silent.contains(&node) {
                        DateTime::<Utc>::from_timestamp(1_799_999_000, 0).unwrap()
                    } else {
                        self.wall_now() + chrono::Duration::seconds(1)
                    };
                    let converged = self.converged;
                    let queue = self.health.get_mut(&node).unwrap();
                    let health = if queue.len() > 1 && converged {
                        queue.remove(0)
                    } else {
                        queue[0]
                    };
                    Ok(json!({"data": {"online": true, "health": health,
                        "last_seen": seen.to_rfc3339(),
                        "roles": [{"role": "app-dev", "status": "active"}]}})
                    .to_string())
                }
                other => Err(format!("unexpected {other:?}")),
            }
        }

        fn outer(&mut self, _secs: u64, argv: &[&str]) -> Result<String, String> {
            self.ran.push(argv.join(" "));
            match argv {
                ["test", "-x", _]
                | ["install", "-d", ..]
                | ["rm", "-rf", ..]
                | ["ln", "-f", "-T", ..] => Ok(String::new()),
                ["df", "-B1", "--output=avail", "--", "/srv/inner-pool"] => {
                    if self.pool_unreadable {
                        return Err("df exited with 1: df: /srv/inner-pool: No such file".into());
                    }
                    Ok(format!(
                        "       Avail\n{}\n",
                        self.pool_free.unwrap_or(PLENTY)
                    ))
                }
                [
                    "sh",
                    "-c",
                    READ_RECORDS,
                    "sh",
                    RECORD,
                    PENDING,
                    MARKER,
                    paths @ ..,
                ] => Ok(format!(
                    "{}\0{}\0{}\0{}",
                    self.provenance,
                    self.pending,
                    self.marker,
                    paths
                        .iter()
                        .map(|p| self.tool_digest(p))
                        .collect::<String>()
                )),
                [
                    "sh",
                    "-c",
                    PERSIST,
                    "sh",
                    RECORD,
                    value,
                    MARKER,
                    marker,
                    PENDING,
                ] => {
                    if self.fail_persist {
                        return Err("record write failed".into());
                    }
                    self.provenance = format!("{value}\n");
                    self.marker = format!("{marker}\n");
                    self.pending.clear();
                    Ok(String::new())
                }
                ["sh", "-c", READ_RECORDS, "sh", RUNTIME_REFRESH] => {
                    Ok(self.tool_digest(RUNTIME_REFRESH))
                }
                ["sha256sum", "--", bus] if bus.ends_with("/orbit-bus") => self
                    .target_bus
                    .as_ref()
                    .map(|digest| format!("{digest}  orbit-bus\n"))
                    .ok_or_else(|| "sha256sum: No such file or directory".into()),
                ["sha256sum", "--", bus, _] if bus.ends_with("/orbit-bus") => self
                    .target_bus
                    .as_ref()
                    .zip(self.target_bus_unit.as_ref())
                    .map(|(b, u)| format!("{b}  orbit-bus\n{u}  orbit-bus.service\n"))
                    .ok_or_else(|| "sha256sum: No such file or directory".into()),
                ["sha256sum", "--", _, _] => self
                    .target
                    .as_ref()
                    .map(|(g, a)| format!("{g}  orbit-hub\n{a}  orbit-agent\n"))
                    .ok_or_else(|| "sha256sum: No such file or directory".into()),
                ["uname", "-m"] => Ok(format!("{}\n", self.arch.unwrap_or("x86_64"))),
                ["su", "-", "agent", "-c", command] => {
                    if command.contains("cargo build") {
                        let packages: Vec<String> =
                            command.split(" -p ").skip(1).map(str::to_owned).collect();
                        for p in &packages {
                            match p.as_str() {
                                "orbit-gateway" | "orbit-hub" => {
                                    self.set_target(Binary::Hub, BUILT_GW)
                                }
                                "orbit-agent" => self.set_target(Binary::Agent, BUILT_AG),
                                "orbit-bus" => self.set_target(Binary::Bus, BUILT_BUS),
                                _ => panic!("unexpected fleet package {p}"),
                            }
                        }
                        self.built.push(packages.join(","));
                        self.clock += self.build_takes;
                        Ok(String::new())
                    } else if command.contains("Cargo.toml") {
                        // Every checkout with the message bus has the Hub's current crate.
                        let bus = self.bus_unit.is_some();
                        Ok(if bus { "hub\n" } else { "gateway\n" }.into())
                    } else if command
                        .contains("if test -f crates/agent/assets/systemd/orbit-bus.service")
                    {
                        Ok(if self.bus_unit.is_some() {
                            "bus\n"
                        } else {
                            "none\n"
                        }
                        .into())
                    } else if command
                        .contains("install -m 0644 crates/agent/assets/systemd/orbit-bus.service")
                    {
                        self.target_bus_unit = self.bus_unit.map(str::to_owned);
                        Ok(String::new())
                    } else if command.contains("git rev-parse HEAD") {
                        Ok(if !command.contains(&self.head) {
                            "other\n"
                        } else if self.dirty {
                            "dirty\n"
                        } else {
                            "clean\n"
                        }
                        .into())
                    } else if command.contains("git rev-list") {
                        Ok(self.chain.join("\n") + "\n")
                    } else if let Some(rest) = command.split("\"$d\" ").nth(1) {
                        let base = &rest[..40];
                        assert_eq!(
                            *command,
                            format!("cd /srv/workspace && {}", runtime::planner_command(base)),
                            "the planner is the base's own: {command}"
                        );
                        self.planned.push(base.to_owned());
                        let releases = self
                            .plans
                            .get(base)
                            .ok_or_else(|| format!("no plan from {base}"))?;
                        if let Some(target) = self.target_plan {
                            let source = format!(
                                "print('releases={}')",
                                serde_json::to_string(releases).unwrap()
                            );
                            return runtime::run_planner(base, &source, target);
                        }
                        Ok(format!(
                            "rust=true\nreleases={}\ndocs=false\n",
                            serde_json::to_string(releases).unwrap()
                        ))
                    } else {
                        Err(format!("unexpected {command}"))
                    }
                }
                ["sh", "-c", script, "sh", path, ..]
                    if [runtime::CHECK_HUB, runtime::CHECK_AGENT, runtime::CHECK_BUS]
                        .contains(script) =>
                {
                    let binary = if path.contains("orbit-hub") {
                        Binary::Hub
                    } else if path.contains("orbit-bus") {
                        Binary::Bus
                    } else {
                        Binary::Agent
                    };
                    if self.bad_staged.contains(&binary) {
                        Err("it names itself 'orbit-gateway other'".into())
                    } else {
                        Ok(String::new())
                    }
                }
                ["mv", "-f", "-T", "--", _, to] => {
                    self.installed.push((*to).to_owned());
                    if to.ends_with("orbit-hub") {
                        self.set_target(Binary::Hub, PUB_GW);
                    } else if to.ends_with("orbit-bus") {
                        self.set_target(Binary::Bus, PUB_BUS);
                    } else {
                        self.set_target(Binary::Agent, PUB_AG);
                    }
                    Ok(String::new())
                }
                [RUNTIME_REFRESH] => {
                    let (hub, agent) = self.target.clone().ok_or("no build to publish")?;
                    // What the Hub's unit ran before: a unit that does not restart keeps running it.
                    let old = self
                        .running_hub
                        .clone()
                        .unwrap_or_else(|| self.current_hub());
                    // `current` and VERSION move first, then the agent folder, then the units restart.
                    self.runtime_commit.clone_from(&self.head);
                    self.runtime_id = "fedcba987654".into();
                    self.hub_bin = hub;
                    if self.refresh_breaks > 0 {
                        self.refresh_breaks -= 1;
                        self.running_hub = Some(old);
                        return Err("orbit-runtime-refresh exited with 1: cut off".into());
                    }
                    self.hub_agent = agent;
                    self.running_hub = self.units_stuck.then_some(old);
                    // The script takes the bus with a Hub that has it, and refuses one without.
                    self.bus_hub = self.bus_unit.is_some();
                    self.bus = None;
                    if self.bus_hub {
                        let files = self.target_bus.clone().zip(self.target_bus_unit.clone());
                        let (binary, unit) = files.ok_or("target/release has no orbit-bus")?;
                        self.bus = Some(runtime::BusFiles { binary, unit });
                    }
                    Ok(String::new())
                }
                [
                    "bash",
                    "-c",
                    runtime::RUNTIME_REFRESH_SCRIPT,
                    RUNTIME_REFRESH,
                    "reserve",
                    "app-dev",
                    "app-prod",
                ] => {
                    if self.no_room {
                        return Err("no third build".into());
                    }
                    Ok(format!(
                        "{}\n",
                        json!({"runtime_id": LIVE, "agent_id": LIVE})
                    ))
                }
                [
                    "bash",
                    "-c",
                    runtime::RUNTIME_REFRESH_SCRIPT,
                    RUNTIME_REFRESH,
                    "agents",
                    nodes @ ..,
                ] => {
                    if self.fail_switch {
                        return Err("switch failed".into());
                    }
                    if self.wrong_mount {
                        return Err("app-dev: its agent device is not /srv/orbit-agent".into());
                    }
                    let stamp = self.wall_now().to_rfc3339();
                    let mut out = String::new();
                    if std::mem::take(&mut self.pinned_nats) {
                        self.nats_moves = 2;
                        out += "moved nats-server\n";
                    }
                    for node in nodes {
                        if self.converting.iter().any(|n| n == node) {
                            out += &format!("converted {node} {stamp}\n");
                        }
                        let runs = self
                            .node_agents
                            .insert((*node).into(), self.hub_agent.clone());
                        if runs.as_ref() != Some(&self.hub_agent) {
                            out += &format!("switched {node} {stamp}\n");
                        }
                    }
                    Ok(self.switch_output.clone().unwrap_or(out))
                }
                [
                    "bash",
                    "-c",
                    runtime::RUNTIME_REFRESH_SCRIPT,
                    RUNTIME_REFRESH,
                    "collect",
                    ..,
                ] => {
                    assert!(!self.provenance.is_empty() && self.pending.is_empty());
                    assert!(!self.pinned_nats, "NATS moves before the collection");
                    let done = self.collects.clone().unwrap_or(Ok(String::new()));
                    if done.is_ok() {
                        self.converting.clear();
                    }
                    done
                }
                [FLEET_TOOL, "converge"] => {
                    if self.fail_converge {
                        return Err("converge failed".into());
                    }
                    self.converged = true;
                    if let Some(free) = &mut self.hub_free {
                        *free = free.saturating_sub(self.converge_uses);
                    }
                    Ok(String::new())
                }
                [FLEET_TOOL, "join", "--defer-prune"] => Ok(String::new()),
                ["cat", MARKER] => Ok(self.marker.clone()),
                ["cat", RECORD] => Ok(self.provenance.clone()),
                ["cat", PENDING] => Ok(self.pending.clone()),
                ["sh", "-c", PERSIST, "sh", PENDING, value] => {
                    self.pending = format!("{value}\n");
                    Ok(String::new())
                }
                // The real trim of a target that holds the current binaries and what built them.
                ["python3", "-I", "-c", runtime::TRIM, ..] => {
                    let (hub, agent) = self.target.take().ok_or("no binaries")?;
                    let root = tempfile::tempdir().unwrap();
                    let release = root.path().join("srv/workspace/target/release");
                    std::fs::create_dir_all(release.join("build")).unwrap();
                    for (file, content) in [
                        ("orbit-hub", &hub),
                        ("orbit-agent", &agent),
                        ("build/a", &hub),
                    ] {
                        std::fs::write(release.join(file), content).unwrap();
                    }
                    let out = runtime::run_trim(root.path(), argv)?;
                    assert!(!release.join("build").exists());
                    let read = |name| std::fs::read_to_string(release.join(name)).ok();
                    self.target = read("orbit-hub").zip(read("orbit-agent"));
                    Ok(out)
                }
                other => Err(format!("unexpected {other:?}")),
            }
        }

        fn push(&mut self, local: &Path, path: &str) -> Result<(), String> {
            self.pushed.push(format!("{} -> {path}", local.display()));
            Ok(())
        }

        fn push_tool(&mut self, path: &str, content: &[u8]) -> Result<(), String> {
            self.ran.push(format!("push_tool {path}"));
            self.pushed_tools.push((path.to_owned(), content.to_vec()));
            if let Some(err) = &self.push_tool_error {
                return Err(err.clone());
            }
            self.tools.insert(path.to_owned(), content.to_vec());
            Ok(())
        }

        fn pause(&mut self, wait: Duration) {
            self.pauses += 1;
            self.clock += wait;
        }

        fn now(&mut self) -> Instant {
            *self.start.get_or_insert_with(Instant::now) + self.clock
        }

        fn wall(&mut self) -> DateTime<Utc> {
            self.wall_now()
        }
    }

    /// `builds-main` in memory: the commits holding each binary's pair, the ones that do not verify, and every fetch.
    #[derive(Default)]
    struct Builds {
        pairs: Vec<(Binary, String)>,
        corrupt: Vec<Binary>,
        fetched: Vec<String>,
        reads: u32,
    }

    impl Releases for Builds {
        fn has(&mut self, binary: Binary, commit: &str) -> Result<bool, String> {
            self.reads += 1;
            Ok(self.pairs.iter().any(|(b, c)| *b == binary && c == commit))
        }

        fn fetch(&mut self, binary: Binary, commit: &str) -> Result<Fetched, String> {
            self.fetched.push(binary.asset(commit));
            if self.corrupt.contains(&binary) {
                return Err(format!(
                    "{}: the download's SHA-256 is not the published one",
                    binary.asset(commit)
                ));
            }
            Ok(Fetched {
                name: binary.asset(commit),
                path: Path::new("/tmp/orbit-published").join(binary.asset(commit)),
                sha256: "d".repeat(64),
            })
        }
    }

    /// [`converge`] of a proved fleet at its commit, whose agents, runtime and records all match.
    pub(in super::super) fn unchanged() -> Fleet {
        recorded()
    }

    pub(in super::super) fn converge_unchanged(sh: &mut Fleet) -> Result<Value, ActionError> {
        converge(sh, &fleet(), C1, &records(), Origin::local())
    }

    /// [`unchanged`] with a provenance record that does not parse.
    pub(in super::super) fn corrupt() -> Fleet {
        Fleet {
            provenance: "{\"commit\":".into(),
            ..recorded()
        }
    }

    pub(in super::super) fn prove_seed_c1(sh: &mut Fleet) -> Result<Value, ActionError> {
        prove_seed(sh, &fleet(), C1, &records())
    }

    fn fleet() -> NestedFleet {
        NestedFleet {
            api: "http://10.232.2.11:8080".into(),
            hub: "gateway".into(),
            nodes: vec!["app-dev".into(), "app-prod".into()],
            inner_size: None,
            memory: None,
            swap: None,
        }
    }

    const NEW: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const LIVE: &str = "0123456789ab";
    const PUBLISHED: &str = "fedcba987654";

    fn agents(app_dev: &str, app_prod: &str) -> BTreeMap<String, String> {
        [
            ("app-dev".into(), app_dev.into()),
            ("app-prod".into(), app_prod.into()),
        ]
        .into()
    }

    fn healthy() -> BTreeMap<String, Vec<&'static str>> {
        [
            ("app-dev".into(), vec!["healthy"]),
            ("app-prod".into(), vec!["healthy"]),
        ]
        .into()
    }

    /// The #94 case: a new commit's agent went onto the nodes, but app-dev kept its old runtime until a converge.
    fn stale() -> Fleet {
        Fleet {
            runtime_commit: C1.into(),
            runtime_id: LIVE.into(),
            hub_agent: NEW.into(),
            node_agents: agents(OLD, NEW),
            health: [
                ("app-dev".into(), vec!["drifted", "drifted", "healthy"]),
                ("app-prod".into(), vec!["healthy"]),
            ]
            .into(),
            marker: format!("{LIVE}:{OLD}\n"),
            stopped: vec!["app-prod".into()],
            head: C2.into(),
            ..Fleet::default()
        }
    }

    fn record(commit: &str) -> runtime::Record {
        runtime::Record {
            commit: commit.into(),
            runtime_id: LIVE.into(),
            hub_sha256: G0.into(),
            agent_sha256: NEW.into(),
            hub: runtime::Built::Published {
                commit: commit.into(),
                sha256: "b".repeat(64),
            },
            agent: runtime::Built::Build {
                commit: commit.into(),
            },
            bus: None,
        }
    }

    /// A fleet proved for C1 (its record names the identity it runs), now at a clean checkout of C2.
    fn recorded() -> Fleet {
        Fleet {
            runtime_commit: C1.into(),
            runtime_id: LIVE.into(),
            hub_agent: NEW.into(),
            node_agents: agents(NEW, NEW),
            health: healthy(),
            marker: format!("{LIVE}:{NEW}\n"),
            provenance: serde_json::to_string(&record(C1)).unwrap(),
            head: C2.into(),
            chain: vec![C2.into(), C1.into()],
            ..Fleet::default()
        }
    }

    /// The trusted commits (main's first-parent chain) and the published builds.
    fn trusting<'a>(main: &'a [&'a str], builds: &'a mut Builds) -> Origin<'a> {
        Origin {
            tools: Tools::default(),
            on_main: Box::new(move |c| Ok(main.contains(&c))),
            releases: Some(builds),
        }
    }

    fn at(sh: &Fleet, cmd: &str) -> usize {
        sh.ran
            .iter()
            .position(|r| r.starts_with(cmd))
            .unwrap_or_else(|| panic!("{cmd} never ran: {:#?}", sh.ran))
    }

    fn ran(sh: &Fleet, part: &str) -> bool {
        sh.ran.iter().any(|r| r.contains(part))
    }

    /// The start of a run of the builds script's `mode` in [`Fleet::ran`].
    fn builds_run(mode: &str) -> String {
        format!(
            "bash -c {} {RUNTIME_REFRESH} {mode} app-dev app-prod",
            runtime::RUNTIME_REFRESH_SCRIPT
        )
    }

    fn proved(sh: &Fleet) -> runtime::Record {
        serde_json::from_str(sh.provenance.trim()).unwrap()
    }

    /// A repository outside github.com has no published builds, so its binaries are built. A github.com repository
    /// always has a reader: one that cannot be made fails the phase and is never taken for "no published builds".
    #[test]
    fn only_a_github_repository_has_published_builds_to_read() {
        let read = |url| published_builds(url, None).unwrap().is_some();
        assert!(read("https://github.com/hardimpactdev/orbit.git"));
        assert!(!read("https://gitlab.com/hardimpactdev/orbit.git"));
    }

    #[test]
    fn settled_reads_through_the_full_startup_budget() {
        let mut sh = recorded();
        let budget = Budget(sh.now() + Duration::from_secs(PHASE_SECONDS));
        let mut stats = SettleStats::default();
        let last = settled(
            &mut sh,
            &budget,
            "agent",
            &mut stats,
            |sh| sh.clock,
            |_| true,
        )
        .unwrap();
        assert_eq!(last, Duration::from_secs(90));
        assert_eq!(stats.sleep, last);
        assert_eq!(stats.retries, 182);
    }

    #[test]
    fn startup_and_proof_preserve_sleep_budgets() {
        let startup: Vec<_> = startup_waits().collect();
        assert_eq!(
            startup[..4],
            [100, 200, 400, 500].map(Duration::from_millis)
        );
        assert!(startup.iter().all(|w| *w <= Duration::from_millis(500)));
        assert_eq!(startup.iter().sum::<Duration>(), Duration::from_secs(90));
        let proof: Vec<_> = proof_waits().collect();
        assert_eq!(proof[..2], [Duration::from_millis(250); 2]);
        assert_eq!(proof[2..21], [Duration::from_millis(500); 19]);
        assert_eq!(proof[21..25], [1, 2, 4, 5].map(Duration::from_secs));
        assert_eq!(proof.iter().sum::<Duration>(), Duration::from_secs(175));
    }

    #[test]
    fn proof_rechecks_every_binary_after_a_healthy_round_has_a_stale_agent() {
        let mut sh = recorded();
        sh.stale_once_at_proof = true;
        converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(sh.pauses, 1);
        let mut proof = sh.ran.iter().skip_while(|r| !r.ends_with("/nodes/app-dev"));
        for _ in 0..2 {
            for node in ["app-dev", "app-prod"] {
                assert!(proof.next().unwrap().ends_with(&format!("/nodes/{node}")));
            }
            for node in ["app-dev", "app-prod"] {
                assert_eq!(
                    proof.next().unwrap(),
                    &format!("{node}: sh -c {RUNNING_AGENT}")
                );
            }
        }
        assert!(proof.next().unwrap().ends_with("/hub/status"));
        assert!(proof.next().unwrap().ends_with(runtime::IDENTITY));
    }

    #[test]
    fn probe_backoff_caps_and_clamps_to_each_sleep_budget() {
        assert_eq!(ProbeBackoff::new(Duration::ZERO).next(), None);
        for seconds in [60, 175] {
            let budget = Duration::from_secs(seconds);
            let waits: Vec<_> = ProbeBackoff::new(budget).collect();
            assert_eq!(waits.iter().sum::<Duration>(), budget);
            assert_eq!(
                waits[..5],
                [250, 500, 1000, 2000, 4000].map(Duration::from_millis)
            );
            let (last, capped) = waits[5..].split_last().unwrap();
            assert!(capped.iter().all(|&wait| wait == Duration::from_secs(5)));
            assert_eq!(*last, Duration::from_millis(2250));
        }
    }

    /// A copy of a seed taken before the Hub's routes moved keeps the seed's recorded runtime, which serves only the
    /// former status route. Its database and NATS are still proved.
    #[test]
    fn a_copy_of_a_recorded_seed_from_before_the_hub_routes_is_proved() {
        let mut sh = recorded();
        sh.former_routes = true;
        let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert_eq!(out["changed"], json!([]));
        assert!(sh.built.is_empty());
        assert!(
            ran(&sh, "gateway: curl ") && sh.ran.iter().any(|r| r.ends_with("/gateway/status"))
        );

        let mut down = recorded();
        down.former_routes = true;
        down.nats_down = true;
        let err = converge(&mut down, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(err.message().contains("nats_connected false"), "{err}");
    }

    #[test]
    fn hub_retries_exhaust_60_seconds_before_failing() {
        let mut sh = recorded();
        sh.nats_down = true;
        let err = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert_eq!(
            err.message(),
            "instance.nested_fleet_unhealthy: gateway: database_ok true, nats_connected false"
        );
        assert_eq!(sh.clock, Duration::from_secs(60));
        assert_eq!(sh.pauses, 16);
        assert_eq!(
            sh.ran.iter().filter(|r| r.ends_with("/hub/status")).count(),
            17
        );
    }

    #[test]
    fn node_retries_exhaust_175_seconds_before_failing() {
        let mut sh = recorded();
        sh.health.insert("app-dev".into(), vec!["drifted"]);
        let err = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert_eq!(
            err.message(),
            r#"instance.nested_fleet_unhealthy: nodes: app-dev: health "drifted""#
        );
        assert_eq!(sh.clock, Duration::from_secs(175));
        assert_eq!(sh.pauses, 56);
        assert!(
            !sh.ran
                .iter()
                .skip_while(|r| !r.ends_with("/nodes/app-dev"))
                .any(|r| r.ends_with(RUNNING_AGENT))
        );
        assert_eq!(
            sh.ran
                .iter()
                .filter(|r| r.ends_with("/nodes/app-dev"))
                .count(),
            57
        );
    }

    #[test]
    fn a_new_commit_is_built_published_converged_and_proved_before_the_record() {
        let mut sh = stale();
        let out = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert!(ran(&sh, "gateway: sha256sum ") && ran(&sh, "gateway: readlink "));
        assert_eq!(out["changed"], json!(["runtime", "agents"]));
        assert_eq!(out["converged"], true);
        assert_eq!(out["started"], json!(["app-prod"]));
        let timings = out["timings"].as_object().unwrap();
        for name in [
            "start_ms",
            "runtime_ms",
            "hub_ready_ms",
            "agents_ms",
            "agent_settle_retries",
            "agent_settle_sleep_ms",
            "join_ms",
            "converge_ms",
            "proof_ms",
            "proof_rounds",
            "proof_sleep_ms",
            "record_ms",
        ] {
            assert!(timings[name].is_u64(), "{name}");
        }
        assert_eq!(timings.len(), 12);
        // Its two pauses were the proof's.
        assert_eq!(timings["proof_rounds"], 3);
        assert_eq!(timings["proof_ms"], timings["proof_sleep_ms"]);
        assert_eq!(sh.built, ["orbit-gateway,orbit-agent"]);
        assert_eq!(
            out["runtime"]["gateway"],
            json!({"from": "build", "commit": C2})
        );
        assert!(at(&sh, "su - agent -c cd /srv/workspace && nice") < at(&sh, RUNTIME_REFRESH));
        // The publish is pending until the proof; tooling is pushed before the refresh runs; the record then names
        // what the Hub's guest runs.
        assert!(at(&sh, &format!("sh -c {PERSIST} sh {PENDING}")) < at(&sh, RUNTIME_REFRESH));
        assert!(at(&sh, &format!("push_tool {RUNTIME_REFRESH}")) < at(&sh, RUNTIME_REFRESH));
        assert_eq!(sh.pushed_tools.len(), 1);
        assert_eq!(sh.pushed_tools[0].0, RUNTIME_REFRESH);
        assert_eq!(
            sh.pushed_tools[0].1,
            runtime::RUNTIME_REFRESH_SCRIPT.as_bytes()
        );
        // Every stale node switches in one step, before the join, which then finds every agent in place.
        assert!(at(&sh, RUNTIME_REFRESH) < at(&sh, &builds_run("agents")));
        assert!(at(&sh, &builds_run("agents")) < at(&sh, &format!("{FLEET_TOOL} join")));
        assert!(!ran(&sh, &format!("{FLEET_TOOL} agents")));
        assert!(
            at(&sh, &format!("{FLEET_TOOL} join")) < at(&sh, &format!("{FLEET_TOOL} converge"))
        );
        assert_eq!(
            sh.pauses, 2,
            "app-dev reported drifted twice after the converge; the switch waited for nothing"
        );
        assert_eq!(sh.marker, format!("{PUBLISHED}:{BUILT_AG}\n"));
        let record = proved(&sh);
        assert_eq!(record.commit, C2);
        assert_eq!(
            (record.runtime_id.as_str(), record.hub_sha256.as_str()),
            (PUBLISHED, BUILT_GW)
        );
        assert!(sh.pending.is_empty(), "the proof completes the publish");
    }

    #[test]
    fn a_node_that_stays_drifted_fails_the_phase_and_records_nothing() {
        let mut sh = stale();
        sh.health.insert("app-dev".into(), vec!["drifted"]);
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(
            err.message().contains("app-dev: health \"drifted\""),
            "{err}"
        );
        assert_eq!(sh.marker, format!("{LIVE}:{OLD}\n"));
        assert!(sh.provenance.is_empty());
        assert!(
            !sh.pending.is_empty(),
            "a retry finds the unfinished publish"
        );
    }

    #[test]
    fn a_runtime_that_does_not_name_the_commit_after_the_publish_fails() {
        let mut sh = stale();
        sh.head = C3.into();
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(
            err.message().contains(&format!("build of {C3}, not {C2}")),
            "{err}"
        );
        assert!(!sh.ran.iter().any(|r| r.ends_with("converge")));
    }

    /// A Hub whose NATS stays down after the switch fails the phase before any join, agent or converge.
    #[test]
    fn a_hub_without_nats_fails_before_the_fleet_tooling() {
        let mut sh = stale();
        sh.nats_down = true;
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(err.message().contains("nats_connected false"), "{err}");
        assert!(!sh.ran.iter().any(|r| r.starts_with(FLEET_TOOL)));
        assert!(!ran(&sh, &builds_run("agents")));
        assert_eq!(sh.marker, format!("{LIVE}:{OLD}\n"));
    }

    /// A build that uses the whole phase leaves no time to publish: the phase fails inside its bound.
    #[test]
    fn a_build_that_uses_the_phase_budget_fails_before_the_publish() {
        let mut sh = stale();
        sh.build_takes = Duration::from_secs(PHASE_SECONDS);
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("used its"), "{err}");
        assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
    }

    /// A fleet whose runtime names the commit, holds the workspace's build and runs it, and whose marker matches, is
    /// proved with no build, switch or converge.
    #[test]
    fn a_converged_fleet_is_proved_without_another_build_or_converge() {
        let mut sh = Fleet {
            runtime_commit: C2.into(),
            runtime_id: LIVE.into(),
            hub_agent: NEW.into(),
            node_agents: agents(NEW, NEW),
            health: healthy(),
            marker: format!("{LIVE}:{NEW}\n"),
            head: C2.into(),
            ..Fleet::default()
        }
        .settled();
        let out = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert_eq!(out["converged"], false);
        assert_eq!(out["runtime"]["kept"], "version");
        assert_eq!(sh.pauses, 0, "a warm fleet is read once, with no wait");
        assert!(
            !sh.ran
                .iter()
                .any(|r| r.starts_with("su ") || r.starts_with(FLEET_TOOL))
        );
    }

    /// A publish cut off after `current` and VERSION moved (the units still run the old Hub, the agent folder did not
    /// move) is never taken as the commit's runtime: the retry publishes the pending binaries again, with no build or
    /// download, and the record names what then runs. A publish whose units never pick it up fails without a record.
    #[test]
    fn an_unfinished_publish_is_repaired_on_retry_and_never_recorded_before() {
        let mut sh = stale();
        sh.provenance = serde_json::to_string(&record(C1)).unwrap();
        sh.refresh_breaks = 1;
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("cut off"), "{err}");
        assert_eq!(sh.runtime_commit, C2, "VERSION already names the commit");
        assert_eq!(sh.running_hub.as_deref(), Some(G0));
        assert_eq!(proved(&sh).commit, C1, "nothing was recorded for C2");
        assert_eq!(sh.built.len(), 1);

        let out = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert_eq!(sh.built.len(), 1, "the retry built nothing");
        assert!(out["runtime"]["kept"].is_null());
        assert!(
            out["runtime"]["notes"]
                .to_string()
                .contains("unfinished publish")
        );
        assert_eq!(sh.running_hub, None);
        let record = proved(&sh);
        assert_eq!(
            (
                record.commit.as_str(),
                record.hub_sha256.as_str(),
                record.agent_sha256.as_str()
            ),
            (C2, BUILT_GW, BUILT_AG)
        );

        let mut stuck = stale();
        stuck.units_stuck = true;
        let err = converge(&mut stuck, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(
            err.message()
                .contains("does not hold and run the published binaries"),
            "{err}"
        );
        assert!(stuck.provenance.is_empty());
        assert!(!ran(&stuck, &format!("{FLEET_TOOL} converge")));
        // Its retry does not keep the VERSION either: the Hub still runs the old binary, so it publishes again.
        let err = converge(&mut stuck, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("does not hold and run"), "{err}");
        assert_eq!(
            stuck.ran.iter().filter(|r| *r == RUNTIME_REFRESH).count(),
            2
        );
    }

    /// A docs-only merge: main's planner finds neither binary changed since the recorded main commit, so the runtime and
    /// its build identity stay, with no build, download, publish, restart, join or converge.
    #[test]
    fn a_docs_only_commit_keeps_the_runtime_and_its_build_identity() {
        let mut sh = recorded();
        sh.plans.insert(C1.into(), vec![]);
        let mut builds = Builds::default();
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap();
        assert!(!ran(&sh, "sha256sum -- /srv/workspace/target/release"));
        assert!(!ran(&sh, "gateway: sha256sum ") && !ran(&sh, "gateway: readlink "));
        assert_eq!(
            sh.ran
                .iter()
                .filter(|cmd| cmd.ends_with(runtime::IDENTITY))
                .count(),
            2
        );
        assert_eq!(
            sh.ran
                .iter()
                .filter(|cmd| cmd.contains(READ_RECORDS))
                .count(),
            1
        );
        assert_eq!(out["runtime"]["kept"], "unchanged");
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["converged"], false);
        assert_eq!(builds.reads, 0, "no published build was looked up");
        assert_eq!(sh.planned, [C1]);
        assert!(sh.built.is_empty() && sh.pushed.is_empty());
        assert!(
            !sh.ran
                .iter()
                .any(|r| r == RUNTIME_REFRESH || r.starts_with(FLEET_TOOL))
        );
        let record = proved(&sh);
        assert_eq!(record.commit, C2);
        assert_eq!(
            (record.runtime_id.as_str(), record.agent_sha256.as_str()),
            (LIVE, NEW)
        );
        assert!(matches!(record.hub, runtime::Built::Published { ref commit, .. } if commit == C1));
        assert_eq!(sh.marker, format!("{LIVE}:{NEW}\n"));
    }

    /// A release that is not part of the runtime, such as `orbit-dns`, changes neither binary: the runtime stays, as
    /// `tools/main_deploy_ready.py` reads the same plan, and nothing builds.
    #[test]
    fn a_release_outside_the_runtime_keeps_it() {
        let mut sh = recorded();
        sh.plans.insert(C1.into(), vec!["orbit-dns"]);
        let mut builds = Builds::default();
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap();
        assert_eq!(out["runtime"]["kept"], "unchanged");
        assert!(sh.built.is_empty() && sh.pushed.is_empty());
        assert_eq!(builds.reads, 0);
    }

    /// The normal fresh copy: a task or feature copy of a seed whose runtime was kept for the seed's commit. Its branch
    /// is not main and nothing is trusted, yet the record names the commit and the identity it runs: no planner, build,
    /// download, publish, agent switch or converge.
    #[test]
    fn a_fresh_task_copy_at_the_seed_commit_keeps_the_recorded_runtime() {
        let mut sh = recorded();
        // The seed's runtime was built for C3 and kept for C1 by a docs-only deploy.
        sh.runtime_commit = C3.into();
        let mut builds = Builds::default();
        let origin = Origin {
            tools: Tools::default(),
            on_main: Box::new(|_| Ok(false)),
            releases: Some(&mut builds),
        };
        let out = converge(&mut sh, &fleet(), C1, &records(), origin).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert!(!ran(&sh, "gateway: sha256sum ") && !ran(&sh, "gateway: readlink "));
        assert!(!ran(&sh, "sha256sum -- /srv/workspace/target/release"));
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["converged"], false);
        assert_eq!(builds.reads, 0);
        assert!(sh.planned.is_empty() && sh.built.is_empty());
        assert!(
            !sh.ran
                .iter()
                .any(|r| r == RUNTIME_REFRESH || r.starts_with(FLEET_TOOL))
        );

        // A record of another identity proves nothing: a runtime moved after the record, or a Hub that runs an
        // older binary than `current`. The copy then builds.
        for change in [
            (|f: &mut Fleet| f.runtime_id = "999999999999".into()) as fn(&mut Fleet),
            |f| f.running_hub = Some(OLD.into()),
        ] {
            let mut moved = recorded();
            moved.runtime_commit = C3.into();
            change(&mut moved);
            let err = converge(&mut moved, &fleet(), C1, &records(), Origin::local()).unwrap_err();
            assert_eq!(moved.built, ["orbit-gateway,orbit-agent"]);
            assert!(
                err.message().contains("not c1c1"),
                "the fake publishes its head, C2: {err}"
            );
        }
    }

    /// A new task copy at `main`'s tip C2, whose binaries CI has not published, made of the seed of C1: the fleet stays
    /// the seed's, waits for its units and passes the same health checks, and the record still names the seed's commit.
    #[test]
    fn a_new_task_copy_ahead_of_its_seed_keeps_the_fleet_the_seed_proved() {
        let mut sh = recorded();
        assert_eq!(sh.head, C2);
        // The seed's runtime was built for C3 and kept for C1 by a docs-only deploy.
        sh.runtime_commit = C3.into();
        let guests: Vec<_> = std::iter::once(fleet().hub).chain(fleet().nodes).collect();
        sh.stopped = guests.clone();
        sh.boot_reads = 3;
        let before = sh.provenance.clone();
        let out = prove_seed(&mut sh, &fleet(), C1, &records()).unwrap();
        assert_eq!(out["commit"], C1);
        assert_eq!(out["started"], json!(guests));
        assert_eq!(out["runtime"]["kept"], "record");
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["converged"], false);
        assert_eq!(sh.pauses, 9, "three retries for each of the three guests");
        assert_eq!(sh.provenance.trim(), before);
        assert!(sh.planned.is_empty() && sh.built.is_empty() && sh.pushed.is_empty());
        assert!(
            !sh.ran
                .iter()
                .any(|r| r == RUNTIME_REFRESH || r.starts_with(FLEET_TOOL))
        );

        let mut down = recorded();
        down.nats_down = true;
        let err = prove_seed(&mut down, &fleet(), C1, &records()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(!err.message().contains("provenance"), "{err}");
    }

    /// Whatever else would let [`converge`] keep, repair or publish a runtime, a new task copy without its seed's exact
    /// proof fails before anything in the fleet changes.
    #[test]
    fn a_new_task_copy_without_its_seeds_exact_proof_fails_before_any_change() {
        type Change = fn(&mut Fleet);
        let cases: [(&str, Change); 8] = [
            ("no readable provenance record", |f| f.provenance.clear()),
            // VERSION names the seed's commit and the runtime holds the workspace's build: `converge` would keep it.
            ("no readable provenance record", |f| {
                f.provenance.clear();
                f.target = Some((f.current_hub(), f.hub_agent.clone()));
            }),
            ("record is corrupt", |f| *f = corrupt()),
            ("names another commit", |f| {
                f.provenance = serde_json::to_string(&record(C2)).unwrap();
            }),
            // `converge` would publish these binaries again.
            ("names another commit", |f| {
                f.provenance = serde_json::to_string(&record(C3)).unwrap();
                f.target = Some((BUILT_GW.into(), BUILT_AG.into()));
                f.pending = serde_json::to_string(&runtime::Pending {
                    commit: C1.into(),
                    hub_sha256: BUILT_GW.into(),
                    agent_sha256: BUILT_AG.into(),
                    hub: runtime::Built::Build { commit: C1.into() },
                    agent: runtime::Built::Build { commit: C1.into() },
                    bus: None,
                    proved: None,
                })
                .unwrap();
            }),
            ("names another runtime or agent", |f| {
                f.runtime_id = "999999999999".into();
            }),
            ("names another runtime or agent", |f| {
                f.hub_agent = OLD.into();
            }),
            ("does not run its runtime's binaries", |f| {
                f.running_hub = Some(OLD.into());
            }),
        ];
        for (why, change) in cases {
            let mut sh = recorded();
            change(&mut sh);
            let (provenance, pending) = (sh.provenance.clone(), sh.pending.clone());
            let err = prove_seed(&mut sh, &fleet(), C1, &records()).unwrap_err();
            assert_eq!(err.code(), UNHEALTHY, "{why}");
            assert!(err.message().contains(why), "{why}: {err}");
            assert!(err.message().contains(C1), "{why}: {err}");
            assert_eq!((sh.provenance, sh.pending), (provenance, pending), "{why}");
            assert!(
                sh.planned.is_empty() && sh.built.is_empty() && sh.pushed.is_empty(),
                "{why}"
            );
            assert!(sh.pushed_tools.is_empty(), "{why}");
            assert!(
                !sh.ran.iter().any(|r| r.starts_with("su ")
                    || r.starts_with("bash ")
                    || r.starts_with(RUNTIME_REFRESH)
                    || r.starts_with(FLEET_TOOL)),
                "{why}: {:#?}",
                sh.ran
            );
        }
    }

    /// The normal fresh copy from a docs-only seed: its inner guests were stopped for the seed, so the phase starts
    /// them, and Incus reports them Running a few reads before systemd runs the Hub, NATS and the agents. The phase
    /// waits for the units, not a fixed time, and the copy keeps the recorded runtime with no download, build, publish,
    /// agent switch or converge.
    #[test]
    fn a_fresh_docs_seed_copy_waits_for_its_units_and_keeps_its_runtime() {
        let mut sh = recorded();
        // The seed's runtime was built for C3 and kept for C1 by a docs-only deploy.
        sh.runtime_commit = C3.into();
        sh.stopped = vec!["gateway".into(), "app-dev".into(), "app-prod".into()];
        sh.boot_reads = 3;
        let mut builds = Builds::default();
        let origin = Origin {
            tools: Tools::default(),
            on_main: Box::new(|_| Ok(false)),
            releases: Some(&mut builds),
        };
        let out = converge(&mut sh, &fleet(), C1, &records(), origin).unwrap();
        assert_eq!(out["started"], json!(["gateway", "app-dev", "app-prod"]));
        assert_eq!(out["runtime"]["kept"], "record");
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["converged"], false);
        assert_eq!(builds.reads, 0);
        assert!(sh.built.is_empty() && sh.pushed.is_empty() && sh.pending.is_empty());
        assert!(
            !sh.ran
                .iter()
                .any(|r| r == RUNTIME_REFRESH || r.starts_with(FLEET_TOOL))
        );
        assert_eq!(
            sh.pauses, 9,
            "three retries for each of the three guests, no fixed wait"
        );
        assert_eq!(proved(&sh).commit, C1);
    }

    fn asked_bus(sh: &Fleet) -> bool {
        sh.ran.iter().any(|r| r.ends_with("/api/v1/realtime"))
    }

    /// A fleet whose Hub can run beside a message bus, at a checkout that has it. With `bus` it runs one.
    fn bus_fleet(bus: bool) -> Fleet {
        let files = runtime::BusFiles {
            binary: PUB_BUS.into(),
            unit: UNIT.into(),
        };
        let mut sh = Fleet {
            bus_hub: true,
            bus_unit: Some(UNIT),
            ..recorded().settled()
        };
        if bus {
            sh.provenance = serde_json::to_string(&runtime::Record {
                bus: Some(runtime::BusRecord {
                    files: files.clone(),
                    built: runtime::Built::Published {
                        commit: C1.into(),
                        sha256: "d".repeat(64),
                    },
                }),
                ..record(C1)
            })
            .unwrap();
            sh.target_bus = Some(files.binary.clone());
            sh.target_bus_unit = Some(files.unit.clone());
            sh.bus = Some(files);
        }
        sh
    }

    /// The record names the commit, and the planner finds nothing changed: neither keeps a runtime from before the message
    /// bus. Its Hub and agent stay as they are, and only the bus is downloaded.
    #[test]
    fn a_runtime_from_before_the_bus_gets_it_at_its_next_refresh() {
        for (commit, chain) in [(C1, vec![C1]), (C2, vec![C2, C1])] {
            let mut sh = bus_fleet(false);
            sh.head = commit.into();
            sh.chain = chain.into_iter().map(String::from).collect();
            sh.plans = [(C1.into(), vec![])].into();
            let mut builds = Builds {
                pairs: vec![(Binary::Bus, C1.into())],
                ..Builds::default()
            };
            let origin = trusting(&[C1, C2], &mut builds);
            let out = converge(&mut sh, &fleet(), commit, &records(), origin).unwrap();
            assert_eq!(out["changed"], json!(["runtime"]), "{commit}");
            assert_eq!(out["runtime"]["bus"]["from"], "published");
            assert_eq!(builds.fetched, [Binary::Bus.asset(C1)]);
            assert!(sh.built.is_empty());
            let now = proved(&sh);
            assert_eq!(
                (now.hub_sha256.as_str(), now.agent_sha256.as_str()),
                (G0, NEW)
            );
            assert_eq!((&now.hub, &now.agent), (&record(C1).hub, &record(C1).agent));
            let bus = now.bus.expect("the record names the bus");
            assert_eq!(
                (bus.files.binary.as_str(), bus.files.unit.as_str()),
                (PUB_BUS, UNIT)
            );
            // The next deploy of the commit has nothing left to do.
            sh.ran.clear();
            let out = converge(&mut sh, &fleet(), commit, &records(), Origin::local()).unwrap();
            assert_eq!(
                (&out["runtime"]["kept"], &out["changed"]),
                (&json!("record"), &json!([]))
            );
        }
    }

    /// Seeds from before the message bus still give task copies, which stay on NATS as their seed was proved.
    #[test]
    fn a_task_copy_of_a_seed_from_before_the_bus_stays_on_nats() {
        let mut sh = bus_fleet(false);
        let out = prove_seed(&mut sh, &fleet(), C1, &records()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert!(!asked_bus(&sh) && !sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
        assert_eq!(proved(&sh).bus, None);
        sh.nats_down = true;
        let err = prove_seed(&mut sh, &fleet(), C1, &records()).unwrap_err();
        assert!(err.to_string().contains("nats_connected false"), "{err}");

        // A copy of a seed with the bus is proved on it.
        let mut sh = bus_fleet(true);
        sh.nats_down = true;
        prove_seed(&mut sh, &fleet(), C1, &records()).unwrap();
        assert!(proved(&sh).bus.is_some());
        sh.running_bus = Some(OLD.into());
        prove_seed(&mut sh, &fleet(), C1, &records()).unwrap_err();
    }

    /// With the message bus in the runtime only that bus counts: a Hub that says nothing of NATS is ready on it, and one that
    /// is on NATS and not on the bus is not.
    #[test]
    fn a_hub_is_ready_on_its_bus_without_nats_and_never_without_its_bus() {
        let mut sh = bus_fleet(true);
        sh.bus_only = true;
        let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert!(asked_bus(&sh));

        let mut sh = bus_fleet(true);
        sh.bus_down = true;
        let err = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(err.to_string().contains("no usable message bus"), "{err}");
        assert!(!err.to_string().contains("synthetic root"));
        assert!(!sh.ran.iter().any(|r| r.starts_with(FLEET_TOOL)));

        for unusable in [
            json!(null),
            json!({}),
            json!({"endpoints": [], "root": "r"}),
            json!({"endpoints": ["quic://10.232.2.11:4470"], "root": ""}),
            json!({"endpoints": ["quic://10.232.2.11:4470"]}),
        ] {
            assert!(!usable_bus(&unusable), "{unusable}");
        }
    }

    /// A commit on main takes all three binaries from CI, and fails when the bus is not there. A branch builds it.
    #[test]
    fn the_bus_comes_from_main_or_from_the_local_build() {
        let pairs = |all: &[Binary]| Builds {
            pairs: all.iter().map(|b| (*b, C2.into())).collect(),
            ..Builds::default()
        };
        let changed = || {
            let mut sh = bus_fleet(true);
            sh.plans = [(C1.into(), vec!["orbit-hub", "orbit-agent", "orbit-bus"])].into();
            sh
        };
        let mut sh = changed();
        let mut builds = pairs(&Binary::ALL);
        converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap();
        assert_eq!(builds.fetched, Binary::ALL.map(|b| b.asset(C2)));
        assert_eq!(proved(&sh).bus.unwrap().files.binary, PUB_BUS);
        assert!(sh.built.is_empty());

        let without = [Binary::Hub, Binary::Agent];
        let mut sh = changed();
        let mut builds = pairs(&without);
        let err = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap_err();
        assert!(err.to_string().contains("orbit-bus: "), "{err}");
        assert!(sh.built.is_empty() && builds.fetched.is_empty());
        assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));

        let mut sh = changed();
        let mut builds = pairs(&without);
        converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1], &mut builds),
        )
        .unwrap();
        assert_eq!(sh.built, ["orbit-hub,orbit-agent,orbit-bus"]);
        assert_eq!(proved(&sh).bus.unwrap().files.binary, BUILT_BUS);

        // A build that does not verify is never installed.
        let mut sh = changed();
        sh.bad_staged = vec![Binary::Bus];
        let mut builds = pairs(&Binary::ALL);
        converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap_err();
        assert!(sh.installed.is_empty());
    }

    /// A pending publish that an agent from before the message bus wrote cannot run again for a checkout that has it: the
    /// script refuses that Hub without its bus.
    #[test]
    fn a_pending_publish_without_the_bus_of_its_commit_is_not_repeated() {
        let mut sh = bus_fleet(false);
        sh.head = C2.into();
        sh.target = Some((BUILT_GW.into(), BUILT_AG.into()));
        let build = runtime::Built::Build { commit: C2.into() };
        sh.pending = serde_json::to_string(&runtime::Pending {
            commit: C2.into(),
            hub_sha256: BUILT_GW.into(),
            agent_sha256: BUILT_AG.into(),
            hub: build.clone(),
            agent: build,
            bus: None,
            proved: None,
        })
        .unwrap();
        converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert_eq!(sh.built, ["orbit-hub,orbit-agent,orbit-bus"]);
        assert!(proved(&sh).bus.is_some());
    }

    /// A unit read mid-restart is active and runs nothing yet (its main process is still `systemd-executor`): the
    /// phase waits for the unit's own binary, and takes the moment neither for an unfinished publish nor a stale agent.
    #[test]
    fn units_read_mid_restart_are_waited_on_and_keep_the_runtime_and_agents() {
        let mut sh = recorded();
        sh.restarting = [(fleet().hub, 2), ("app-dev".into(), 1)].into();
        let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["converged"], false);
        assert_eq!(sh.pauses, 3, "one retry for each read mid-restart");
        assert!(sh.built.is_empty() && sh.pending.is_empty());
        assert!(
            !sh.ran
                .iter()
                .any(|r| r == RUNTIME_REFRESH || r.starts_with(FLEET_TOOL))
        );
    }

    /// A fleet about to run out of disk fails before the runtime step and names what is full.
    #[test]
    fn a_fleet_short_of_disk_fails_before_the_runtime_step_and_names_what_is_full() {
        type Change = fn(&mut Fleet);
        let cases: [(Change, &str); 3] = [
            (
                |f| f.pool_free = Some(MIN_FREE - 1),
                "storage: the inner volume /srv/inner-pool has 1023 MiB free, less than the 1024 MiB the fleet needs",
            ),
            (
                |f| f.hub_free = Some(300 << 20),
                "'s root has 300 MiB free, less than the 1024 MiB the fleet needs",
            ),
            (
                |f| f.pool_unreadable = true,
                "storage: cannot read the free space of the inner volume /srv/inner-pool: df exited with 1",
            ),
        ];
        for (change, message) in cases {
            let mut sh = stale();
            change(&mut sh);
            let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
            assert_eq!(err.code(), UNHEALTHY);
            assert!(err.message().contains(message), "{err}");
            assert!(!ran(&sh, runtime::IDENTITY) && sh.built.is_empty());
            assert!(sh.pending.is_empty() && sh.provenance.is_empty());
        }
        // Exactly the floor is room enough.
        let mut sh = recorded();
        (sh.pool_free, sh.hub_free) = (Some(MIN_FREE), Some(MIN_FREE));
        converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
    }

    /// A converge that leaves the Hub's guest without room is not proved: no record, and the retry finds the publish.
    #[test]
    fn a_converge_that_fills_the_disk_is_not_proved_or_recorded() {
        let mut sh = stale();
        sh.hub_free = Some(2 * MIN_FREE);
        sh.converge_uses = MIN_FREE + 1;
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        let full = format!("storage: {}'s root has 1023 MiB free", fleet().hub);
        assert!(err.message().contains(&full), "{err}");
        assert!(ran(&sh, &format!("{FLEET_TOOL} converge")));
        assert_eq!(sh.marker, format!("{LIVE}:{OLD}\n"));
        assert!(sh.provenance.is_empty() && !sh.pending.is_empty());
    }

    /// A Hub whose units fail to start is not waited on: the guest is booted and the units failed, so the record is
    /// not taken, the publish runs, and the phase fails on the identity with no record, within its bounds.
    #[test]
    fn a_hub_whose_units_cannot_start_fails_without_waiting_or_a_record() {
        let mut sh = recorded();
        sh.runtime_commit = C3.into();
        sh.stopped = vec!["gateway".into()];
        sh.units_failed = true;
        sh.head = C1.into();
        let before = sh.provenance.clone();
        let err = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert!(
            err.message()
                .contains("does not hold and run the published binaries"),
            "{err}"
        );
        assert_eq!(sh.pauses, 0, "failed units end the wait at once");
        assert_eq!(sh.provenance, before, "no record");
        assert!(
            !sh.pending.is_empty(),
            "a retry publishes the same binaries again"
        );
    }

    /// A publish that completed, then a later check failed (a node stayed drifted): the retry finds the guest holding
    /// and running exactly the pending binaries, keeps them under the sources the publish used (not `version`), joins
    /// again, converges and records them, with no second build or publish.
    #[test]
    fn a_retry_after_a_completed_publish_keeps_its_pending_sources() {
        let mut sh = stale();
        sh.health.insert("app-dev".into(), vec!["drifted"]);
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("drifted"), "{err}");
        assert!(sh.provenance.is_empty() && !sh.pending.is_empty());

        sh.health.insert("app-dev".into(), vec!["healthy"]);
        let joins = sh
            .ran
            .iter()
            .filter(|r| r.ends_with(" join --defer-prune"))
            .count();
        let retry = sh.ran.len();
        let out = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert!(
            sh.ran[retry..]
                .iter()
                .any(|cmd| cmd.starts_with("sha256sum --"))
        );
        assert_eq!(out["runtime"]["kept"], "pending");
        assert_eq!(
            out["runtime"]["gateway"],
            json!({"from": "build", "commit": C2})
        );
        assert_eq!(
            out["runtime"]["agent"],
            json!({"from": "build", "commit": C2})
        );
        assert_eq!(sh.built.len(), 1, "no second build");
        assert_eq!(
            sh.ran.iter().filter(|r| *r == RUNTIME_REFRESH).count(),
            1,
            "no second publish"
        );
        assert_eq!(
            sh.ran
                .iter()
                .filter(|r| r.ends_with(" join --defer-prune"))
                .count(),
            joins + 1
        );
        assert_eq!(
            out["converged"], true,
            "the earlier attempt recorded no converge"
        );
        let record = proved(&sh);
        assert_eq!(record.hub, runtime::Built::Build { commit: C2.into() });
        assert!(sh.pending.is_empty());
    }

    /// The planner is the base's own: `plan.py` and the listed modules come from the base's Git objects (raw blobs),
    /// and Python runs isolated with only that private folder on its path. HEAD supplies only layout data,
    /// and no other sibling is copied.
    #[test]
    fn the_planner_command_reads_only_the_bases_listed_modules_and_runs_isolated() {
        let command = runtime::planner_command(C1);
        for part in [
            format!("git show {C1}:tools/ci-plan/plan.py > \"$d/plan.py\""),
            "for f in surfaces.py publishing.py publishing.json; do".to_owned(),
            format!("git cat-file -e {C1}:tools/ci-plan/$f"),
            format!("git show {C1}:tools/ci-plan/$f > \"$d/$f\""),
            "python3 -I -B -c".to_owned(),
            "sys.path.insert(0, p)".to_owned(),
            format!("\"$d\" {C1};"),
            "rm -rf \"$d\"".to_owned(),
        ] {
            assert!(command.contains(&part), "{part} in {command}");
        }
        for part in [
            "git archive",
            "ls-tree",
            "git checkout",
            "PYTHONPATH",
            "cd ",
            "*.py",
        ] {
            assert!(!command.contains(part), "{part} in {command}");
        }
    }

    /// A real run of the planner command in a scratch repository: `python3 -I` puts neither the script's folder nor
    /// `PYTHONPATH` on the path, so the base's own listed modules are imported only through the private folder. A
    /// hostile `surfaces.py` in the working directory, an uncommitted edit to `tools/ci-plan` and `PYTHONPATH` change
    /// nothing; an older planner without siblings still runs; a planner importing an unlisted sibling fails.
    #[test]
    fn a_real_planner_run_imports_only_its_commits_listed_modules() {
        use std::process::Command;
        if Command::new("python3").arg("-V").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let run = |program: &str, args: &[&str]| {
            let out = Command::new(program)
                .args(args)
                .current_dir(repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .env("PYTHONPATH", repo)
                .output()
                .unwrap();
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let write = |path: &str, text: &str| {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let commit = |message: &str| {
            assert!(run("git", &["add", "-A", "tools"]).0);
            assert!(run("git", &["commit", "-qm", message]).0);
            run("git", &["rev-parse", "HEAD"]).1.trim().to_owned()
        };
        assert!(run("git", &["init", "-q"]).0);
        write(
            "tools/ci-plan/plan.py",
            "import json, publishing, surfaces\nprint('releases=' + json.dumps(surfaces.RELEASES if publishing.ON else []))\n",
        );
        write("tools/ci-plan/surfaces.py", "RELEASES = ['orbit-agent']\n");
        write("tools/ci-plan/publishing.py", "ON = True\n");
        write("tools/ci-plan/publishing.json", "{}\n");
        let current = commit("a planner with its listed siblings");
        assert!(
            run(
                "git",
                &[
                    "rm",
                    "-q",
                    "tools/ci-plan/surfaces.py",
                    "tools/ci-plan/publishing.py"
                ]
            )
            .0
        );
        write("tools/ci-plan/plan.py", "print('releases=[]')\n");
        let older = commit("an older planner without siblings");
        write(
            "tools/ci-plan/plan.py",
            "import extra\nprint('releases=[]')\n",
        );
        write("tools/ci-plan/extra.py", "\n");
        let unlisted = commit("a planner importing an unlisted sibling");
        // The checked-out tree and the environment try to answer instead.
        write("surfaces.py", "RELEASES = ['orbit-gateway']\n");
        write("publishing.py", "ON = False\n");
        write("extra.py", "\n");
        write(
            "tools/ci-plan/surfaces.py",
            "RELEASES = ['orbit-gateway']\n",
        );

        let (ok, out, err) = run("bash", &["-c", &runtime::planner_command(&current)]);
        assert!(ok, "{err}");
        assert_eq!(out.trim(), r#"releases=["orbit-agent"]"#);
        let (ok, out, err) = run("bash", &["-c", &runtime::planner_command(&older)]);
        assert!(ok, "{err}");
        assert_eq!(out.trim(), "releases=[]");
        let (ok, _, err) = run("bash", &["-c", &runtime::planner_command(&unlisted)]);
        assert!(!ok && err.contains("No module named 'extra'"), "{err}");
    }

    /// Opt-in (`ORBIT_TEST_REAL_PLANNER=1`, run from a clean checkout): the exact planner command against this
    /// repository's own commits. `ORBIT_TEST_PLANNER_BASES` lists `<commit>=<releases JSON>` pairs (default: HEAD with
    /// no releases); each base's own planner must run from its objects and name exactly those releases.
    #[test]
    fn the_real_planner_runs_each_bases_own_modules() {
        if std::env::var_os("ORBIT_TEST_REAL_PLANNER").is_none() {
            return;
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let cases = std::env::var("ORBIT_TEST_PLANNER_BASES")
            .unwrap_or_else(|_| format!("{}=[]", git(&["rev-parse", "HEAD"])));
        for case in cases.split_whitespace() {
            let (base, expected) = case.split_once('=').unwrap();
            let base = git(&["rev-parse", "--verify", &format!("{base}^{{commit}}")]);
            let out = std::process::Command::new("bash")
                .args(["-c", &runtime::planner_command(&base)])
                .current_dir(&root)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{base}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let releases = stdout
                .lines()
                .find_map(|l| l.strip_prefix("releases="))
                .unwrap_or_else(|| panic!("{base}: no releases in {stdout}"));
            let got: Vec<String> = serde_json::from_str(releases).unwrap();
            let want: Vec<String> = serde_json::from_str(expected).unwrap();
            assert_eq!(got, want, "{base}");
        }
    }

    /// A feature branch's commit: main's planner (from the recorded main commit, never the branch's own) finds nothing
    /// changed, so the runtime stays. With an untrusted recorded commit nothing is planned and both binaries build.
    #[test]
    fn a_feature_branch_reuses_unchanged_binaries_only_through_mains_planner() {
        let mut sh = recorded();
        sh.plans.insert(C1.into(), vec![]);
        let mut builds = Builds::default();
        // C2 is the feature commit: only C1 is on main.
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1], &mut builds),
        )
        .unwrap();
        assert_eq!(out["runtime"]["kept"], "unchanged");
        assert_eq!(sh.planned, [C1]);
        assert!(sh.built.is_empty());

        let mut untrusted = recorded();
        untrusted.plans.insert(C1.into(), vec![]);
        let mut builds = Builds {
            pairs: vec![(Binary::Hub, C1.into()), (Binary::Agent, C1.into())],
            ..Builds::default()
        };
        let out = converge(
            &mut untrusted,
            &fleet(),
            C2,
            &records(),
            trusting(&[], &mut builds),
        )
        .unwrap();
        assert!(
            untrusted.planned.is_empty(),
            "no planner of an untrusted commit runs"
        );
        assert!(
            builds.fetched.is_empty(),
            "no pair at an untrusted commit is used"
        );
        assert_eq!(untrusted.built, ["orbit-gateway,orbit-agent"]);
        assert!(out["runtime"]["notes"].to_string().contains("not on main"));
    }

    /// A planner layout the checkout does not share proves nothing unchanged: neither the record nor an ancestor's pair
    /// serves the commit. On `main` the commit's own pairs still do; a binary without one fails the phase unbuilt.
    #[test]
    fn incompatible_layout_rejects_both_the_record_and_ancestor_but_keeps_current_pairs() {
        for target in [
            "PLANNER_LAYOUT_VERSION = 1",
            "PLANNER_LAYOUT_VERSION = None",
            "",
        ] {
            let incompatible = || {
                let mut sh = recorded();
                sh.target = Some((G0.into(), NEW.into()));
                sh.plans.insert(C1.into(), vec![]);
                sh.target_plan = Some(target);
                sh
            };
            // The agent's newest pair is the ancestor's.
            let mut sh = incompatible();
            let before = sh.provenance.clone();
            let mut builds = Builds {
                pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C1.into())],
                ..Builds::default()
            };
            let err = converge(
                &mut sh,
                &fleet(),
                C2,
                &records(),
                trusting(&[C1, C2], &mut builds),
            )
            .unwrap_err();
            assert_eq!(err.code(), UNHEALTHY);
            assert!(
                err.message().contains(&format!(
                    "published: builds-main has no build for {C2} (orbit-agent: "
                )),
                "{err}"
            );
            assert_eq!(sh.planned, [C1, C1], "record and ancestor");
            assert!(sh.built.is_empty() && builds.fetched.is_empty());
            assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
            assert_eq!(sh.provenance, before);
            assert!(sh.pending.is_empty());

            // Both pairs are the commit's own: no ancestor's planner is asked.
            let mut sh = incompatible();
            let mut builds = Builds {
                pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C2.into())],
                ..Builds::default()
            };
            let out = converge(
                &mut sh,
                &fleet(),
                C2,
                &records(),
                trusting(&[C1, C2], &mut builds),
            )
            .unwrap();
            assert_eq!(sh.planned, [C1], "the record only");
            assert!(sh.built.is_empty());
            assert_eq!(builds.fetched.len(), 2);
            for binary in ["gateway", "agent"] {
                assert_eq!(out["runtime"][binary]["commit"], C2);
                assert_eq!(out["runtime"][binary]["from"], "published");
            }
        }
    }

    /// Mixed publication: the Hub's pair is the commit's own; the agent's newest pair is older, and its planner finds
    /// the agent unchanged since. Both are published binaries; nothing builds.
    #[test]
    fn published_builds_replace_the_local_build_binary_by_binary() {
        let mut sh = recorded();
        sh.plans.insert(C1.into(), vec!["orbit-gateway"]);
        let mut builds = Builds {
            pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C1.into())],
            ..Builds::default()
        };
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap();
        assert!(sh.built.is_empty(), "{:?}", sh.built);
        assert_eq!(out["runtime"]["gateway"]["from"], "published");
        assert_eq!(out["runtime"]["gateway"]["commit"], C2);
        assert_eq!(out["runtime"]["agent"]["commit"], C1);
        assert_eq!(builds.fetched.len(), 2);
        assert_eq!(
            sh.installed,
            [
                "/srv/workspace/target/release/orbit-hub",
                "/srv/workspace/target/release/orbit-agent"
            ]
        );
        assert!(at(&sh, "mv -f -T") < at(&sh, RUNTIME_REFRESH));
        // The published agent is new to the nodes: they switch to it.
        assert_eq!(out["changed"], json!(["runtime", "agents"]));
        assert_eq!(out["converged"], true);
        assert_eq!(proved(&sh).hub_sha256, PUB_GW);

        // The recorded agent is still in target/release and unchanged since: it stays; only the Hub is fetched.
        let mut sh = recorded();
        sh.plans.insert(C1.into(), vec!["orbit-gateway"]);
        sh.target = Some((G0.into(), NEW.into()));
        let mut builds = Builds {
            pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C1.into())],
            ..Builds::default()
        };
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap();
        assert_eq!(builds.fetched, [Binary::Hub.asset(C2)]);
        assert_eq!(
            out["runtime"]["agent"],
            json!({"from": "build", "commit": C1})
        );
        assert!(sh.built.is_empty());

        // A branch that changed the agent since its newest pair, and nothing of the Hub: the Hub is main's published
        // one and only the agent builds. (On main the agent would have its own pair: see the test below.)
        let mut sh = recorded();
        sh.plans.insert(C1.into(), vec!["orbit-agent"]);
        let mut builds = Builds {
            pairs: vec![(Binary::Hub, C1.into()), (Binary::Agent, C1.into())],
            ..Builds::default()
        };
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1], &mut builds),
        )
        .unwrap();
        assert_eq!(sh.built, ["orbit-agent"]);
        assert_eq!(builds.fetched, [Binary::Hub.asset(C1)]);
        assert_eq!(
            out["runtime"]["agent"],
            json!({"from": "build", "commit": C2})
        );
        assert!(
            out["runtime"]["notes"]
                .to_string()
                .contains("changed since")
        );
        assert!(at(&sh, "su - agent -c cd /srv/workspace && nice") < at(&sh, "mv -f -T"));
    }

    /// The deploy after a trimmed seed changes only the Hub: the agent's binary is still there and is used again.
    #[test]
    fn a_hub_only_deploy_after_a_trim_reuses_the_agent_binary() {
        let mut sh = recorded().settled();
        assert_eq!(trim(&mut sh).unwrap()["state"], "trimmed");
        sh.plans.insert(C1.into(), vec!["orbit-hub"]);
        let mut builds = Builds {
            pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C1.into())],
            ..Builds::default()
        };
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap();
        assert_eq!(builds.fetched, [Binary::Hub.asset(C2)]);
        assert_eq!(
            out["runtime"]["agent"],
            json!({"from": "build", "commit": C1})
        );
        assert!(sh.built.is_empty());
        assert_eq!(proved(&sh).agent_sha256, NEW);
    }

    /// A pair that does not verify (the agent's download, the Hub's check in the container) is never installed, and
    /// nothing is built in its place: the phase fails, names each, and leaves the record and the runtime as they were.
    #[test]
    fn an_unverifiable_pair_is_never_installed_and_fails_the_phase_unbuilt() {
        let mut sh = recorded();
        sh.plans
            .insert(C1.into(), vec!["orbit-gateway", "orbit-agent"]);
        sh.bad_staged = vec![Binary::Hub];
        let before = sh.provenance.clone();
        let mut builds = Builds {
            pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C2.into())],
            corrupt: vec![Binary::Agent],
            ..Builds::default()
        };
        let err = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        let said = err.message();
        assert!(
            said.contains("published: builds-main did not give a verified build")
                && said.contains("does not verify")
                && said.contains("SHA-256")
                && said.contains("nothing is built in its place"),
            "{said}"
        );
        assert!(sh.built.is_empty() && sh.installed.is_empty());
        assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
        assert_eq!(sh.provenance, before);
        assert!(sh.pending.is_empty());
    }

    /// A `main` commit whose release inputs changed has its own pair once CI has published it. Until then (right after
    /// the merge, or for a commit CI never published) the phase fails and says so. The same tree on a branch, where
    /// the commit is not on `main`, builds what changed.
    #[test]
    fn a_main_commit_ci_has_not_published_fails_and_only_a_branch_builds_it() {
        let changed = || {
            let mut sh = recorded();
            sh.plans.insert(C1.into(), vec!["orbit-hub", "orbit-agent"]);
            sh
        };
        let pairs = || Builds {
            pairs: vec![(Binary::Hub, C1.into()), (Binary::Agent, C1.into())],
            ..Builds::default()
        };
        let mut sh = changed();
        let before = sh.provenance.clone();
        let mut builds = pairs();
        let err = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1, C2], &mut builds),
        )
        .unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert_eq!(
            err.message(),
            format!(
                "{UNHEALTHY}: published: builds-main has no build for {C2} (orbit-hub: its release inputs changed since {C1}; orbit-agent: its release inputs changed since {C1}); the commit is on main, so nothing is built here, and a retry reads the release again"
            )
        );
        assert!(sh.built.is_empty() && builds.fetched.is_empty());
        assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
        assert_eq!(sh.provenance, before);

        let mut sh = changed();
        let mut builds = pairs();
        let out = converge(
            &mut sh,
            &fleet(),
            C2,
            &records(),
            trusting(&[C1], &mut builds),
        )
        .unwrap();
        assert_eq!(sh.built, ["orbit-gateway,orbit-agent"]);
        assert!(builds.fetched.is_empty());
        assert_eq!(out["runtime"]["gateway"]["from"], "build");
        assert!(
            out["runtime"]["notes"]
                .to_string()
                .contains("its release inputs changed since")
        );
    }

    /// A dirty work tree or another platform: no planner and no published build, both binaries build.
    #[test]
    fn an_ineligible_checkout_builds_locally() {
        for change in [(|f: &mut Fleet| f.dirty = true) as fn(&mut Fleet), |f| {
            f.arch = Some("aarch64")
        }] {
            let mut sh = recorded();
            change(&mut sh);
            let mut builds = Builds {
                pairs: vec![(Binary::Hub, C2.into()), (Binary::Agent, C2.into())],
                ..Builds::default()
            };
            let out = converge(
                &mut sh,
                &fleet(),
                C2,
                &records(),
                trusting(&[C1, C2], &mut builds),
            )
            .unwrap();
            assert_eq!(builds.reads, 0);
            assert_eq!(sh.built, ["orbit-gateway,orbit-agent"]);
            assert!(out["runtime"]["kept"].is_null());
            assert!(sh.planned.is_empty());
        }
    }

    #[test]
    fn builds_are_collected_only_after_the_final_proof_and_record() {
        let mut sh = stale();
        let out = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert_eq!(out["collected"], true);
        assert!(at(&sh, &format!("sh -c {PERSIST} sh {RECORD}")) < at(&sh, &builds_run("collect")));

        for mut failed in [
            Fleet {
                fail_switch: true,
                ..stale()
            },
            Fleet {
                silent: vec!["app-dev".into()],
                ..stale()
            },
            Fleet {
                fail_converge: true,
                ..stale()
            },
            Fleet {
                health: [
                    ("app-dev".into(), vec!["drifted"]),
                    ("app-prod".into(), vec!["healthy"]),
                ]
                .into(),
                ..stale()
            },
            Fleet {
                fail_persist: true,
                ..stale()
            },
        ] {
            assert!(converge(&mut failed, &fleet(), C2, &records(), Origin::local()).is_err());
            assert!(!ran(&failed, &builds_run("collect")));
        }
    }

    /// A build that a draining proxy holds, or evidence that cannot be read, leaves a proved fleet proved. A later phase
    /// that changes nothing collects it.
    #[test]
    fn a_no_op_phase_collects_what_an_earlier_one_deferred() {
        let mut sh = recorded();
        for (collects, collected) in [
            (
                Some(Ok("deferred /srv/orbit-agent/0123456789ab\n".into())),
                false,
            ),
            (
                Some(Err("app-dev: orbit-proxy has no main process".into())),
                false,
            ),
            (None, true),
        ] {
            sh.collects = collects;
            let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
            assert_eq!(out["changed"], json!([]));
            assert_eq!(out["converged"], false);
            assert_eq!(out["collected"], collected);
        }
    }

    /// A node converted to the shared mount converges its roles even when its agent, the runtime and the marker already
    /// matched, and so does the retry of a phase that stopped before the conversion was finished.
    #[test]
    fn a_conversion_forces_the_role_converge_until_it_is_finished() {
        let mut sh = recorded();
        sh.converting = vec!["app-dev".into(), "app-prod".into()];
        sh.fail_persist = true;
        converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert!(ran(&sh, &format!("{FLEET_TOOL} converge")));

        sh.fail_persist = false;
        sh.ran.clear();
        let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert_eq!(out["changed"], json!(["agents"]));
        assert_eq!(out["converged"], true);

        let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["converged"], false);

        // A converted node that does not report on the shared agent, only from before its stop, fails before its
        // conversion is finished.
        sh.converting = vec!["app-dev".into()];
        sh.silent = vec!["app-dev".into()];
        sh.ran.clear();
        let err = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("app-dev did not run"), "{err}");
        assert!(!ran(&sh, &builds_run("collect")));
    }

    /// A kept runtime whose NATS still runs from the previous build: it moves, the Hub is ready again before anything
    /// follows, and nothing is built, published or converged. The next pass leaves it alone.
    #[test]
    fn a_kept_runtime_moves_a_nats_of_the_previous_build_and_collects() {
        let mut sh = recorded();
        sh.pinned_nats = true;
        let out = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert_eq!(
            (&out["changed"], &out["collected"]),
            (&json!([]), &json!(true))
        );
        assert_eq!(sh.pauses, 2, "two reads found the Hub without NATS");
        assert!(sh.built.is_empty() && !sh.ran.iter().any(|r| r.starts_with(FLEET_TOOL)));
        sh.pauses = 0;
        converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap();
        assert_eq!(sh.pauses, 0);

        // A Hub that does not come back fails the phase.
        sh.pinned_nats = true;
        sh.nats_down = true;
        converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
    }

    /// A wrong mount fails a phase that has nothing else to do, before it records success or converges.
    #[test]
    fn a_wrong_mount_fails_a_kept_runtime_and_persists_nothing() {
        let mut sh = recorded();
        sh.wrong_mount = true;
        let err = converge(&mut sh, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(err.message().contains("its agent device is not"), "{err}");
        assert!(!ran(&sh, PERSIST) && !ran(&sh, &builds_run("collect")));
        assert!(!sh.ran.iter().any(|r| r.starts_with(FLEET_TOOL)));
    }

    /// The room for a publish is made while the record of an earlier one that was never proved is still there. Without
    /// room nothing is recorded or published.
    #[test]
    fn a_publish_makes_room_before_it_replaces_the_pending_record() {
        let mut sh = stale();
        converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        let pending = at(&sh, &format!("sh -c {PERSIST} sh {PENDING}"));
        assert!(at(&sh, &builds_run("reserve")) < pending && pending < at(&sh, RUNTIME_REFRESH));
        assert!(
            sh.ran[pending].contains(&json!({"runtime_id": LIVE, "agent_id": LIVE}).to_string()),
            "the record says what was proved before it"
        );

        let mut full = stale();
        full.no_room = true;
        full.pending = "earlier".into();
        let err = converge(&mut full, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("no third build"), "{err}");
        assert_eq!(full.pending, "earlier");
        assert!(!full.ran.iter().any(|r| r == RUNTIME_REFRESH));
    }

    #[test]
    fn switch_accepts_only_heartbeats_after_each_nodes_stop() {
        let mut sh = Fleet {
            health: healthy(),
            hub_agent: NEW.into(),
            node_agents: agents(OLD, OLD),
            ..Fleet::default()
        };
        let dev = sh.wall() - chrono::Duration::seconds(3);
        let prod = dev + chrono::Duration::seconds(1);
        let behind = [("app-dev", None), ("app-prod", None)];
        let budget = Budget(sh.now() + Duration::from_secs(PHASE_SECONDS));
        sh.switch_output = Some(format!(
            "switched app-prod {}\nswitched app-dev {}\n",
            prod.to_rfc3339(),
            dev.to_rfc3339()
        ));
        sh.seen
            .insert("app-dev".into(), dev + chrono::Duration::milliseconds(100));
        sh.seen.insert(
            "app-prod".into(),
            prod + chrono::Duration::milliseconds(100),
        );
        assert!(switch_agents(&mut sh, &fleet(), &behind, NEW, false, &budget).unwrap());
        assert_eq!(sh.pauses, 0);
        sh.seen.insert("app-prod".into(), prod);
        sh.seen
            .insert("app-dev".into(), dev - chrono::Duration::milliseconds(1));
        let err = switch_agents(&mut sh, &fleet(), &behind, NEW, false, &budget).unwrap_err();
        assert!(err.message().contains("app-dev, app-prod"));
        // Without a stop time only a heartbeat from after the switch counts, and an unreadable one is refused.
        sh.switch_output = Some(String::new());
        sh.seen.insert("app-dev".into(), prod);
        assert!(switch_agents(&mut sh, &fleet(), &behind[..1], NEW, false, &budget).is_err());
        assert!(!switch_agents(&mut sh, &fleet(), &[], NEW, false, &budget).unwrap());
        // A converted node reports the stop of the agent on its own folder: an earlier heartbeat does not count.
        sh.switch_output = Some(format!("converted app-dev {}\n", dev.to_rfc3339()));
        sh.seen.insert("app-dev".into(), dev);
        assert!(switch_agents(&mut sh, &fleet(), &[], NEW, false, &budget).is_err());
        sh.seen
            .insert("app-dev".into(), dev + chrono::Duration::milliseconds(1));
        assert!(switch_agents(&mut sh, &fleet(), &[], NEW, false, &budget).unwrap());
        sh.switch_output = Some("switched app-dev yesterday\n".into());
        assert!(switch_agents(&mut sh, &fleet(), &behind[..1], NEW, false, &budget).is_err());
    }

    #[test]
    fn sibling_workers_overlap_and_return_in_input_order() {
        let barrier = std::sync::Barrier::new(2);
        let results = parallel_guests(&["a", "b"], |g| {
            barrier.wait();
            Err(g.to_owned())
        });
        assert_eq!(
            results,
            [("a".into(), Err("a".into())), ("b".into(), Err("b".into()))]
        );
    }

    /// Agents alone behind (no new runtime): they switch at once with no fixed pause, and no join runs.
    #[test]
    fn stale_agents_switch_together_and_a_silent_one_fails_the_phase() {
        let mut sh = Fleet {
            runtime_commit: C2.into(),
            runtime_id: LIVE.into(),
            hub_agent: NEW.into(),
            node_agents: agents(OLD, OLD),
            health: healthy(),
            marker: format!("{LIVE}:{NEW}\n"),
            head: C2.into(),
            ..Fleet::default()
        }
        .settled();
        let out = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert_eq!(out["changed"], json!(["agents"]));
        let switches = sh.ran.iter().filter(|r| **r == builds_run("agents"));
        assert_eq!(switches.count(), 1);
        assert_eq!(sh.pauses, 0);
        assert!(!ran(&sh, &format!("{FLEET_TOOL} join")));

        let mut silent = Fleet {
            runtime_commit: C2.into(),
            runtime_id: LIVE.into(),
            hub_agent: NEW.into(),
            node_agents: agents(OLD, NEW),
            health: healthy(),
            head: C2.into(),
            silent: vec!["app-dev".into()],
            ..Fleet::default()
        }
        .settled();
        let err = converge(&mut silent, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert!(
            err.message()
                .contains("app-dev did not run the Hub's agent"),
            "{err}"
        );
        assert!(silent.marker.is_empty());
    }

    #[test]
    fn the_identity_counts_only_when_both_units_run_currents_binaries() {
        let text = format!(
            "runtime_id {LIVE}\ncurrent_orbit-gateway {G0}\ncurrent_nats-server {NATS}\nrunning_orbit-gateway {G0}\nrunning_nats-server {NATS}\nagent {NEW}\n"
        );
        let id = runtime::Identity::parse(&text);
        assert!(id.consistent());
        assert!(
            !runtime::Identity::parse(&text.replace(
                &format!("running_orbit-gateway {G0}"),
                &format!("running_orbit-gateway {OLD}")
            ))
            .consistent()
        );
        assert!(
            !runtime::Identity::parse(&text.replace(&format!("running_nats-server {NATS}\n"), ""))
                .consistent()
        );
        assert!(
            !runtime::Identity::parse(&text.replace(&format!("agent {NEW}"), "agent "))
                .consistent()
        );
    }

    /// A destroy of a partly provisioned Instance: a guest the inner Incus does not hold and a stopped one are skipped,
    /// the running ones stop, nodes before the Hub. The strict paths still refuse the missing guest.
    #[test]
    fn a_teardown_stops_the_present_guests_and_skips_missing_and_stopped_ones() {
        let mut sh = Fleet {
            absent: vec!["app-prod".into()],
            ..Fleet::default()
        };
        let stopped = stop_present(&mut sh, &fleet()).unwrap();
        assert_eq!(stopped, ["gateway", "app-dev"]);
        assert_eq!(sh.ran, ["stop app-dev", "stop gateway"]);

        let mut stopped_already = Fleet {
            absent: vec!["app-prod".into()],
            stopped: vec!["app-dev".into(), "gateway".into()],
            ..Fleet::default()
        };
        assert!(
            stop_present(&mut stopped_already, &fleet())
                .unwrap()
                .is_empty()
        );
        assert!(stopped_already.ran.is_empty());

        // Strict: the seed's stop and the fleet phase refuse the same missing guest.
        let mut strict = Fleet {
            absent: vec!["app-prod".into()],
            ..Fleet::default()
        };
        let err = stop(&mut strict, &fleet()).unwrap_err();
        assert!(err.message().contains("has no app-prod"), "{err}");
        assert!(strict.ran.is_empty(), "nothing stopped");
        let err = converge(&mut strict, &fleet(), C1, &records(), Origin::local()).unwrap_err();
        assert!(err.message().contains("has no app-prod"), "{err}");
    }

    /// A teardown still refuses an inventory it cannot read, a guest in another state, and a stop that fails (starting
    /// the guests it stopped again).
    #[test]
    fn a_teardown_refuses_an_unknown_inventory_an_odd_state_or_a_failed_stop() {
        let mut unreadable = Fleet {
            inventory_unreadable: true,
            ..Fleet::default()
        };
        let err = stop_present(&mut unreadable, &fleet()).unwrap_err();
        assert!(err.message().contains("inventory is unknown"), "{err}");
        assert!(unreadable.ran.is_empty());

        let mut frozen = Fleet {
            odd: vec![("app-dev".into(), "Frozen")],
            ..Fleet::default()
        };
        let err = stop_present(&mut frozen, &fleet()).unwrap_err();
        assert!(err.message().contains("app-dev is Frozen"), "{err}");
        assert!(frozen.ran.is_empty(), "nothing stopped before the refusal");

        let mut stuck = Fleet {
            absent: vec!["app-dev".into()],
            stuck: vec!["gateway".into()],
            ..Fleet::default()
        };
        let err = stop_present(&mut stuck, &fleet()).unwrap_err();
        assert!(err.message().contains("stop gateway"), "{err}");
        assert_eq!(
            stuck.ran,
            ["stop app-prod", "stop gateway", "start app-prod"]
        );
    }

    #[test]
    fn failed_sibling_stop_restores_later_success_without_stopping_hub() {
        let mut sh = Fleet {
            stuck: vec!["app-dev".into()],
            ..Fleet::default()
        };
        let err = stop(&mut sh, &fleet()).unwrap_err();
        assert!(err.message().contains("app-dev"));
        assert_eq!(sh.ran, ["stop app-dev", "stop app-prod", "start app-prod"]);
        assert!(sh.stopped.is_empty());
    }

    /// A stop that fails part-way starts every guest it stopped again; a start tries every guest.
    #[test]
    fn a_partial_stop_restores_the_guests_it_stopped() {
        let mut sh = Fleet {
            stuck: vec!["gateway".into()],
            ..Fleet::default()
        };
        let err = stop(&mut sh, &fleet()).unwrap_err();
        assert_eq!(err.code(), "instance.container_seed_failed");
        assert!(
            sh.stopped.is_empty(),
            "app-prod and app-dev run again: {:?}",
            sh.stopped
        );
        assert_eq!(
            sh.ran,
            [
                "stop app-dev",
                "stop app-prod",
                "stop gateway",
                "start app-dev",
                "start app-prod"
            ]
        );

        let mut sh = Fleet::default();
        let stopped = stop(&mut sh, &fleet()).unwrap();
        assert_eq!(
            stopped,
            ["gateway", "app-dev", "app-prod"],
            "the Hub starts first"
        );
        sh.stuck = vec!["gateway".into(), "app-dev".into(), "app-prod".into()];
        let guests: Vec<_> = stopped.iter().map(String::as_str).collect();
        let err = start(&mut sh, "gateway", &guests).unwrap_err();
        assert!(
            err.message()
                .contains("gateway: stuck; app-dev: stuck; app-prod: stuck"),
            "{err}"
        );
        assert_eq!(
            &sh.ran[3..],
            ["start gateway", "start app-dev", "start app-prod"]
        );
        let siblings = vec!["app-dev".to_owned(), "app-prod".to_owned()];
        assert_eq!(sh.batches, [(false, siblings.clone()), (true, siblings)]);
    }

    #[test]
    fn node_problems_name_offline_roles_health_and_agent() {
        let node = |online: bool, status: &str, health: &str| json!({"data": {"online": online, "health": health, "roles": [{"role": "app-dev", "status": status}]}});
        assert_eq!(
            node_problem(&node(false, "active", "healthy")).unwrap(),
            "offline"
        );
        assert_eq!(
            node_problem(&node(true, "failed", "healthy")).unwrap(),
            "roles app-dev=failed"
        );
        assert!(
            node_problem(&node(true, "active", "unverified"))
                .unwrap()
                .contains("unverified")
        );
        assert!(node_problem(&node(true, "active", "healthy")).is_none());
        assert_eq!(version_commit("built=x\ncommit=abc\n"), Some("abc"));
    }

    #[test]
    fn deploy_tools_read_only_regular_files_from_the_verified_orbit_commit() {
        use std::{fs, os::unix::fs::symlink, process::Command};
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let dir = repo.path().join("dev/fanout");
        fs::create_dir_all(&dir).unwrap();
        git(&["init", "-q", "-b", "main"]);
        fs::write(dir.join("fanout-fleet.py"), "fleet").unwrap();
        git(&["add", "dev"]);
        git(&["commit", "-qm", "before refresh"]);
        let older = git(&["rev-parse", "HEAD"]);
        fs::remove_file(dir.join("fanout-fleet.py")).unwrap();
        symlink("orbit-runtime-refresh", dir.join("fanout-fleet.py")).unwrap();
        fs::write(dir.join("orbit-runtime-refresh"), "refresh").unwrap();
        git(&["add", "dev"]);
        git(&["commit", "-qm", "link"]);
        let head = git(&["rev-parse", "HEAD"]);
        fs::write(dir.join("orbit-runtime-refresh"), "uncommitted").unwrap();
        let url = "https://github.com/hardimpactdev/orbit.git";
        let mirror = repo.path().to_str().unwrap();
        let old = Tools::for_deploy(url, mirror, Some(&older), &older).unwrap();
        assert_eq!(old.fleet.as_deref(), Some("fleet"));
        assert!(old.refresh.is_none());
        let tools = Tools::for_deploy(url, mirror, Some(&head), &head).unwrap();
        assert!(tools.fleet.is_none());
        assert_eq!(tools.refresh.as_deref(), Some("refresh"));
        for (repo, verified) in [
            (url, None),
            (url, Some(older.as_str())),
            ("https://github.com/fork/orbit", Some(head.as_str())),
        ] {
            let tools = Tools::for_deploy(repo, mirror, verified, &head).unwrap();
            assert!(tools.fleet.is_none() && tools.refresh.is_none());
        }
    }

    #[test]
    fn trusted_tools_refresh_before_use_and_only_when_different() {
        let origin = || Origin {
            tools: Tools {
                fleet: Some("fleet".into()),
                refresh: Some("refresh".into()),
            },
            ..Origin::local()
        };
        let mut sh = stale();
        converge(&mut sh, &fleet(), C2, &records(), origin()).unwrap();
        assert_eq!(
            sh.pushed_tools,
            [
                (FLEET_TOOL.into(), b"fleet".to_vec()),
                (RUNTIME_REFRESH.into(), b"refresh".to_vec())
            ]
        );
        assert!(
            at(&sh, &format!("push_tool {FLEET_TOOL}")) < at(&sh, &format!("{FLEET_TOOL} join"))
        );
        assert!(at(&sh, &format!("push_tool {RUNTIME_REFRESH}")) < at(&sh, RUNTIME_REFRESH));

        sh.pushed_tools.clear();
        let out = converge(&mut sh, &fleet(), C2, &records(), origin()).unwrap();
        assert_eq!(out["runtime"]["kept"], "record");
        assert!(sh.pushed_tools.is_empty());

        // A script-only change must reach the seed even when the runtime stays.
        sh.tools.insert(FLEET_TOOL.into(), b"stale".to_vec());
        let out = converge(&mut sh, &fleet(), C2, &records(), origin()).unwrap();
        assert_eq!(out["converged"], false);
        assert_eq!(sh.pushed_tools, [(FLEET_TOOL.into(), b"fleet".to_vec())]);
    }

    #[test]
    fn matching_bytes_do_not_make_a_symlink_or_writable_helper_trusted() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
            process::Command,
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("helper");
        fs::write(&file, b"same").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o777)).unwrap();
        symlink("helper", dir.path().join("link")).unwrap();
        let out = Command::new("sh")
            .current_dir(dir.path())
            .args([
                "-c",
                READ_RECORDS,
                "sh",
                "record",
                "pending",
                "marker",
                "helper",
                "link",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let output = String::from_utf8(out.stdout).unwrap();
        let hashes = output.strip_prefix("\0\0\0").unwrap();
        assert!(hashes.is_empty());
        let mut sh = Fleet::default();
        sync_tool(&mut sh, "helper", b"same", Some(hashes)).unwrap();
        assert_eq!(sh.pushed_tools, [("helper".into(), b"same".to_vec())]);
    }

    #[test]
    fn fleet_tool_is_replaced_atomically_with_root_mode_0755() {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert("/1.0/instances/task?project=p", json!({"status":"Running"}));
        let url = "/1.0/instances/task/files?project=p&path=%2Fusr%2Flocal%2Fsbin%2Ffanout-fleet";
        fake.put_guest_file(url, (1, 1, 0o700), b"old");
        let mut sh = Container {
            project: "p",
            name: "task",
        }
        .session();
        sh.files = orbit_incus::Local::at(&fake.socket());
        let installed = format!("{G0}  {FLEET_TOOL}\n");
        fake.on_exec(|_, _| orbit_incus::fake::ExecReply {
            code: 1,
            ..Default::default()
        });
        assert!(sync_tool(&mut sh, FLEET_TOOL, b"new", Some(&installed)).is_err());
        assert_eq!(fake.guest_file(url), Some(((1, 1, 0o700), b"old".to_vec())));
        fake.on_exec(|_, _| Default::default());
        sync_tool(&mut sh, FLEET_TOOL, b"new", Some(&installed)).unwrap();
        assert_eq!(fake.guest_file(url), Some(((0, 0, 0o755), b"new".to_vec())));
        assert_eq!(fake.guest_file_urls(), [url]);
    }

    #[test]
    fn runtime_repair_skips_matching_tool_and_blocks_refresh_on_push_failure() {
        // A retry sees the bundled script installed by the interrupted publish.
        let mut sh = stale();
        sh.refresh_breaks = 1;
        let err = converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert_eq!(sh.pushed_tools.len(), 1);
        assert!(at(&sh, &format!("push_tool {RUNTIME_REFRESH}")) < at(&sh, RUNTIME_REFRESH));

        sh.ran.clear();
        sh.pushed_tools.clear();
        converge(&mut sh, &fleet(), C2, &records(), Origin::local()).unwrap();
        assert!(sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
        assert!(sh.pushed_tools.is_empty(), "matching script was rewritten");

        // A failed tooling push fails the phase before invoking orbit-runtime-refresh.
        let mut failed = stale();
        failed.push_tool_error = Some("incus publish failed".into());
        let err = converge(&mut failed, &fleet(), C2, &records(), Origin::local()).unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(err.message().contains("incus publish failed"), "{err}");
        assert!(
            !failed.ran.iter().any(|r| r == RUNTIME_REFRESH),
            "orbit-runtime-refresh must not run when tooling push fails"
        );
    }
}
