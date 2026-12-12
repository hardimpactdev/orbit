//! The `fleet` phase of a nested-fleet Instance: its inner Orbit fleet brought onto the Instance's commit and proved,
//! before any seed is taken and before a copy counts as created.
//!
//! In order, through [`Inside`]: the inner Incus through its own socket under the container's root (typed, no `incus`
//! command), and the fleet tooling as root in the container:
//!
//! 1. The inner Incus is ready and every inner guest runs (a stopped one is started).
//! 2. **Runtime:** the inner Gateway's runtime (`/opt/orbit-runtime/current/VERSION` in its guest) names the
//!    Instance's commit. When it does not, the commit's release build (`cargo build --locked --release -p
//!    orbit-gateway -p orbit-agent` as `agent` in the workspace) is published with the fan-out tooling the fleet
//!    carries ([`RUNTIME_REFRESH`]), and the runtime must then name the commit.
//! 3. The inner Gateway answers `/api/v1/gateway/status` with its database and NATS up. After a runtime switch, the
//!    inner nodes are joined again ([`FLEET_TOOL`] `join`, which changes nothing for a joined fleet).
//! 4. **Agents:** every node runs the Gateway's agent (the same SHA-256 as `/opt/orbit-agent/current/bin/orbit-agent`
//!    in the Gateway's guest). When one does not, the fan-out tooling puts it on ([`FLEET_TOOL`] `agents`).
//! 5. **Converge:** after any change in 2 or 4, or when the fleet was never converged with this runtime and agent, one
//!    full `node.converge` of every node ([`FLEET_TOOL`] `converge`), which brings each node's own `/opt/orbit-runtime`
//!    and roles onto the new agent. A healthy Gateway or a new agent binary alone does not show that.
//! 6. **Proof:** every node is online, every role it holds is active, its health is `healthy` (the inner Gateway found
//!    every item it reported, its runtimes included, as wanted) and it runs the Gateway's agent. Only then is the
//!    converged runtime and agent recorded ([`marker`]), so the seed and its copies carry the record.
//!
//! Every step is bounded ([`orbit_proto::nested_fleet::budget`]) and the phase as a whole is bounded by
//! [`orbit_proto::nested_fleet::PHASE_SECONDS`], which the Gateway's wait for the order covers with a margin.
//!
//! The fleet tooling's paths are fixed and the agent picks the arguments; nothing a Project or a request names runs.
//! They are the canonical fan-out tooling's (`dev/fanout`, installed by its `tooling_push`): a source pair made by older
//! tooling (`omega-runtime-refresh`) fails the phase for the missing tool. The host-side steps of that tooling's runtime
//! refresh (`gateway_db_ready`, `nats_auth_ensure`) are not repeated here: the source pair is kept refreshed by it, and
//! a runtime that would need them fails the Gateway status check instead of being taken into a seed.
//! The inner Gateway is a separate fleet the outer agent has no NATS link to, so its health is read over its API with
//! a bounded wait.

use std::time::{Duration, Instant};

use orbit_proto::ActionError;
use orbit_proto::nested_fleet::{NestedFleet, PHASE_SECONDS, budget};
use serde_json::{Value, json};

use super::incus;

/// The fan-out tooling the fleet carries (dev/fanout `orbit-runtime-refresh` and `fanout-fleet.py`).
pub const RUNTIME_REFRESH: &str = "/usr/local/sbin/orbit-runtime-refresh";
pub const FLEET_TOOL: &str = "/usr/local/sbin/fanout-fleet";
/// The inner Gateway guest's runtime and agent folders.
const RUNTIME_VERSION: &str = "/opt/orbit-runtime/current/VERSION";
const RUNTIME_CURRENT: &str = "/opt/orbit-runtime/current";
const AGENT_BINARY: &str = "/opt/orbit-agent/current/bin/orbit-agent";
/// The release build of the Instance's commit, as `agent` in the workspace.
const BUILD: &str = "cd /srv/workspace && nice -n 10 cargo build --locked --release -p orbit-gateway -p orbit-agent";

const UNHEALTHY: &str = "instance.nested_fleet_unhealthy";

