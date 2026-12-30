//! Cheap, read-only checks of a role's [`Step`]s: the digest of a plan, and which installed
//! steps drifted. The observer reports them; `node.converge` uses them to skip a role whose
//! steps did not change and are still in place.
//!
//! The rule is Orbit's phase skip (`docs/reference/node-provisioning.md`, "Skip a phase whose
//! input did not change"): a role whose plan digest equals the digest of its last successful
//! apply does not run. Orbit then reads drift only in its end check; here the same read runs in
//! the observer, so drift also makes a role run again.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use orbit_agent_database::server as database_server;
use sha2::{Digest, Sha256};

use super::{Owned, Step, runner};
use crate::executor::accounts;
#[cfg(test)]
use crate::executor::roles;

/// The SHA-256 of a role's plan: every step with its content and pins. Planning is pure
/// and reads only the agent's settings, so the same code and settings give the same digest. The
/// digest stays on the node (in the role mark); the observer reports only keyed digests.
pub fn plan_digest(steps: &[Step]) -> String {
    hex(&Sha256::digest(format!("{steps:?}").as_bytes()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the drift check reads from Incus for one Instance bridge.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BridgeFact {
    /// The bridge's `ipv4.address` (for example `10.253.2.1/24`), when present.
    pub address: Option<String>,
    /// Whether `raw.dnsmasq` is set to `port=0` (disabling dnsmasq DNS on port 53).
    pub dnsmasq_disabled: bool,
}

/// What the drift check reads from Incus for one Incus profile.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProfileFact {
    /// Profile configuration keys and values.
    pub config: BTreeMap<String, String>,
    /// Profile devices by device name.
    pub devices: BTreeMap<String, BTreeMap<String, String>>,
}

/// What the drift check reads once for all roles: installed packages, unit states, and Instance
/// bridges.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// Packages dpkg lists as installed.
    pub packages: BTreeSet<String>,
    /// The units every `Service` and `InstanceHost` egress step names, by `Id`.
    pub units: BTreeMap<String, Unit>,
    /// Instance bridges read from Incus, by bridge name.
    pub bridges: BTreeMap<String, BridgeFact>,
    /// Project default profiles read from Incus, by project name.
    pub profiles: BTreeMap<String, ProfileFact>,
    /// Production project `prepare` profiles read from Incus, by project name.
    pub prepare_profiles: BTreeMap<String, ProfileFact>,
    /// Whether each development project's host/pool supports idmapped mounts for `<prefix>-pkg-cache`.
    pub dev_pkg_cache_supported: BTreeMap<String, bool>,
    /// Development containers app-dev could not pin, with the problem, by project and container
    /// ([`super::instances::recorded_problems`]).
    pub address_problems: BTreeMap<String, BTreeMap<String, String>>,
    pub deferred_maintenance: BTreeMap<String, BTreeMap<String, String>>,
    /// The `limits.cpu` of each nested-fleet container by nested project and name
    /// ([`super::instances::read_cpu_limits`]); `None` for a project Incus did not list.
    pub nested_cpu_limits: BTreeMap<String, Option<BTreeMap<String, Option<String>>>>,
    /// The production containers whose NIC still carries the development guard ACL, by project
    /// ([`super::instances::read_shared_guards`]); `None` for a project Incus did not list.
    pub shared_guards: BTreeMap<String, Option<Vec<String>>>,
    /// The `limits.cpu` a nested-fleet container gets on this node; `None` when its CPU count could not be read.
    pub nested_cpus: Option<String>,
    /// The containers of the active database servers of each `DatabaseServersRunning` step's prefix
    /// ([`database_server::server_containers`]): whether each runs, by slug. Empty while no file names the active
    /// servers; `None` when the file or Docker could not be read.
    pub database_servers: BTreeMap<String, Option<BTreeMap<String, bool>>>,
    /// The clocks when the units were read, to compare file times with start times.
    pub clock: Clock,
    /// Whether host swap is active on a non-nested `app-prod` node (`None` when nested or unchecked).
    pub swap_active: Option<bool>,
}

/// What `systemctl show` says about one unit.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Unit {
    /// Enabled (or static) and active.
    pub running: bool,
    /// systemd holds an older copy of the unit file than the one on disk (`NeedDaemonReload`).
    pub need_reload: bool,
    /// When the main process started, in microseconds of `CLOCK_MONOTONIC`
    /// (`ExecMainStartTimestampMonotonic`); 0 when systemd knows none.
    pub started_us: u64,
    /// Main process ID (`MainPID`), when systemd reports a live main process.
    pub main_pid: Option<u32>,
}

/// The monotonic and wall clocks read at one moment, in microseconds. A file's change time is
/// wall time and a unit's start time is monotonic; this pair converts one into the other, as
/// Orbit's worker token renewal compares `ExecMainStartTimestampMonotonic` with a file's time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub monotonic_us: i128,
    pub realtime_us: i128,
}

impl Clock {
    pub fn now() -> Self {
        let read = |id| {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: ts is a valid, writable timespec; clock_gettime only writes it.
            unsafe { libc::clock_gettime(id, &mut ts) };
            i128::from(ts.tv_sec) * 1_000_000 + i128::from(ts.tv_nsec) / 1_000
        };
        Self {
            monotonic_us: read(libc::CLOCK_MONOTONIC),
            realtime_us: read(libc::CLOCK_REALTIME),
        }
    }

    /// A wall time in microseconds as `CLOCK_MONOTONIC` microseconds.
    fn monotonic(&self, realtime_us: i128) -> i128 {
        self.monotonic_us - (self.realtime_us - realtime_us)
    }
}