/// How often, and how many times, node health is read again while the nodes report after a converge.
const HEALTH_PAUSE: Duration = Duration::from_secs(5);
const HEALTH_READS: u32 = 36;

/// Where the container records the runtime and agent its fleet last converged with.
pub fn marker(prefix: &str) -> String {
    format!("/var/lib/{prefix}/nested-fleet-converged")
}

/// The Instance container, as the fleet phase reaches into it.
pub trait Inside {
    /// Each named guest's state in the inner Incus once it answers (`Running`, `Stopped`, ...; none when it does not
    /// hold it).
    fn guests(&mut self, names: &[&str]) -> Result<Vec<Option<String>>, String>;
    /// Starts (`true`) or stops one inner guest and waits for it.
    fn set_running(&mut self, guest: &str, running: bool) -> Result<(), String>;
    /// Runs `argv` in an inner guest within `secs`; answers its output, or why it failed or exited non-zero.
    fn in_guest(&mut self, guest: &str, secs: u64, argv: &[&str]) -> Result<String, String>;
    /// Runs `argv` as root in the Instance container itself.
    fn outer(&mut self, secs: u64, argv: &[&str]) -> Result<String, String>;
    /// Waits before reading the inner fleet again.
    fn pause(&mut self, wait: Duration);
    /// The clock the phase's budget is read on.
    fn now(&mut self) -> Instant {
        Instant::now()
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

impl Container<'_> {
    fn root(&self) -> Result<String, String> {
        super::rootfs::container_root(self.project, self.name)
    }

    fn inner(&self) -> Result<orbit_incus::Inner, String> {
        orbit_incus::Inner::open(&self.root()?, INNER_SOCKET).map_err(incus::incus_error)
    }
}

impl Inside for Container<'_> {
    fn guests(&mut self, names: &[&str]) -> Result<Vec<Option<String>>, String> {
        let root = self.root()?;
        names
            .iter()
            .enumerate()
            .map(|(i, guest)| {
                let mut query = orbit_incus::InstanceQuery::new(INNER_PROJECT, guest, 90)
                    .map_err(incus::incus_error)?;
                query.socket = orbit_incus::Socket::Path(INNER_SOCKET.into());
                query.socket_root = Some(root.clone());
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
        let state = if running {
            orbit_incus::InstanceState::Running
        } else {
            orbit_incus::InstanceState::Stopped
        };
        let mut order = orbit_incus::InstanceRequest::new(INNER_PROJECT, guest, 180, state)
            .map_err(incus::incus_error)?;
        order.socket = orbit_incus::Socket::Path(INNER_SOCKET.into());
        order.socket_root = Some(self.root()?);
        orbit_incus::instance_ensure(&order)
            .map(drop)
            .map_err(incus::incus_error)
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

    fn pause(&mut self, wait: Duration) {
        std::thread::sleep(wait);
    }
}

fn unhealthy(check: &str, detail: impl std::fmt::Display) -> ActionError {
    ActionError::coded(UNHEALTHY, format_args!("{check}: {detail}"))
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
        .in_guest(&fleet.gateway, 30, &["cat", RUNTIME_VERSION])
        .unwrap_or_default();
    version_commit(&text).map(str::to_owned)
}

/// The SHA-256 of the agent a guest runs; none when it has none.
fn agent_digest(sh: &mut impl Inside, guest: &str) -> Option<String> {
    sh.in_guest(guest, 30, &["sha256sum", AGENT_BINARY])
        .ok()
        .and_then(|out| out.split_whitespace().next().map(str::to_owned))
}

fn api_get(sh: &mut impl Inside, fleet: &NestedFleet, path: &str) -> Result<Value, String> {
    let url = format!("{}/api/v1{path}", fleet.api);
    let out = sh.in_guest(
        &fleet.gateway,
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

/// Why a node is not proved, or none: online, every role active, health `healthy`, the Gateway's agent.
fn node_problem(node: &Value, agent_matches: bool) -> Option<String> {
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
    (!agent_matches).then(|| "runs another agent than the Gateway's".into())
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

/// The inner Gateway's own status: it answers, and its database and NATS are up.
fn gateway_ready(sh: &mut impl Inside, fleet: &NestedFleet) -> Result<(), String> {
    let status = api_get(sh, fleet, "/gateway/status")?;
    let data = &status["data"];
    if data["database_ok"] == true && data["nats_connected"] == true {
        Ok(())
    } else {
        Err(format!(
            "database_ok {}, nats_connected {}",
            data["database_ok"], data["nats_connected"]
        ))
    }
}

fn tool(sh: &mut impl Inside, path: &str, check: &str) -> Result<(), ActionError> {
    sh.outer(30, &["test", "-x", path])
        .map(drop)
        .map_err(|_| unhealthy(check, format_args!("the fleet has no {path}")))
}

/// Brings the fleet onto `commit` and proves it; see the module. `marker` is [`marker`] of the node's prefix.
pub fn converge(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    commit: &str,
    marker: &str,
) -> Result<Value, ActionError> {
    let budget = Budget(sh.now() + Duration::from_secs(PHASE_SECONDS));
    // 1. The inner Incus and its guests.
    let mut started = Vec::new();
    for (guest, state) in states(sh, fleet)? {
        if state != "Running" {
            sh.set_running(guest, true)
                .map_err(|e| unhealthy("start", format_args!("{guest}: {e}")))?;
            started.push(guest);
        }
    }

    // 2. The runtime built from the commit.
    let mut changed = Vec::new();
    if runtime_commit(sh, fleet).as_deref() != Some(commit) {
        tool(sh, RUNTIME_REFRESH, "runtime")?;
        let secs = budget.secs(sh, budget::BUILD, "build")?;
        sh.outer(secs, &["su", "-", "agent", "-c", BUILD])
            .map_err(|e| unhealthy("build", e))?;
        let secs = budget.secs(sh, budget::REFRESH, "runtime")?;
        sh.outer(secs, &[RUNTIME_REFRESH])
            .map_err(|e| unhealthy("runtime", e))?;
        changed.push("runtime");
    }
    let built = runtime_commit(sh, fleet);
    if built.as_deref() != Some(commit) {
        return Err(unhealthy(
            "runtime",
            format_args!(
                "the inner Gateway runs the build of {}, not {commit}",
                built.as_deref().unwrap_or("nothing")
            ),
        ));
    }

    // 3. The inner Gateway answers with its database and NATS up; after a switch, its nodes are joined again.
    let mut ready = gateway_ready(sh, fleet);
    for _ in 0..6 {
        if ready.is_ok() {
            break;
        }
        budget.secs(sh, 0, "gateway")?;
        sh.pause(HEALTH_PAUSE * 2);
        ready = gateway_ready(sh, fleet);
    }
    ready.map_err(|e| unhealthy("gateway", e))?;
    if changed.contains(&"runtime") {
        tool(sh, FLEET_TOOL, "join")?;
        let secs = budget.secs(sh, budget::JOIN, "join")?;
        sh.outer(secs, &[FLEET_TOOL, "join"])
            .map_err(|e| unhealthy("join", e))?;
    }

    // 4. Every node on the Gateway's agent.
    let wanted = agent_digest(sh, &fleet.gateway).ok_or_else(|| {
        unhealthy(
            "agent",
            format_args!("the inner Gateway has no {AGENT_BINARY}"),
        )
    })?;
    let behind = fleet
        .nodes
        .iter()
        .any(|n| agent_digest(sh, n).as_deref() != Some(wanted.as_str()));
    if behind {
        tool(sh, FLEET_TOOL, "agent")?;
        let secs = budget.secs(sh, budget::AGENTS, "agent")?;
        sh.outer(secs, &[FLEET_TOOL, "agents"])
            .map_err(|e| unhealthy("agent", e))?;
        changed.push("agents");
    }

    // 5. One full converge after any change, or when this runtime and agent were never converged here.
    let runtime_id = sh
        .in_guest(&fleet.gateway, 30, &["readlink", RUNTIME_CURRENT])
        .map_err(|e| unhealthy("runtime", e))?;
    let record = format!("{}:{wanted}", runtime_id.trim());
    let recorded = sh.outer(30, &["cat", marker]).unwrap_or_default();
    let converged = !changed.is_empty() || recorded.trim() != record;
    if converged {
        tool(sh, FLEET_TOOL, "converge")?;
        let secs = budget.secs(sh, budget::CONVERGE, "converge")?;
        sh.outer(secs, &[FLEET_TOOL, "converge"])
            .map_err(|e| unhealthy("converge", e))?;
    }

    // 6. Proof, read until every node reported after the converge, within a bound.
    let mut problems = Vec::new();
    for read in 0..HEALTH_READS {
        problems.clear();
        for node in &fleet.nodes {
            let agent_matches = agent_digest(sh, node).as_deref() == Some(wanted.as_str());
            match api_get(sh, fleet, &format!("/nodes/{node}")) {
                Ok(state) => {
                    if let Some(p) = node_problem(&state, agent_matches) {
                        problems.push(format!("{node}: {p}"));
                    }
                }
                Err(e) => problems.push(format!("{node}: {e}")),
            }
        }
        if problems.is_empty() || read + 1 == HEALTH_READS {
            break;
        }
        budget.secs(sh, 0, "nodes")?;
        sh.pause(HEALTH_PAUSE);
    }
    if !problems.is_empty() {
        return Err(unhealthy("nodes", problems.join("; ")));
    }
    sh.outer(
        30,
        &[
            "sh",
            "-c",
            "mkdir -p \"$(dirname \"$1\")\" && printf '%s\\n' \"$2\" > \"$1\"",
            "sh",
            marker,
            &record,
        ],
    )
    .map_err(|e| unhealthy("record", e))?;
    Ok(json!({
        "commit": commit,
        "started": started,
        "changed": changed,
        "converged": converged,
        "nodes": fleet.nodes,
    }))
}

/// Stops the fleet's running guests for a consistent seed pair, the nodes before the Gateway; answers them so [`start`]
/// brings them back. A stop that fails starts every guest it had stopped again before it answers.
pub fn stop(sh: &mut impl Inside, fleet: &NestedFleet) -> Result<Vec<String>, ActionError> {
    let running: Vec<&str> = states(sh, fleet)?
        .into_iter()
        .filter(|(_, s)| s == "Running")
        .map(|(g, _)| g)
        .collect();
    let mut stopped = Vec::new();
    for guest in running.iter().rev() {
        if let Err(e) = sh.set_running(guest, false) {
            let restored = start(sh, &stopped);
            return Err(ActionError::coded(
                "instance.container_seed_failed",
                match restored {
                    Ok(()) => format!("stop the inner fleet: {guest}: {e}"),
                    Err(r) => format!(
                        "stop the inner fleet: {guest}: {e}. Starting the others again failed too: {r}"
                    ),
                },
            ));
        }
        stopped.push((*guest).to_owned());
    }
    stopped.reverse();
    Ok(stopped)
}

/// Stops the inner guests before the container goes (a destroy, or a failed create's cleanup); unlike [`stop`] it
/// accepts a partly provisioned fleet. On an inventory the inner Incus answered, a configured guest it holds no such
/// guest for and a stopped one are skipped, and every present running one is stopped, nodes before the Gateway. It
/// fails when the inventory cannot be read, a present guest is in any other state, or a stop fails (the guests it
/// stopped are started again), so the caller detaches nothing. Answers the guests it stopped.
pub fn stop_for_teardown(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
) -> Result<Vec<String>, ActionError> {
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
    let mut stopped = Vec::new();
    for guest in running.iter().rev() {
        if let Err(e) = sh.set_running(guest, false) {
            stopped.reverse();
            let restored = start(sh, &stopped);
            return Err(unhealthy(
                "guests",
                match restored {
                    Ok(()) => format!("stop {guest}: {e}"),
                    Err(r) => {
                        format!("stop {guest}: {e}. Starting the others again failed too: {r}")
                    }
                },
            ));
        }
        stopped.push((*guest).to_owned());
    }
    stopped.reverse();
    Ok(stopped)
}

/// Starts the guests [`stop`] stopped, the Gateway first. Every guest is tried; the failures are answered together.
pub fn start(sh: &mut impl Inside, guests: &[String]) -> Result<(), ActionError> {
    let failed: Vec<String> = guests
        .iter()
        .filter_map(|g| sh.set_running(g, true).err().map(|e| format!("{g}: {e}")))
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(unhealthy("start", failed.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// An inner fleet in memory: what each request answers, and every request made.
    #[derive(Default)]
    struct Fleet {
        runtime_commit: String,
        gateway_agent: String,
        node_agents: BTreeMap<String, String>,
        health: BTreeMap<String, Vec<&'static str>>,
        marker: String,
        built: bool,
        ran: Vec<String>,
        pauses: u32,
        stopped: Vec<String>,
        /// Guests whose start or stop fails.
        stuck: Vec<String>,
        /// The inner Gateway's NATS stays down.
        nats_down: bool,
        /// Guests the inner Incus holds no such guest for, guests in another state, and an inventory it cannot answer.
        absent: Vec<String>,
        odd: Vec<(String, &'static str)>,
        inventory_unreadable: bool,
        /// The fake clock: how long the build takes, and the time passed.
        build_takes: Duration,
        clock: Duration,
        start: Option<Instant>,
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
            } else {
                self.stopped.push(guest.into());
            }
            Ok(())
        }

        fn in_guest(&mut self, guest: &str, _secs: u64, argv: &[&str]) -> Result<String, String> {
            self.ran.push(format!("{guest}: {}", argv.join(" ")));
            match argv {
                ["cat", RUNTIME_VERSION] => Ok(format!("commit={}\n", self.runtime_commit)),
                ["readlink", _] => Ok("0123456789ab\n".into()),
                ["sha256sum", _] => {
                    let digest = if guest == "gateway" {
                        self.gateway_agent.clone()
                    } else {
                        self.node_agents[guest].clone()
                    };
                    Ok(format!("{digest}  {AGENT_BINARY}\n"))
                }
                ["curl", .., url] => {
                    if url.ends_with("/gateway/status") {
                        let nats = !self.nats_down;
                        return Ok(
                            json!({"data": {"database_ok": true, "nats_connected": nats}})
                                .to_string(),
                        );
                    }
                    let node = url.rsplit('/').next().unwrap().to_owned();
                    let queue = self.health.get_mut(&node).unwrap();
                    let health = if queue.len() > 1 {
                        queue.remove(0)
                    } else {
                        queue[0]
                    };
                    Ok(json!({"data": {"online": true, "health": health,
                        "roles": [{"role": "app-dev", "status": "active"}]}})
                    .to_string())
                }
                other => Err(format!("unexpected {other:?}")),
            }
        }

        fn outer(&mut self, _secs: u64, argv: &[&str]) -> Result<String, String> {
            self.ran.push(argv.join(" "));
            match argv {
                ["test", "-x", _] => Ok(String::new()),
                ["su", "-", "agent", "-c", _] => {
                    self.built = true;
                    self.clock += self.build_takes;
                    Ok(String::new())
                }
                [RUNTIME_REFRESH] => {
                    if self.built {
                        self.runtime_commit = "c2".into();
                    }
                    Ok(String::new())
                }
                [FLEET_TOOL, "agents"] => {
                    let wanted = self.gateway_agent.clone();
                    for agent in self.node_agents.values_mut() {
                        agent.clone_from(&wanted);
                    }
                    Ok(String::new())
                }
                [FLEET_TOOL, "converge" | "join"] => Ok(String::new()),
                ["cat", _] => Ok(self.marker.clone()),
                ["sh", "-c", _, "sh", _, value] => {
                    self.marker = format!("{value}\n");
                    Ok(String::new())
                }
                other => Err(format!("unexpected {other:?}")),
            }
        }

        fn pause(&mut self, wait: Duration) {
            self.pauses += 1;
            self.clock += wait;
        }

        fn now(&mut self) -> Instant {
            *self.start.get_or_insert_with(Instant::now) + self.clock
        }
    }

    fn fleet() -> NestedFleet {
        NestedFleet {
            api: "http://10.232.2.11:8080".into(),
            gateway: "gateway".into(),
            nodes: vec!["app-dev".into(), "app-prod".into()],
            inner_size: None,
            memory: None,
            swap: None,
        }
    }

    /// The #94 case: a new commit's agent went onto the nodes, but app-dev kept its old runtime until a converge.
    fn stale() -> Fleet {
        Fleet {
            runtime_commit: "c1".into(),
            gateway_agent: "new".into(),
            node_agents: [
                ("app-dev".into(), "old".into()),
                ("app-prod".into(), "new".into()),
            ]
            .into(),
            health: [
                ("app-dev".into(), vec!["drifted", "drifted", "healthy"]),
                ("app-prod".into(), vec!["healthy"]),
            ]
            .into(),
            marker: "0123456789ab:old\n".into(),
            stopped: vec!["app-prod".into()],
            ..Fleet::default()
        }
    }

    #[test]
    fn a_new_commit_is_built_published_converged_and_proved_before_the_record() {
        let mut sh = stale();
        let out = converge(
            &mut sh,
            &fleet(),
            "c2",
            "/var/lib/orbit/nested-fleet-converged",
        )
        .unwrap();
        assert_eq!(out["changed"], json!(["runtime", "agents"]));
        assert_eq!(out["converged"], true);
        assert_eq!(out["started"], json!(["app-prod"]));
        let at = |cmd: &str| sh.ran.iter().position(|r| r.starts_with(cmd)).expect(cmd);
        assert!(at("su - agent") < at(RUNTIME_REFRESH));
        assert!(at(RUNTIME_REFRESH) < at(&format!("{FLEET_TOOL} join")));
        assert!(at(&format!("{FLEET_TOOL} join")) < at(&format!("{FLEET_TOOL} agents")));
        assert!(at(&format!("{FLEET_TOOL} agents")) < at(&format!("{FLEET_TOOL} converge")));
        assert!(at(&format!("{FLEET_TOOL} converge")) < at("sh -c"));
        assert_eq!(
            sh.pauses, 2,
            "app-dev reported drifted twice after the converge"
        );
        assert_eq!(sh.marker, "0123456789ab:new\n");
    }

    #[test]
    fn a_node_that_stays_drifted_fails_the_phase_and_records_nothing() {
        let mut sh = stale();
        sh.health.insert("app-dev".into(), vec!["drifted"]);
        let err = converge(&mut sh, &fleet(), "c2", "/m").unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(
            err.message().contains("app-dev: health \"drifted\""),
            "{err}"
        );
        assert_eq!(sh.marker, "0123456789ab:old\n");
    }

    #[test]
    fn a_runtime_that_does_not_name_the_commit_after_the_publish_fails() {
        let mut sh = stale();
        let err = converge(&mut sh, &fleet(), "c3", "/m").unwrap_err();
        assert!(err.message().contains("build of c2, not c3"), "{err}");
        assert!(!sh.ran.iter().any(|r| r.ends_with("converge")));
    }

    /// A Gateway whose NATS stays down after the switch fails the phase before any join, agent or converge.
    #[test]
    fn a_gateway_without_nats_fails_before_the_fleet_tooling() {
        let mut sh = stale();
        sh.nats_down = true;
        let err = converge(&mut sh, &fleet(), "c2", "/m").unwrap_err();
        assert_eq!(err.code(), UNHEALTHY);
        assert!(err.message().contains("nats_connected false"), "{err}");
        assert!(!sh.ran.iter().any(|r| r.starts_with(FLEET_TOOL)));
        assert_eq!(sh.marker, "0123456789ab:old\n");
    }

    /// A build that uses the whole phase leaves no time to publish: the phase fails inside its bound.
    #[test]
    fn a_build_that_uses_the_phase_budget_fails_before_the_publish() {
        let mut sh = stale();
        sh.build_takes = Duration::from_secs(PHASE_SECONDS);
        let err = converge(&mut sh, &fleet(), "c2", "/m").unwrap_err();
        assert!(err.message().contains("used its"), "{err}");
        assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
    }

    /// A copy of a seed taken after the converge holds the record: same runtime and agent, nothing to converge.
    #[test]
    fn a_converged_fleet_is_proved_without_another_build_or_converge() {
        let mut sh = Fleet {
            runtime_commit: "c2".into(),
            gateway_agent: "new".into(),
            node_agents: [
                ("app-dev".into(), "new".into()),
                ("app-prod".into(), "new".into()),
            ]
            .into(),
            health: [
                ("app-dev".into(), vec!["healthy"]),
                ("app-prod".into(), vec!["healthy"]),
            ]
            .into(),
            marker: "0123456789ab:new\n".into(),
            ..Fleet::default()
        };
        let out = converge(&mut sh, &fleet(), "c2", "/m").unwrap();
        assert_eq!(out["converged"], false);
        assert!(
            !sh.ran
                .iter()
                .any(|r| r.starts_with("su ") || r.contains(FLEET_TOOL))
        );
    }

    /// A destroy of a partly provisioned Instance: a guest the inner Incus does not hold and a stopped one are skipped,
    /// the running ones stop, nodes before the Gateway. The strict paths still refuse the missing guest.
    #[test]
    fn a_teardown_stops_the_present_guests_and_skips_missing_and_stopped_ones() {
        let mut sh = Fleet {
            absent: vec!["app-prod".into()],
            ..Fleet::default()
        };
        let stopped = stop_for_teardown(&mut sh, &fleet()).unwrap();
        assert_eq!(stopped, ["gateway", "app-dev"]);
        assert_eq!(sh.ran, ["stop app-dev", "stop gateway"]);

        let mut stopped_already = Fleet {
            absent: vec!["app-prod".into()],
            stopped: vec!["app-dev".into(), "gateway".into()],
            ..Fleet::default()
        };
        assert!(
            stop_for_teardown(&mut stopped_already, &fleet())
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
        let err = converge(&mut strict, &fleet(), "c1", "/m").unwrap_err();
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
        let err = stop_for_teardown(&mut unreadable, &fleet()).unwrap_err();
        assert!(err.message().contains("inventory is unknown"), "{err}");
        assert!(unreadable.ran.is_empty());

        let mut frozen = Fleet {
            odd: vec![("app-dev".into(), "Frozen")],
            ..Fleet::default()
        };
        let err = stop_for_teardown(&mut frozen, &fleet()).unwrap_err();
        assert!(err.message().contains("app-dev is Frozen"), "{err}");
        assert!(frozen.ran.is_empty(), "nothing stopped before the refusal");

        let mut stuck = Fleet {
            absent: vec!["app-dev".into()],
            stuck: vec!["gateway".into()],
            ..Fleet::default()
        };
        let err = stop_for_teardown(&mut stuck, &fleet()).unwrap_err();
        assert!(err.message().contains("stop gateway"), "{err}");
        assert_eq!(
            stuck.ran,
            ["stop app-prod", "stop gateway", "start app-prod"]
        );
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
                "stop app-prod",
                "stop app-dev",
                "stop gateway",
                "start app-prod",
                "start app-dev"
            ]
        );

        let mut sh = Fleet::default();
        let stopped = stop(&mut sh, &fleet()).unwrap();
        assert_eq!(
            stopped,
            ["gateway", "app-dev", "app-prod"],
            "the Gateway starts first"
        );
        sh.stuck = vec!["app-dev".into()];
        let err = start(&mut sh, &stopped).unwrap_err();
        assert!(err.message().contains("app-dev"), "{err}");
        assert_eq!(
            sh.stopped,
            ["app-dev"],
            "the others started although app-dev did not"
        );
    }

    #[test]
    fn node_problems_name_offline_roles_health_and_agent() {
        let node = |online: bool, status: &str, health: &str| json!({"data": {"online": online, "health": health, "roles": [{"role": "app-dev", "status": status}]}});
        assert_eq!(
            node_problem(&node(false, "active", "healthy"), true).unwrap(),
            "offline"
        );
        assert_eq!(
            node_problem(&node(true, "failed", "healthy"), true).unwrap(),
            "roles app-dev=failed"
        );
        assert!(
            node_problem(&node(true, "active", "unverified"), true)
                .unwrap()
                .contains("unverified")
        );
        assert!(node_problem(&node(true, "active", "healthy"), false).is_some());
        assert!(node_problem(&node(true, "active", "healthy"), true).is_none());
        assert_eq!(version_commit("built=x\ncommit=abc\n"), Some("abc"));
    }
}