impl Facts {
    /// Reads the units every `Service` and `InstanceHost` step in `plans` names with one
    /// `systemctl show` call, plus each `InstanceHost`'s bridge configuration. `packages` comes
    /// from the caller, which reads dpkg's status once for the Tool versions too.
    pub fn read(packages: BTreeSet<String>, plans: &[&[Step]]) -> Self {
        let mut units: BTreeSet<&str> = BTreeSet::new();
        let mut bridge_names: BTreeSet<&str> = BTreeSet::new();
        let mut projects: BTreeSet<&str> = BTreeSet::new();
        let mut prod_projects: BTreeSet<&str> = BTreeSet::new();
        let mut prod_guards: BTreeMap<&str, String> = BTreeMap::new();
        let mut dev_pools: BTreeMap<&str, &str> = BTreeMap::new();
        let mut address_problems: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut deferred_maintenance = BTreeMap::new();
        let mut nested_projects: BTreeSet<&str> = BTreeSet::new();
        let mut database_prefixes: BTreeMap<&str, &str> = BTreeMap::new();
        for step in plans.iter().flat_map(|steps| steps.iter()) {
            match step {
                Step::Service { unit, .. } => {
                    units.insert(unit.as_str());
                }
                Step::NatsBroker(_) => {
                    units.insert(super::nats::UNIT);
                }
                Step::DatabaseServersRunning { prefix, active } => {
                    database_prefixes.insert(prefix.as_str(), active.as_str());
                }
                Step::InstanceHost(host) => {
                    units.insert(host.egress.unit.as_str());
                    bridge_names.insert(host.bridge.as_str());
                    projects.insert(host.project.as_str());
                    if host.isolated {
                        dev_pools.insert(host.project.as_str(), host.pool.as_str());
                    } else {
                        prod_projects.insert(host.project.as_str());
                        prod_guards.insert(host.project.as_str(), host.development_guard());
                    }
                    nested_projects.extend(host.nested_project.as_deref());
                    for project in std::iter::once(&host.project).chain(&host.nested_project) {
                        use super::instances::recorded_problems;
                        address_problems.insert(
                            project.clone(),
                            recorded_problems(&host.address_problems, project),
                        );
                        if host.isolated {
                            let root = super::deferred_maintenance(&host.address_problems);
                            let mut pending = recorded_problems(&root, project);
                            pending.extend(recorded_problems(root.join("conn"), project));
                            deferred_maintenance.insert(project.clone(), pending);
                        }
                    }
                }
                _ => {}
            }
        }
        let bridges = bridge_names
            .into_iter()
            .filter_map(|name| read_bridge(name).map(|fact| (name.to_owned(), fact)))
            .collect();
        let profiles = projects
            .into_iter()
            .filter_map(|project| {
                read_profile(project, "default").map(|prof| (project.to_owned(), prof))
            })
            .collect();
        let has_prod = !prod_projects.is_empty();
        let prepare_profiles = prod_projects
            .into_iter()
            .filter_map(|project| {
                read_profile(project, super::instances::PREPARE_PROFILE)
                    .map(|prof| (project.to_owned(), prof))
            })
            .collect();
        let local = orbit_incus::Local::default();
        let nested_cpu_limits = nested_projects
            .into_iter()
            .map(|project| {
                let limits = super::instances::read_cpu_limits(&local, project)
                    .map_err(|error| tracing::warn!(project, %error, "read nested CPU limits"))
                    .ok();
                (project.to_owned(), limits)
            })
            .collect();
        let shared_guards = prod_guards
            .into_iter()
            .map(|(project, guard)| {
                let names = super::instances::read_shared_guards(&local, project, &guard)
                    .map_err(|error| tracing::warn!(project, %error, "read container guards"))
                    .ok();
                (project.to_owned(), names)
            })
            .collect();
        let nested = super::instances::in_container();
        let dev_pkg_cache_supported = dev_pools
            .into_iter()
            .filter_map(|(project, pool)| {
                match super::instances::dev_pkg_cache_supported(&local, nested, pool) {
                    Ok(supported) => Some((project.to_owned(), supported)),
                    Err(error) => {
                        tracing::warn!(project, pool, %error, "read dev package cache support");
                        None
                    }
                }
            })
            .collect();
        let mut database_servers = BTreeMap::new();
        for (prefix, active) in database_prefixes {
            let running = database_server::read_active(active)
                .map(Option::unwrap_or_default)
                .and_then(|active| {
                    database_server::server_containers(&database_server::Docker, prefix, &active)
                })
                .map_err(|error| tracing::warn!(%error, "read the database server containers"))
                .ok()
                .map(|servers| {
                    servers
                        .into_iter()
                        .map(|(slug, c)| (slug, c.running))
                        .collect()
                });
            database_servers.insert(prefix.to_owned(), running);
        }
        let swap_active = super::instances::swap_check_state_with(
            nested,
            has_prod,
            || super::instances::has_active_swap(Path::new("/proc/swaps")),
            super::instances::zram_module_available,
        );
        Self {
            packages,
            units: read_units(&units.into_iter().collect::<Vec<_>>()),
            database_servers,
            bridges,
            profiles,
            prepare_profiles,
            dev_pkg_cache_supported,
            address_problems,
            deferred_maintenance,
            nested_cpu_limits,
            shared_guards,
            nested_cpus: crate::executor::instance::host_nested_cpus().ok(),
            clock: Clock::now(),
            swap_active,
        }
    }
}

fn read_profile(project: &str, name: &str) -> Option<ProfileFact> {
    match orbit_incus::profile_read(&orbit_incus::ProfileQuery {
        project: project.into(),
        name: name.into(),
        timeout_ms: 5_000,
        socket: None,
    })
    .ok()?
    {
        orbit_incus::ProfileRead::Present {
            config, devices, ..
        } => Some(ProfileFact { config, devices }),
        _ => None,
    }
}

fn read_bridge(bridge: &str) -> Option<BridgeFact> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let path = format!("/1.0/networks/{bridge}?project=default");
    #[derive(serde::Deserialize)]
    struct Network {
        config: BTreeMap<String, String>,
    }
    let mut network: Network = orbit_incus::Local::default().query(&path, deadline).ok()?;
    let address = network.config.remove("ipv4.address");
    let dnsmasq_disabled = network.config.get("raw.dnsmasq").map(String::as_str) == Some("port=0");
    Some(BridgeFact {
        address,
        dnsmasq_disabled,
    })
}

/// The unit file a `Service` step's unit runs from, when a role writes it.
pub fn unit_file(unit: &str) -> String {
    format!("/etc/systemd/system/{unit}")
}

/// The paths whose change asks a running `unit` to restart: its unit file and `restart_when`.
pub fn restart_paths(unit: &str, restart_when: &[String]) -> Vec<String> {
    let mut paths = vec![unit_file(unit)];
    paths.extend(restart_when.iter().cloned());
    paths
}

/// Whether a running unit serves older code or settings than the node holds: systemd holds an
/// older unit file, or one of `paths` (its unit file, binary, runtime link or start-time settings)
/// changed after its main process started. A missing path counts as unchanged, and so does every
/// path of a unit with no known start. Links are read as links: a flipped `current` counts, not
/// the age of what it points at.
pub fn stale(unit: &Unit, paths: &[String], clock: &Clock) -> bool {
    if unit.need_reload {
        return true;
    }
    if unit.started_us == 0 {
        return false;
    }
    let started = i128::from(unit.started_us);
    paths
        .iter()
        .any(|path| modified_us(path).is_some_and(|changed| clock.monotonic(changed) > started))
}

/// Whether a running egress proxy unit is stale: its unit file changed or needs reload, or its
/// running executable does not match the binary `<agent_folder>/current/bin/orbit-agent` resolves
/// to now. Comparing the actual running binary avoids false drift after a rolled-back agent swap
/// that flipped `current` away and back while the proxy kept serving the previous binary, and
/// catches any real binary drift even across clock skew. Falls back to `current` link mtime when
/// the proxy's `MainPID` or `/proc/<pid>/exe` is unavailable.
pub fn proxy_stale(
    unit: &Unit,
    unit_file: &str,
    current_link: &str,
    binary: &str,
    clock: &Clock,
) -> bool {
    proxy_stale_with(unit, unit_file, current_link, binary, clock, |pid| {
        fs::read_link(format!("/proc/{pid}/exe")).ok()
    })
}

pub(crate) fn proxy_stale_with(
    unit: &Unit,
    unit_file: &str,
    current_link: &str,
    binary: &str,
    clock: &Clock,
    read_exe: impl FnOnce(u32) -> Option<std::path::PathBuf>,
) -> bool {
    if stale(unit, &[unit_file.to_owned()], clock) {
        return true;
    }
    if let Some(pid) = unit.main_pid
        && let Some(actual_exe) = read_exe(pid)
        && let Ok(expected_exe) = fs::canonicalize(binary)
    {
        return actual_exe != expected_exe;
    }
    stale(unit, &[current_link.to_owned()], clock)
}

/// A path's modification time in wall-clock microseconds, without following a link.
fn modified_us(path: &str) -> Option<i128> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(i128::from(meta.mtime()) * 1_000_000 + i128::from(meta.mtime_nsec()) / 1_000)
}

/// One unit's state now, or `None` when `systemctl show` cannot read it.
pub fn read_unit(unit: &str) -> Option<Unit> {
    read_units(&[unit]).remove(unit)
}

const SHOW: &str = "--property=Id,UnitFileState,ActiveState,NeedDaemonReload,ExecMainStartTimestampMonotonic,MainPID";

/// What `systemctl show` reports for `units`.
fn read_units(units: &[&str]) -> BTreeMap<String, Unit> {
    read_units_with_timeout(units, std::time::Duration::from_secs(30))
}

pub(super) fn read_unit_with_timeout(unit: &str, timeout: std::time::Duration) -> Option<Unit> {
    read_units_with_timeout(&[unit], timeout).remove(unit)
}

fn read_units_with_timeout(units: &[&str], timeout: std::time::Duration) -> BTreeMap<String, Unit> {
    if units.is_empty() {
        return BTreeMap::new();
    }
    let mut command = orbit_command::BoundedCommand::new("systemctl", timeout);
    command
        .args(["show", SHOW, "--"])
        .args(units)
        .discard_stderr()
        .on_overflow(orbit_command::Overflow::Kill);
    match command.run() {
        Ok(out) => parse_show(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => BTreeMap::new(),
    }
}

/// Parses `systemctl show` output: one block of `Key=value` lines per unit, blank-line separated.
fn parse_show(text: &str) -> BTreeMap<String, Unit> {
    text.split("\n\n")
        .filter_map(|block| {
            let fields: BTreeMap<&str, &str> =
                block.lines().filter_map(|l| l.split_once('=')).collect();
            let id = fields.get("Id").filter(|id| !id.is_empty())?;
            let enabled = matches!(
                fields.get("UnitFileState").copied(),
                Some("enabled" | "enabled-runtime" | "static" | "alias")
            );
            let active = fields.get("ActiveState").copied() == Some("active");
            let unit = Unit {
                running: enabled && active,
                need_reload: fields.get("NeedDaemonReload").copied() == Some("yes"),
                started_us: fields
                    .get("ExecMainStartTimestampMonotonic")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
                main_pid: fields
                    .get("MainPID")
                    .and_then(|v| v.parse().ok())
                    .filter(|pid| *pid > 0),
            };
            Some((id.to_string(), unit))
        })
        .collect()
}

/// The paths whose status change time tells the observer to read the node again: every file,
/// folder and link a plan writes (including the Instance host's egress proxy unit file).
pub fn watched_paths(steps: &[Step]) -> Vec<String> {
    steps
        .iter()
        .flat_map(|step| match step {
            Step::Dir(o)
            | Step::File { owned: o, .. }
            | Step::KeyFile { owned: o, .. }
            | Step::DropIn { owned: o, .. }
            | Step::Sysctl { owned: o, .. } => {
                vec![o.path.clone()]
            }
            Step::Link { path, .. } => vec![path.clone()],
            Step::InstanceHost(host) => host.egress.restart_paths("/etc/systemd/system"),
            Step::NatsBroker(b) => vec![b.paths.config.clone(), b.paths.unit_file.clone()],
            _ => Vec::new(),
        })
        .collect()
}

/// The steps of an applied plan whose result is no longer in place, by description. Downloads,
/// runtime and Caddy installs, container hosts, the image build and waits are not read: their result is
/// covered by the plan digest of the last apply. A secret file is checked for presence, owner and mode
/// only; its content is never read.
pub fn drift(steps: &[Step], facts: &Facts) -> Vec<String> {
    steps
        .iter()
        .flat_map(|step| match step {
            Step::InstanceHost(host) => {
                instance_host_drift(host, facts, "/etc/systemd/system", "root", "root")
            }
            Step::DatabaseServersRunning { prefix, .. } => database_servers_drift(prefix, facts),
            other if !in_place(other, facts) => vec![runner::describe(other)],
            _ => Vec::new(),
        })
        .collect()
}

/// Each active database server under `prefix` whose container is down, as `database server <slug> container running`;
/// one item when the active servers or Docker could not be read.
fn database_servers_drift(prefix: &str, facts: &Facts) -> Vec<String> {
    match facts.database_servers.get(prefix) {
        Some(Some(servers)) => servers
            .iter()
            .filter(|(_, running)| !**running)
            .map(|(slug, _)| format!("database server {slug} container running"))
            .collect(),
        _ => vec!["database server containers".into()],
    }
}

fn instance_host_drift(
    host: &super::instances::Host,
    facts: &Facts,
    unit_dir: &str,
    owner_user: &str,
    owner_group: &str,
) -> Vec<String> {
    let mut drifted = Vec::new();
    for project in std::iter::once(&host.project).chain(&host.nested_project) {
        if let Some(problems) = facts.address_problems.get(project) {
            drifted.extend(
                problems
                    .values()
                    .map(|problem| format!("container address: {problem}")),
            );
        }
        if let Some(pending) = facts.deferred_maintenance.get(project) {
            drifted.extend(pending.values().cloned());
        }
    }
    if let Some(project) = &host.nested_project {
        match (facts.nested_cpu_limits.get(project), &facts.nested_cpus) {
            (Some(Some(limits)), Some(cpus)) => drifted.extend(
                limits
                    .iter()
                    .filter(|(_, limit)| limit.as_ref() != Some(cpus))
                    .map(|(name, _)| format!("container limits.cpu: {project}/{name}")),
            ),
            // What cannot be read is not in place, as for a bridge.
            _ => drifted.push(format!("container limits.cpu: {project}")),
        }
    }
    if !host.isolated {
        match facts.shared_guards.get(&host.project) {
            Some(Some(names)) => drifted.extend(
                names
                    .iter()
                    .map(|name| format!("container guard: {}/{name}", host.project)),
            ),
            _ => drifted.push(format!("container guard: {}", host.project)),
        }
    }
    let bridge = facts.bridges.get(&host.bridge);
    let address = bridge.and_then(|b| b.address.as_deref());
    match (bridge, address) {
        (Some(b), Some(_)) => {
            if !b.dnsmasq_disabled {
                drifted.push(format!("bridge {} dnsmasq", host.bridge));
            }
        }
        _ => drifted.push(format!("bridge {}", host.bridge)),
    }

    let proxy_unit_path = format!("{unit_dir}/{}", host.egress.unit);
    if !facts.units.get(&host.egress.unit).is_some_and(|u| {
        u.running
            && !proxy_stale(
                u,
                &proxy_unit_path,
                &host.egress.current,
                &host.egress.binary,
                &facts.clock,
            )
    }) {
        drifted.push(format!("service {}", host.egress.unit));
    }

    let check_file = |path: &str, expected: &str| {
        let owned = Owned::new(path, owner_user, owner_group, 0o644);
        fs::read(path).is_ok_and(|have| have == expected.as_bytes()) && owned_as(&owned)
    };

    if let Some(address) = address
        && let Some(gateway) = address.split('/').next()
        && let Ok(cidr) = super::instances::network_cidr(address)
    {
        if !check_file(
            &proxy_unit_path,
            &super::egress::render_proxy_unit(&host.egress, gateway, &cidr),
        ) {
            drifted.push(format!("file {proxy_unit_path}"));
        }
        let socket_path = format!("{unit_dir}/{}.socket", host.egress.user);
        if !check_file(
            &socket_path,
            &super::egress::render_socket_unit(&host.egress, gateway),
        ) {
            drifted.push(format!("file {socket_path}"));
        }
        let want_no_proxy = super::egress::no_proxy(gateway);
        let want_dev_pkg_cache = if host.isolated {
            facts.dev_pkg_cache_supported.get(&host.project).copied()
        } else {
            Some(false)
        };
        let expected_pkg_cache = BTreeMap::from([
            ("type".to_owned(), "disk".to_owned()),
            ("pool".to_owned(), host.pool.clone()),
            ("source".to_owned(), host.pkg_cache_volume.clone()),
            (
                "path".to_owned(),
                super::instances::PKG_CACHE_MOUNT.to_owned(),
            ),
        ]);
        let profile_ok = facts.profiles.get(&host.project).is_some_and(|prof| {
            let proxy_ok = prof.config.get("environment.NO_PROXY").map(String::as_str)
                == Some(want_no_proxy.as_str())
                && prof.config.get("environment.no_proxy").map(String::as_str)
                    == Some(want_no_proxy.as_str());
            let cache_ok = match want_dev_pkg_cache {
                Some(true) => {
                    prof.devices.get(super::instances::PKG_CACHE_DEVICE)
                        == Some(&expected_pkg_cache)
                        && super::instances::PKG_CACHE_ENV.iter().all(|(key, value)| {
                            prof.config
                                .get(&format!("environment.{key}"))
                                .map(String::as_str)
                                == Some(*value)
                        })
                }
                Some(false) => {
                    !prof
                        .devices
                        .contains_key(super::instances::PKG_CACHE_DEVICE)
                        && super::instances::PKG_CACHE_ENV.iter().all(|(key, _)| {
                            !prof.config.contains_key(&format!("environment.{key}"))
                        })
                }
                None => true,
            };
            // Every container, development and production, mounts the runtime folder read-only without an idmap.
            let runtime_ok = prof.devices.get(super::instances::RUNTIME_DEVICE)
                == Some(&super::instances::runtime_device(&host.runtime));
            proxy_ok && cache_ok && runtime_ok
        });
        if !profile_ok {
            drifted.push(format!("profile {}/default", host.project));
        }
        if !host.isolated {
            let prepare_ok = facts
                .prepare_profiles
                .get(&host.project)
                .is_some_and(|prof| {
                    prof.devices.get(super::instances::PKG_CACHE_DEVICE)
                        == Some(&expected_pkg_cache)
                });
            if !prepare_ok {
                drifted.push(format!(
                    "profile {}/{}",
                    host.project,
                    super::instances::PREPARE_PROFILE
                ));
            }
        }
    }

    if !host.isolated && facts.swap_active == Some(false) {
        drifted.push("zram swap".into());
    }

    drifted
}

fn in_place(step: &Step, facts: &Facts) -> bool {
    match step {
        Step::Packages(names) => names
            .iter()
            .all(|entry| entry.split('|').any(|p| facts.packages.contains(p))),
        Step::User { name, .. } => accounts::uid(name).is_ok(),
        Step::Dir(o) => Path::new(&o.path).is_dir() && owned_as(o),
        Step::File { owned, content, .. } => {
            fs::read(&owned.path).is_ok_and(|have| have == content.as_bytes()) && owned_as(owned)
        }
        Step::KeyFile { owned, content } => {
            fs::read(&owned.path).is_ok_and(|have| have == content.0.as_bytes()) && owned_as(owned)
        }
        Step::DropIn { owned, content } => {
            fs::read(&owned.path).is_ok_and(|have| have == content.as_bytes()) && owned_as(owned)
        }
        Step::Sysctl { owned, key, value } => {
            fs::read(&owned.path)
                .is_ok_and(|have| have == runner::sysctl_line(key, value).as_bytes())
                && owned_as(owned)
                && runner::sysctl_live(key).as_deref() == Some(value.as_str())
        }
        Step::Link { path, target } => fs::read_link(path).is_ok_and(|t| t == Path::new(target)),
        Step::Service {
            unit, restart_when, ..
        } => facts.units.get(unit).is_some_and(|u| {
            u.running && !stale(u, &restart_paths(unit, restart_when), &facts.clock)
        }),
        Step::RemoveUnit { unit } => !Path::new(&format!("/etc/systemd/system/{unit}")).exists(),
        Step::Remove { path } => fs::symlink_metadata(path).is_err(),
        Step::ClearFolder { path } => {
            fs::read_dir(path).map_or(true, |mut entries| entries.next().is_none())
        }
        Step::RemoveUser { name } => accounts::uid(name).is_err(),
        Step::Release {
            prefix,
            package,
            version,
            artifact,
            source,
        } => release_in_place(
            Path::new("/"),
            prefix,
            package,
            version,
            artifact.sha256,
            source,
        ),
        // A node that got another WireGuard address binds Mailpit again.
        Step::MailpitBind(bind) => {
            owned_as(&bind.file)
                && bind.target().is_ok_and(|smtp| {
                    fs::read(&bind.file.path).is_ok_and(|have| {
                        have == super::mailpit::environment(bind, smtp).as_bytes()
                    })
                })
        }
        Step::ReverbContainer(r) => super::websocket::in_place(r),
        // Creation and wake consume this small archive directly from the cache.
        Step::Fetch { url, sha256, dest } if url == super::pins::PHP_DATA_BRIDGE.url => {
            orbit_agent_tools::agent_install::runtime::sha256_file(Path::new(dest))
                .is_ok_and(|found| found == *sha256)
        }
        Step::RuntimeAgentCli {
            root,
            cli,
            version,
            archive,
        } => orbit_agent::provider_cli::installed(Path::new(root), *cli, version, &archive.sha256),
        Step::RuntimeConnServer { root, id, .. } => {
            super::runtime::conn_server_installed(Path::new(root), id)
        }
        // The plan digest covers the config and binary; the broker must still run.
        Step::NatsBroker(_) => facts
            .units
            .get(super::nats::UNIT)
            .is_some_and(|u| u.running),
        // OS check, downloads, runtime and Caddy installs, container hosts, image build, database removal,
        // stock units and waits
        // are not read: the plan digest of the last apply covers them.
        Step::OsRelease { .. }
        | Step::DisableStockUnit { .. }
        | Step::Fetch { .. }
        | Step::FetchConnServer { .. }
        | Step::RuntimeRelease { .. }
        | Step::RuntimeTool(_)
        | Step::CaddyBinary { .. }
        | Step::RuntimePrune { .. }
        | Step::CaddyPrune { .. }
        | Step::IncusInstall { .. }
        | Step::InstanceHostFree(_)
        | Step::InstanceHostRemove(_)
        | Step::InstanceHost(_)
        | Step::InstanceImage(_)
        | Step::DatabaseRemove { .. }
        | Step::RemoveReverb(_)
        | Step::Caddy(_)
        | Step::MailpitAnswers(_)
        | Step::WaitHttp { .. } => true,
        // Read once for all roles into [`Facts`]; [`drift`] names each server whose container is down.
        Step::DatabaseServersRunning { prefix, .. } => facts
            .database_servers
            .get(prefix)
            .is_some_and(|read| read.as_ref().is_some_and(|s| s.values().all(|r| *r))),
    }
}

/// Whether the release Tool's link points at a version folder of the Tool that holds the pinned version and tarball.
fn release_in_place(
    root: &Path,
    prefix: &str,
    package: &str,
    version: &str,
    sha256: &str,
    source: &str,
) -> bool {
    let tools = root.join("opt").join(prefix).join("tools");
    let binary = Path::new(source).file_name().unwrap_or_default();
    let Ok(target) = fs::read_link(tools.join("bin").join(binary)) else {
        return false;
    };
    let Some(folder) = target
        .strip_prefix(tools.join(package))
        .ok()
        .and_then(|rest| rest.components().next())
        .map(|c| tools.join(package).join(c))
    else {
        return false;
    };
    let marker = |name: &str| fs::read_to_string(folder.join(name)).map(|t| t.trim().to_owned());
    target.is_file()
        && marker(".orbit-version").is_ok_and(|v| v == version)
        && marker(".orbit-sha256").is_ok_and(|v| v == sha256)
}

/// Whether the path exists with the owner, group and mode the step sets.
fn owned_as(o: &Owned) -> bool {
    let Ok(meta) = fs::symlink_metadata(&o.path) else {
        return false;
    };
    matches!((accounts::uid(&o.owner), crate::executor::group_id(&o.group)), (Ok(uid), Ok(gid))
        if meta.uid() == uid && meta.gid() == gid && meta.mode() & 0o7777 == o.mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The current user and group names, so owner checks pass without root.
    fn me() -> (String, String) {
        // SAFETY: getuid and getgid cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        (
            accounts::user_name(uid).unwrap().expect("my user"),
            accounts::group_name(gid).unwrap().expect("my group"),
        )
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-check-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A server container that is down drifts the database role, so `node.converge` starts it again; an unreadable
    /// Docker drifts it too.
    #[test]
    fn drift_names_each_database_server_container_that_is_down() {
        let step = Step::DatabaseServersRunning {
            prefix: "orbit-alt".into(),
            active: "/nonexistent/database-servers.json".into(),
        };
        let facts = |servers: Option<&[(&str, bool)]>| Facts {
            database_servers: BTreeMap::from([(
                "orbit-alt".into(),
                servers.map(|s| s.iter().map(|(slug, up)| ((*slug).into(), *up)).collect()),
            )]),
            ..Facts::default()
        };
        let steps = std::slice::from_ref(&step);
        assert!(drift(steps, &facts(Some(&[("pg", true), ("vk", true)]))).is_empty());
        assert!(drift(steps, &facts(Some(&[]))).is_empty());
        assert_eq!(
            drift(steps, &facts(Some(&[("pg", false), ("vk", true)]))),
            vec!["database server pg container running".to_owned()]
        );
        assert_eq!(
            drift(steps, &facts(None)),
            vec!["database server containers".to_owned()]
        );
        assert!(!in_place(&step, &facts(Some(&[("pg", false)]))));
        assert!(in_place(&step, &facts(Some(&[("pg", true)]))));
    }

    #[test]
    fn drift_reads_a_drop_in_and_a_sysctl_file() {
        let dir = temp("dropin-sysctl");
        let (user, group) = me();
        let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let owned = |name: &str| Owned::new(path(name), &user, &group, 0o644);
        let dropin = Step::DropIn {
            owned: owned("docker.conf"),
            content: "[Unit]\nWants=incus.service\n".into(),
        };
        // A setting every Linux kernel has, with the value it has now: only the file decides.
        let live = super::runner::sysctl_live("kernel.ostype").unwrap();
        let sysctl = Step::Sysctl {
            owned: owned("60-x.conf"),
            key: "kernel.ostype".into(),
            value: live.clone(),
        };
        let steps = vec![dropin, sysctl];
        assert_eq!(
            drift(&steps, &Facts::default()),
            vec![
                format!("drop-in {}", path("docker.conf")),
                format!("sysctl kernel.ostype = {live} in {}", path("60-x.conf")),
            ]
        );
        fs::write(path("docker.conf"), "[Unit]\nWants=incus.service\n").unwrap();
        fs::write(path("60-x.conf"), format!("kernel.ostype = {live}\n")).unwrap();
        for p in ["docker.conf", "60-x.conf"] {
            fs::set_permissions(path(p), fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(drift(&steps, &Facts::default()).is_empty());
        // The file holds the setting, but the running kernel has another value.
        let other = Step::Sysctl {
            owned: owned("60-y.conf"),
            key: "kernel.ostype".into(),
            value: "Other".into(),
        };
        fs::write(path("60-y.conf"), "kernel.ostype = Other\n").unwrap();
        fs::set_permissions(path("60-y.conf"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            drift(std::slice::from_ref(&other), &Facts::default()).len(),
            1
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn php_bridge_cache_drift_rechecks_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive");
        let step = Step::Fetch {
            url: roles::pins::PHP_DATA_BRIDGE.url.into(),
            sha256: hex(&Sha256::digest(b"verified")),
            dest: path.display().to_string(),
        };
        let matches = || in_place(&step, &Facts::default());
        assert!(!matches());
        fs::write(&path, "verified").unwrap();
        assert!(matches());
        fs::write(&path, "corrupt").unwrap();
        assert!(!matches());
    }

    #[test]
    fn plan_digest_changes_with_any_step_content() {
        let file = |content: &str| Step::File {
            owned: Owned::root("/etc/x", 0o644),
            content: content.into(),
            check: None,
        };
        let a = plan_digest(&[file("a")]);
        assert_eq!(a, plan_digest(&[file("a")]));
        assert_ne!(a, plan_digest(&[file("b")]));
        assert_ne!(a, plan_digest(&[file("a"), file("a")]));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn drift_reads_files_links_dirs_packages_and_units() {
        let dir = temp("drift");
        let (user, group) = me();
        let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let owned = |name: &str, mode: u32| Owned::new(path(name), &user, &group, mode);
        fs::write(path("conf"), "v1").unwrap();
        fs::set_permissions(path("conf"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::create_dir(path("d")).unwrap();
        fs::set_permissions(path("d"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("v1", path("current")).unwrap();

        let steps = vec![
            Step::Packages(vec!["curl".into(), "docker.io|docker-ce".into()]),
            Step::Dir(owned("d", 0o755)),
            Step::File {
                owned: owned("conf", 0o644),
                content: "v1".into(),
                check: None,
            },
            Step::Link {
                path: path("current"),
                target: "v1".into(),
            },
            Step::Service {
                unit: "x.service".into(),
                restart_when: vec![],
                reload_when: vec![],
            },
            Step::Fetch {
                url: "https://invalid.invalid/never-fetched".into(),
                sha256: "0".repeat(64),
                dest: path("never-fetched"),
            },
        ];
        let facts = Facts {
            packages: ["curl", "docker-ce"].map(String::from).into(),
            units: [("x.service".to_string(), running(0))].into(),
            clock: Clock::now(),
            ..Facts::default()
        };
        assert_eq!(drift(&steps, &facts), Vec::<String>::new());

        // Each kind of drift is named by its step; the fetch is never run.
        fs::write(path("conf"), "edited").unwrap();
        fs::set_permissions(path("d"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(path("current")).unwrap();
        std::os::unix::fs::symlink("v0", path("current")).unwrap();
        let facts = Facts {
            packages: ["docker-ce".to_string()].into(),
            units: BTreeMap::new(),
            clock: Clock::now(),
            ..Facts::default()
        };
        assert_eq!(
            drift(&steps, &facts),
            vec![
                "packages curl docker.io|docker-ce".to_string(),
                format!("dir {}", path("d")),
                format!("file {}", path("conf")),
                format!("link {} -> v1", path("current")),
                "service x.service".to_string(),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watched_paths_are_the_files_folders_and_links_a_plan_writes() {
        let steps = roles::install("websocket", &roles::tests::settings("orbit"));
        let paths = watched_paths(&steps);
        assert!(paths.contains(&"/etc/orbit/caddy/caddy.json".to_string()));
        assert!(paths.contains(&"/var/lib/orbit/reverb".to_string()));
        assert!(paths.contains(
            &"/etc/systemd/system/orbit-caddy.service.d/orbit-websocket.conf".to_string()
        ));
        assert!(paths.iter().all(|p| p.starts_with('/')));
    }

    fn running(started_us: u64) -> Unit {
        Unit {
            running: true,
            need_reload: false,
            started_us,
            main_pid: None,
        }
    }

    #[test]
    fn show_output_reads_running_reload_and_start() {
        let text = "Id=a.service\nUnitFileState=enabled\nActiveState=active\nNeedDaemonReload=no\n\
                    ExecMainStartTimestampMonotonic=5000000\nMainPID=4242\n\n\
                    Id=b.service\nUnitFileState=disabled\nActiveState=active\nNeedDaemonReload=no\nMainPID=0\n\n\
                    Id=c.service\nUnitFileState=enabled\nActiveState=failed\n\n\
                    Id=docker.service\nUnitFileState=static\nActiveState=active\nNeedDaemonReload=yes\n\n\
                    Id=gone.service\nUnitFileState=\nActiveState=inactive\n";
        let units = parse_show(text);
        let running: Vec<&str> = units
            .iter()
            .filter(|(_, u)| u.running)
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(running, ["a.service", "docker.service"]);
        assert_eq!(units["a.service"].started_us, 5_000_000);
        assert_eq!(units["a.service"].main_pid, Some(4242));
        assert_eq!(units["b.service"].main_pid, None);
        assert!(!units["a.service"].need_reload);
        assert!(units["docker.service"].need_reload);
        assert_eq!(units["c.service"].started_us, 0);
    }

    #[test]
    fn proxy_stale_compares_running_binary_against_current_target() {
        let dir = temp("proxy-stale");
        let unit_file = dir.join("orbit-proxy.service");
        fs::write(&unit_file, "[Unit]\n").unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        fs::File::options()
            .write(true)
            .open(&unit_file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        for ver in ["v1", "v2"] {
            fs::create_dir_all(dir.join(ver).join("bin")).unwrap();
            fs::write(dir.join(ver).join("bin/orbit-agent"), ver).unwrap();
        }
        let current = dir.join("current");
        std::os::unix::fs::symlink("v1", &current).unwrap();
        let binary = current.join("bin/orbit-agent");

        let clock = Clock::now();
        let earlier = u64::try_from((clock.monotonic_us - 60_000_000).max(1)).unwrap();
        let later = u64::try_from(clock.monotonic_us + 60_000_000).unwrap();
        let v1_exe = fs::canonicalize(dir.join("v1/bin/orbit-agent")).unwrap();

        // Rollback flipped `current` back to `v1` after proxy started (`earlier`), while the proxy
        // stayed on `v1`: actual exe matches `current`, so it is NOT falsely drifted.
        let unit_before_flip = Unit {
            running: true,
            need_reload: false,
            started_us: earlier,
            main_pid: Some(500),
        };
        assert!(!proxy_stale_with(
            &unit_before_flip,
            unit_file.to_str().unwrap(),
            current.to_str().unwrap(),
            binary.to_str().unwrap(),
            &clock,
            |pid| (pid == 500).then(|| v1_exe.clone()),
        ));

        // Even if started_us appears newer than `current`, an exe mismatch (`v1` vs `current -> v2`)
        // is detected as drifted.
        fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink("v2", &current).unwrap();
        let unit_after_flip = Unit {
            running: true,
            need_reload: false,
            started_us: later,
            main_pid: Some(500),
        };
        assert!(proxy_stale_with(
            &unit_after_flip,
            unit_file.to_str().unwrap(),
            current.to_str().unwrap(),
            binary.to_str().unwrap(),
            &clock,
            |pid| (pid == 500).then(|| v1_exe.clone()),
        ));

        // Unit file change still marks stale even when the binary matches.
        let v2_exe = fs::canonicalize(dir.join("v2/bin/orbit-agent")).unwrap();
        fs::write(&unit_file, "[Unit]\nDescription=edited\n").unwrap();
        assert!(proxy_stale_with(
            &unit_before_flip,
            unit_file.to_str().unwrap(),
            current.to_str().unwrap(),
            binary.to_str().unwrap(),
            &clock,
            |pid| (pid == 500).then(|| v2_exe.clone()),
        ));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_running_unit_is_stale_when_its_files_changed_after_it_started() {
        let dir = temp("stale");
        let binary = dir.join("caddy").to_str().unwrap().to_string();
        let current = dir.join("current").to_str().unwrap().to_string();
        fs::write(&binary, "v1").unwrap();
        std::os::unix::fs::symlink("v1", &current).unwrap();
        let paths = vec![
            binary.clone(),
            current.clone(),
            dir.join("absent").to_str().unwrap().into(),
        ];
        let clock = Clock::now();
        // Started one minute from now on the monotonic clock: after every file was written.
        let later = u64::try_from(clock.monotonic_us + 60_000_000).unwrap();
        assert!(!stale(&running(later), &paths, &clock));
        // Started one minute before the files were written: the binary and the link are newer.
        let earlier = u64::try_from(clock.monotonic_us - 60_000_000).unwrap();
        assert!(stale(&running(earlier), &paths, &clock));
        assert!(
            stale(&running(earlier), &paths[1..], &clock),
            "a flipped link counts"
        );
        assert!(
            !stale(&running(earlier), &paths[2..], &clock),
            "a missing path does not"
        );
        // No known start judges nothing; a unit file systemd has not loaded always counts.
        assert!(!stale(&running(0), &paths, &clock));
        let unloaded = Unit {
            need_reload: true,
            ..running(later)
        };
        assert!(stale(&unloaded, &[], &clock));
        // The drift check names a stale service, as a stopped one.
        let step = Step::Service {
            unit: "x.service".into(),
            restart_when: vec![binary],
            reload_when: vec![],
        };
        let facts = |u: Unit| Facts {
            units: [("x.service".to_string(), u)].into(),
            clock,
            ..Facts::default()
        };
        assert!(drift(std::slice::from_ref(&step), &facts(running(later))).is_empty());
        assert_eq!(
            drift(std::slice::from_ref(&step), &facts(running(earlier))),
            ["service x.service"]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_release_tool_is_in_place_only_at_the_pinned_version_and_tarball() {
        let root = temp("release");
        let tools = root.join("opt/orbit/tools");
        let version = "1.2.3";
        let folder = tools.join(format!("mailpit/{version}-abc"));
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(tools.join("bin")).unwrap();
        let check = |version: &str, sha: &str| {
            release_in_place(&root, "orbit", "mailpit", version, sha, "mailpit")
        };
        assert!(!check(version, "aa"), "no link yet");
        fs::write(folder.join("mailpit"), "bin").unwrap();
        fs::write(folder.join(".orbit-version"), format!("{version}\n")).unwrap();
        fs::write(folder.join(".orbit-sha256"), "aa\n").unwrap();
        std::os::unix::fs::symlink(folder.join("mailpit"), tools.join("bin/mailpit")).unwrap();
        assert!(check(version, "aa"));
        assert!(!check("1.2.4", "aa"), "a new pin drifts");
        assert!(!check(version, "bb"), "a new tarball drifts");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn instance_host_drift_detects_stopped_proxy_edited_unit_dnsmasq_and_stale_profile() {
        let dir = temp("egress-drift");
        let (user, group) = me();
        let s = roles::tests::settings("orbit-alt");
        let Some(Step::InstanceHost(host)) =
            roles::instances::install(&s, roles::runtime::Flavor::Development)
                .into_iter()
                .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no instance host step");
        };
        let unit_dir = dir.join("systemd");
        fs::create_dir_all(&unit_dir).unwrap();
        let proxy_unit_file = unit_dir.join(&host.egress.unit);
        let write_0644 = |path: &Path, content: &str| {
            fs::write(path, content).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        };
        write_0644(
            &proxy_unit_file,
            &roles::egress::render_proxy_unit(&host.egress, "10.253.2.1", "10.253.2.0/24"),
        );

        let socket_file = unit_dir.join(format!("{}.socket", host.egress.user));
        let sockets = roles::egress::render_socket_unit(&host.egress, "10.253.2.1");
        write_0644(&socket_file, &sockets);
        let clock = Clock::now();
        let later = u64::try_from(clock.monotonic_us + 60_000_000).unwrap();
        let healthy = Facts {
            units: [(host.egress.unit.clone(), running(later))].into(),
            bridges: [(
                host.bridge.clone(),
                BridgeFact {
                    address: Some("10.253.2.1/24".into()),
                    dnsmasq_disabled: true,
                },
            )]
            .into(),
            profiles: [(
                host.project.clone(),
                ProfileFact {
                    config: [
                        (
                            "environment.NO_PROXY".to_owned(),
                            "localhost,127.0.0.1,::1,10.253.2.1,.orbit,.test,.prod".to_owned(),
                        ),
                        (
                            "environment.no_proxy".to_owned(),
                            "localhost,127.0.0.1,::1,10.253.2.1,.orbit,.test,.prod".to_owned(),
                        ),
                    ]
                    .into(),
                    devices: [(
                        roles::instances::RUNTIME_DEVICE.to_owned(),
                        roles::instances::runtime_device(&host.runtime),
                    )]
                    .into(),
                },
            )]
            .into(),
            dev_pkg_cache_supported: [(host.project.clone(), false)].into(),
            clock,
            ..Facts::default()
        };
        let unit_dir_str = unit_dir.display().to_string();
        // Nested / non-idmapped dev node with no pkg-cache stays in sync.
        assert_eq!(
            instance_host_drift(&host, &healthy, &unit_dir_str, &user, &group),
            Vec::<String>::new()
        );

        // Idmapped-capable dev node drifts if pkg-cache device or cache env vars are missing,
        // and stays in sync once both are present.
        let mut idmapped = healthy.clone();
        idmapped
            .dev_pkg_cache_supported
            .insert(host.project.clone(), true);
        assert_eq!(
            instance_host_drift(&host, &idmapped, &unit_dir_str, &user, &group),
            vec![format!("profile {}/default", host.project)]
        );
        let dev_prof = roles::instances::profile(&host, Some("http://10.253.2.1:3128"), true);
        idmapped.profiles.insert(
            host.project.clone(),
            ProfileFact {
                config: dev_prof.config,
                devices: dev_prof.devices,
            },
        );
        assert_eq!(
            instance_host_drift(&host, &idmapped, &unit_dir_str, &user, &group),
            Vec::<String>::new()
        );

        // Nested dev node drifts if stale pkg-cache device/env is still attached to default.
        let mut nested_with_stale_cache = idmapped.clone();
        nested_with_stale_cache
            .dev_pkg_cache_supported
            .insert(host.project.clone(), false);
        assert_eq!(
            instance_host_drift(
                &host,
                &nested_with_stale_cache,
                &unit_dir_str,
                &user,
                &group
            ),
            vec![format!("profile {}/default", host.project)]
        );

        // Unknown capability probe (transient Incus GET /1.0 error) does not falsely flag drift.
        let mut unknown_cap = idmapped.clone();
        unknown_cap.dev_pkg_cache_supported.remove(&host.project);
        assert_eq!(
            instance_host_drift(&host, &unknown_cap, &unit_dir_str, &user, &group),
            Vec::<String>::new()
        );

        // Production host stays in sync when default omits pkg-cache and `prepare` holds it;
        // drifts when `prepare` is missing or `default` leaks pkg-cache.
        let Some(Step::InstanceHost(prod_host)) =
            roles::instances::install(&s, roles::runtime::Flavor::Production)
                .into_iter()
                .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no prod host step");
        };
        let prod_default =
            roles::instances::profile(&prod_host, Some("http://10.253.2.1:3128"), false);
        let prod_prepare = roles::instances::prepare_profile(&prod_host);
        let mut prod_facts = Facts {
            units: [(prod_host.egress.unit.clone(), running(later))].into(),
            bridges: healthy.bridges.clone(),
            profiles: [(
                prod_host.project.clone(),
                ProfileFact {
                    config: prod_default.config,
                    devices: prod_default.devices,
                },
            )]
            .into(),
            prepare_profiles: [(
                prod_host.project.clone(),
                ProfileFact {
                    config: prod_prepare.config,
                    devices: prod_prepare.devices,
                },
            )]
            .into(),
            shared_guards: [(prod_host.project.clone(), Some(vec![]))].into(),
            clock,
            ..Facts::default()
        };
        // A release that still carries the development guard drifts, and so does a project Incus did not list.
        for (names, wanted) in [
            (
                Some(vec!["instance-3-abc".to_owned()]),
                format!("container guard: {}/instance-3-abc", prod_host.project),
            ),
            (None, format!("container guard: {}", prod_host.project)),
        ] {
            let mut open = prod_facts.clone();
            open.shared_guards = [(prod_host.project.clone(), names)].into();
            assert_eq!(
                instance_host_drift(&prod_host, &open, &unit_dir_str, &user, &group),
                vec![wanted]
            );
        }
        assert_eq!(
            instance_host_drift(&prod_host, &prod_facts, &unit_dir_str, &user, &group),
            Vec::<String>::new()
        );
        // A release host whose default profile does not yet mount the shared runtime read-only (one that baked the
        // runtime into its image) drifts, so a converge moves its containers onto the shared mount.
        for stale in [
            None,
            Some(BTreeMap::from([
                ("type".to_owned(), "disk".to_owned()),
                ("source".to_owned(), prod_host.runtime.clone()),
                ("path".to_owned(), prod_host.runtime.clone()),
                ("readonly".to_owned(), "true".to_owned()),
                ("security.shifted".to_owned(), "true".to_owned()),
            ])),
        ] {
            let mut baked = prod_facts.clone();
            let devices = &mut baked.profiles.get_mut(&prod_host.project).unwrap().devices;
            match stale {
                None => devices.remove(roles::instances::RUNTIME_DEVICE),
                Some(device) => devices.insert(roles::instances::RUNTIME_DEVICE.to_owned(), device),
            };
            assert_eq!(
                instance_host_drift(&prod_host, &baked, &unit_dir_str, &user, &group),
                vec![format!("profile {}/default", prod_host.project)]
            );
        }
        let mut no_swap = prod_facts.clone();
        no_swap.swap_active = Some(false);
        assert_eq!(
            instance_host_drift(&prod_host, &no_swap, &unit_dir_str, &user, &group),
            vec!["zram swap".to_owned()]
        );
        let mut dev_no_swap = healthy.clone();
        dev_no_swap.swap_active = Some(false);
        assert_eq!(
            instance_host_drift(&host, &dev_no_swap, &unit_dir_str, &user, &group),
            Vec::<String>::new()
        );
        prod_facts.prepare_profiles.remove(&prod_host.project);
        assert_eq!(
            instance_host_drift(&prod_host, &prod_facts, &unit_dir_str, &user, &group),
            vec![format!(
                "profile {}/{}",
                prod_host.project,
                roles::instances::PREPARE_PROFILE
            )]
        );

        // A development container app-dev could not pin drifts the role, naming the Instance's container.
        let mut unpinned = healthy.clone();
        unpinned.address_problems = [(
            host.project.clone(),
            [(
                "instance-9".to_owned(),
                format!("{}/instance-9: instance.address_changed", host.project),
            )]
            .into(),
        )]
        .into();
        assert_eq!(
            instance_host_drift(&host, &unpinned, &unit_dir_str, &user, &group),
            vec![format!(
                "container address: {}/instance-9: instance.address_changed",
                host.project
            )]
        );

        // A nested-fleet container drifts until it has the CPU limit of this node.
        let mut nested_host = host.clone();
        nested_host.nested_project = Some("orbit-alt-nested".into());
        for (cpus, limits, wanted) in [
            (
                Some("8"),
                Some(vec![
                    ("instance-7", Some("4")),
                    ("instance-8", Some("8")),
                    ("instance-9", None),
                ]),
                vec![
                    "container limits.cpu: orbit-alt-nested/instance-7",
                    "container limits.cpu: orbit-alt-nested/instance-9",
                ],
            ),
            (Some("8"), Some(vec![("instance-7", Some("8"))]), vec![]),
            (Some("4"), Some(vec![("instance-7", Some("4"))]), vec![]),
            (Some("6"), Some(vec![]), vec![]),
            // Neither an unlisted project nor an unknown CPU count passes as in place.
            (
                Some("8"),
                None,
                vec!["container limits.cpu: orbit-alt-nested"],
            ),
            (
                None,
                Some(vec![]),
                vec!["container limits.cpu: orbit-alt-nested"],
            ),
        ] {
            let mut facts = healthy.clone();
            facts.nested_cpus = cpus.map(str::to_owned);
            facts.nested_cpu_limits = [(
                "orbit-alt-nested".to_owned(),
                limits.map(|limits| {
                    limits
                        .into_iter()
                        .map(|(name, limit)| (name.to_owned(), limit.map(str::to_owned)))
                        .collect()
                }),
            )]
            .into();
            assert_eq!(
                instance_host_drift(&nested_host, &facts, &unit_dir_str, &user, &group),
                wanted
            );
        }

        // 1. Stopped proxy unit shows as drift.
        let mut stopped_proxy = healthy.clone();
        stopped_proxy.units.remove(&host.egress.unit);
        assert_eq!(
            instance_host_drift(&host, &stopped_proxy, &unit_dir_str, &user, &group),
            vec![format!("service {}", host.egress.unit)]
        );

        // 2. Bridge without raw.dnsmasq=port=0 shows as drift.
        let mut open_dns = healthy.clone();
        open_dns
            .bridges
            .get_mut(&host.bridge)
            .unwrap()
            .dnsmasq_disabled = false;
        assert_eq!(
            instance_host_drift(&host, &open_dns, &unit_dir_str, &user, &group),
            vec![format!("bridge {} dnsmasq", host.bridge)]
        );

        // 3. Stale default profile NO_PROXY (missing private TLDs) shows as drift.
        let mut stale_profile = healthy.clone();
        stale_profile
            .profiles
            .get_mut(&host.project)
            .unwrap()
            .config
            .insert(
                "environment.NO_PROXY".into(),
                "localhost,127.0.0.1,::1,10.253.2.1".into(),
            );
        assert_eq!(
            instance_host_drift(&host, &stale_profile, &unit_dir_str, &user, &group),
            vec![format!("profile {}/default", host.project)]
        );

        // 4. A missing services listener or edited proxy service shows as drift.
        write_0644(&socket_file, "[Socket]\nListenStream=10.253.2.1:3128\n");
        assert_eq!(
            instance_host_drift(&host, &healthy, &unit_dir_str, &user, &group),
            vec![format!("file {}", socket_file.display())]
        );
        write_0644(&socket_file, &sockets);
        write_0644(&proxy_unit_file, "# tampered\n");
        assert_eq!(
            instance_host_drift(&host, &healthy, &unit_dir_str, &user, &group),
            vec![format!("file {}", proxy_unit_file.display())]
        );

        // Watch both proxy unit files and the agent's current link.
        let paths = watched_paths(&[Step::InstanceHost(host.clone())]);
        assert_eq!(
            paths,
            vec![
                unit_file(&host.egress.unit),
                unit_file("orbit-alt-proxy.socket"),
                host.egress.current.clone(),
            ]
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
