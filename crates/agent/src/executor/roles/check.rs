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
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use super::{Owned, Step, runner};
use crate::executor::accounts;
#[cfg(test)]
use crate::executor::roles;

/// The SHA-256 of a role's plan: every step with its content, scripts and pins. Planning is pure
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

/// What the drift check reads once for all roles: installed packages, unit states, live egress
/// nftables tables, and Instance bridges.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// Packages dpkg lists as installed.
    pub packages: BTreeSet<String>,
    /// The units every `Service` and `InstanceHost` egress step names, by `Id`.
    pub units: BTreeMap<String, Unit>,
    /// Live egress nftables tables by name: whether the `inet` table and its chains exist, and
    /// the ruleset digest it carries.
    pub nft_tables: BTreeMap<String, super::egress::LiveTable>,
    /// Instance bridges read from Incus, by bridge name.
    pub bridges: BTreeMap<String, BridgeFact>,
    /// Project default profile configs read from Incus, by project name.
    pub profiles: BTreeMap<String, BTreeMap<String, String>>,
    /// Containers whose Conn Server restart a running session deferred, by project
    /// ([`crate::executor::instance::conn::record_deferral`]).
    pub conn_deferred: BTreeMap<String, BTreeSet<String>>,
    /// Development containers app-dev could not pin, with the problem, by project and container
    /// ([`super::instances::address_problems`]).
    pub address_problems: BTreeMap<String, BTreeMap<String, String>>,
    /// The containers of the active database servers of each `DatabaseServersRunning` step's prefix
    /// ([`super::database::server_containers`]): whether each runs, by slug. Empty while no file names the active
    /// servers; `None` when the file or Docker could not be read.
    pub database_servers: BTreeMap<String, Option<BTreeMap<String, bool>>>,
    /// The active database servers of each `DatabaseServersRunning` step's prefix whose Instance bridge ufw rule is
    /// missing ([`super::database::servers_without_bridge_rule`]). `None` when the file, the bridge or ufw could not be
    /// read.
    pub database_rules_missing: BTreeMap<String, Option<BTreeSet<String>>>,
    /// The clocks when the units were read, to compare file times with start times.
    pub clock: Clock,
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
    /// `systemctl show` call, plus each `InstanceHost`'s live egress nftables table and bridge
    /// configuration. `packages` comes from the caller, which reads dpkg's status once for the
    /// Tool versions too.
    pub fn read(packages: BTreeSet<String>, plans: &[&[Step]]) -> Self {
        let mut units: BTreeSet<&str> = BTreeSet::new();
        let mut tables: BTreeSet<&str> = BTreeSet::new();
        let mut bridge_names: BTreeSet<&str> = BTreeSet::new();
        let mut projects: BTreeSet<&str> = BTreeSet::new();
        let mut conn_deferred: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut address_problems: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut database_prefixes: BTreeMap<&str, &str> = BTreeMap::new();
        for step in plans.iter().flat_map(|steps| steps.iter()) {
            match step {
                Step::Service { unit, .. }
                | Step::Caddy(super::caddy::Publish::Service { unit, .. }) => {
                    units.insert(unit.as_str());
                }
                Step::DatabaseServersRunning { prefix, active } => {
                    database_prefixes.insert(prefix.as_str(), active.as_str());
                }
                Step::InstanceHost(host) => {
                    units.insert(host.egress.table_unit.as_str());
                    units.insert(host.egress.unit.as_str());
                    tables.insert(host.egress.table.as_str());
                    bridge_names.insert(host.bridge.as_str());
                    projects.insert(host.project.as_str());
                    conn_deferred.insert(
                        host.project.clone(),
                        crate::executor::instance::conn::deferred(
                            &host.conn_deferrals,
                            &host.project,
                        ),
                    );
                    address_problems.insert(
                        host.project.clone(),
                        super::instances::address_problems(&host.address_problems, &host.project),
                    );
                }
                _ => {}
            }
        }
        let nft_tables = tables
            .into_iter()
            .map(|table| (table.to_owned(), super::egress::live_table(table)))
            .collect();
        let bridges = bridge_names
            .into_iter()
            .filter_map(|name| read_bridge(name).map(|fact| (name.to_owned(), fact)))
            .collect();
        let profiles = projects
            .into_iter()
            .filter_map(|project| {
                read_default_profile(project).map(|cfg| (project.to_owned(), cfg))
            })
            .collect();
        let mut database_servers = BTreeMap::new();
        let mut database_rules_missing = BTreeMap::new();
        for (prefix, active) in database_prefixes {
            let active = super::database::read_active(active).map(Option::unwrap_or_default);
            let running = active
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|active| {
                    super::database::server_containers(&super::database::Docker, prefix, active)
                })
                .map_err(|error| tracing::warn!(%error, "read the database server containers"))
                .ok()
                .map(|servers| {
                    servers
                        .into_iter()
                        .map(|(slug, c)| (slug, c.running))
                        .collect()
                });
            let missing = active
                .and_then(|active| {
                    super::database::servers_without_bridge_rule(prefix, &active, "ufw")
                })
                .map_err(|error| tracing::warn!(%error, "read the database server bridge rules"))
                .ok();
            database_servers.insert(prefix.to_owned(), running);
            database_rules_missing.insert(prefix.to_owned(), missing);
        }
        Self {
            packages,
            units: read_units(&units.into_iter().collect::<Vec<_>>()),
            database_servers,
            database_rules_missing,
            nft_tables,
            bridges,
            profiles,
            conn_deferred,
            address_problems,
            clock: Clock::now(),
        }
    }
}

fn read_default_profile(project: &str) -> Option<BTreeMap<String, String>> {
    match orbit_incus::profile_read(&serde_json::json!({
        "project": project,
        "name": "default",
        "timeout_ms": 5_000,
    }))
    .ok()?
    {
        orbit_incus::ProfileRead::Present { config, .. } => Some(config),
        _ => None,
    }
}

fn read_bridge(bridge: &str) -> Option<BridgeFact> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let path = format!("/1.0/networks/{bridge}?project=default");
    let doc = orbit_incus::Local::default().query(&path, deadline).ok()?;
    let config = doc.get("config")?.as_object()?;
    let address = config
        .get("ipv4.address")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let dnsmasq_disabled = config.get("raw.dnsmasq").and_then(|v| v.as_str()) == Some("port=0");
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

/// A path's modification time in wall-clock microseconds, without following a link.
fn modified_us(path: &str) -> Option<i128> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(i128::from(meta.mtime()) * 1_000_000 + i128::from(meta.mtime_nsec()) / 1_000)
}

/// One unit's state now, or `None` when `systemctl show` cannot read it.
pub fn read_unit(unit: &str) -> Option<Unit> {
    read_units(&[unit]).remove(unit)
}

const SHOW: &str =
    "--property=Id,UnitFileState,ActiveState,NeedDaemonReload,ExecMainStartTimestampMonotonic";

/// What `systemctl show` reports for `units`.
fn read_units(units: &[&str]) -> BTreeMap<String, Unit> {
    if units.is_empty() {
        return BTreeMap::new();
    }
    let out = Command::new("systemctl")
        .args(["show", SHOW, "--"])
        .args(units)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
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
            };
            Some((id.to_string(), unit))
        })
        .collect()
}

/// The paths whose status change time tells the observer to read the node again: every file,
/// folder and link a plan writes (including the Instance host's egress ruleset, Squid config,
/// and unit files).
pub fn watched_paths(steps: &[Step]) -> Vec<String> {
    steps
        .iter()
        .flat_map(|step| match step {
            Step::Dir(o)
            | Step::File { owned: o, .. }
            | Step::SecretFile { owned: o, .. }
            | Step::DropIn { owned: o, .. }
            | Step::Sysctl { owned: o, .. } => {
                vec![o.path.clone()]
            }
            Step::Caddy(
                super::caddy::Publish::Caddyfile { owned, .. }
                | super::caddy::Publish::Site { owned, .. },
            ) => vec![owned.path.clone()],
            Step::Link { path, .. } => vec![path.clone()],
            Step::ReverbRelease(r) => vec![r.install.clone()],
            Step::InstanceHost(host) => vec![
                host.egress.ruleset_path.clone(),
                host.egress.config_path.clone(),
                unit_file(&host.egress.table_unit),
                unit_file(&host.egress.unit),
            ],
            _ => Vec::new(),
        })
        .collect()
}

/// The steps of an applied plan whose result is no longer in place, by description. Scripts and
/// waits are not read: their result is covered by the plan digest of the last apply. A secret
/// file is checked for presence, owner and mode only; its content is never read.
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

/// Each active database server under `prefix` whose container is down, as `database server <slug> container running`,
/// and each whose Instance bridge rule is missing, as `database server <slug> bridge rule`; one item each when the
/// active servers, Docker or ufw could not be read.
fn database_servers_drift(prefix: &str, facts: &Facts) -> Vec<String> {
    let mut drifted = match facts.database_servers.get(prefix) {
        Some(Some(servers)) => servers
            .iter()
            .filter(|(_, running)| !**running)
            .map(|(slug, _)| format!("database server {slug} container running"))
            .collect(),
        _ => vec!["database server containers".into()],
    };
    match facts.database_rules_missing.get(prefix) {
        Some(Some(missing)) => drifted.extend(
            missing
                .iter()
                .map(|slug| format!("database server {slug} bridge rule")),
        ),
        _ => drifted.push("database server bridge rules".into()),
    }
    drifted
}

fn instance_host_drift(
    host: &super::instances::Host,
    facts: &Facts,
    unit_dir: &str,
    owner_user: &str,
    owner_group: &str,
) -> Vec<String> {
    let mut drifted = Vec::new();
    // A Conn Server still runs with an old `NO_PROXY`: the role is not in sync until a converge restarts it.
    for name in facts.conn_deferred.get(&host.project).into_iter().flatten() {
        drifted.push(format!("conn-server {name} NO_PROXY deferred"));
    }
    // A development container app-dev could not pin: the problem names it, and the next converge reads it again.
    for problem in facts
        .address_problems
        .get(&host.project)
        .into_iter()
        .flat_map(BTreeMap::values)
    {
        drifted.push(format!("container address: {problem}"));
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

    let live = facts.nft_tables.get(&host.egress.table);
    if !live.is_some_and(|t| t.present) {
        drifted.push(format!("egress table inet {}", host.egress.table));
    }

    if !facts
        .units
        .get(&host.egress.table_unit)
        .is_some_and(|u| u.running && !u.need_reload)
    {
        drifted.push(format!("service {}", host.egress.table_unit));
    }

    let proxy_unit_path = format!("{unit_dir}/{}", host.egress.unit);
    let proxy_restart = vec![proxy_unit_path.clone(), host.egress.config_path.clone()];
    if !facts
        .units
        .get(&host.egress.unit)
        .is_some_and(|u| u.running && !stale(u, &proxy_restart, &facts.clock))
    {
        drifted.push(format!("service {}", host.egress.unit));
    }

    let check_file = |path: &str, expected: &str| {
        let owned = Owned::new(path, owner_user, owner_group, 0o644);
        fs::read(path).is_ok_and(|have| have == expected.as_bytes()) && owned_as(&owned)
    };

    let table_unit_path = format!("{unit_dir}/{}", host.egress.table_unit);
    if !check_file(
        &table_unit_path,
        &super::egress::render_table_unit(&host.egress),
    ) {
        drifted.push(format!("file {table_unit_path}"));
    }
    if !check_file(
        &proxy_unit_path,
        &super::egress::render_proxy_unit(&host.egress),
    ) {
        drifted.push(format!("file {proxy_unit_path}"));
    }

    if let Some(address) = address
        && let Some(gateway) = address.split('/').next()
        && let Ok(cidr) = super::instances::network_cidr(address)
    {
        let want_nft = super::egress::render_ruleset(&host.egress, &host.bridge, gateway);
        if !check_file(&host.egress.ruleset_path, &want_nft) {
            drifted.push(format!("file {}", host.egress.ruleset_path));
        }
        // The live table must hold the rules the file holds: a converge that wrote the file and
        // stopped before applying it leaves a live table with another digest.
        if let Some(want) = super::egress::table_comment(&want_nft)
            && live.is_some_and(|t| t.present && !t.matches(want))
        {
            drifted.push(format!("egress ruleset inet {}", host.egress.table));
        }
        let want_squid = super::egress::render_squid(&host.egress, gateway, &cidr);
        if !check_file(&host.egress.config_path, &want_squid) {
            drifted.push(format!("file {}", host.egress.config_path));
        }
        let want_no_proxy = super::egress::base_no_proxy(gateway);
        let profile_ok = facts.profiles.get(&host.project).is_some_and(|cfg| {
            cfg.get("environment.NO_PROXY").map(String::as_str) == Some(want_no_proxy.as_str())
                && cfg.get("environment.no_proxy").map(String::as_str)
                    == Some(want_no_proxy.as_str())
        });
        if !profile_ok {
            drifted.push(format!("profile {}/default", host.project));
        }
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
        Step::SecretFile { owned, .. } => owned_as(owned),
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
        // The address in the file comes from the bridge, which only the run reads; the plan digest covers the rest.
        Step::MailpitBind(bind) => owned_as(&bind.file),
        Step::ReverbRelease(r) => super::reverb_release::in_place(r),
        Step::Caddy(action) => match action {
            super::caddy::Publish::Caddyfile { owned, content, .. }
            | super::caddy::Publish::Site { owned, content, .. } => {
                fs::read(&owned.path).is_ok_and(|have| have == content.as_bytes())
                    && owned_as(owned)
            }
            super::caddy::Publish::Service {
                unit, restart_when, ..
            } => facts.units.get(unit).is_some_and(|u| {
                u.running && !stale(u, &restart_paths(unit, restart_when), &facts.clock)
            }),
            super::caddy::Publish::RemoveSites {
                sites_dir, names, ..
            } => names
                .iter()
                .all(|n| fs::symlink_metadata(format!("{sites_dir}/{n}")).is_err()),
            super::caddy::Publish::Uninstall { unit, conf_dir, .. } => {
                !Path::new(&format!("/etc/systemd/system/{unit}")).exists()
                    && fs::symlink_metadata(conf_dir).is_err()
            }
        },
        // OS check, container hosts, image build, bridge firewall, database removal, scripts and waits
        // are not read: the plan digest of the last apply covers them.
        Step::OsRelease { .. }
        | Step::Fetch { .. }
        | Step::IncusInstall { .. }
        | Step::InstanceHostFree(_)
        | Step::InstanceHostRemove(_)
        | Step::Script { .. }
        | Step::InstanceHost(_)
        | Step::InstanceImage(_)
        | Step::BridgeFirewall(_)
        | Step::DatabaseRemove { .. }
        | Step::WaitHttp { .. } => true,
        // Read once for all roles into [`Facts`]; [`drift`] names each server that is down or lacks its bridge rule.
        Step::DatabaseServersRunning { prefix, .. } => {
            facts
                .database_servers
                .get(prefix)
                .is_some_and(|read| read.as_ref().is_some_and(|s| s.values().all(|r| *r)))
                && facts
                    .database_rules_missing
                    .get(prefix)
                    .is_some_and(|read| read.as_ref().is_some_and(BTreeSet::is_empty))
        }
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
            prefix: "orbit-omega".into(),
            active: "/nonexistent/database-servers.json".into(),
        };
        let facts = |servers: Option<&[(&str, bool)]>| Facts {
            database_servers: BTreeMap::from([(
                "orbit-omega".into(),
                servers.map(|s| s.iter().map(|(slug, up)| ((*slug).into(), *up)).collect()),
            )]),
            database_rules_missing: BTreeMap::from([("orbit-omega".into(), Some(BTreeSet::new()))]),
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

    /// An active server whose Instance bridge rule is gone drifts the database role, so `node.converge` adds the rule
    /// again; an unreadable ufw drifts it too.
    #[test]
    fn drift_names_each_active_database_server_without_its_bridge_rule() {
        let step = Step::DatabaseServersRunning {
            prefix: "orbit-omega".into(),
            active: "/nonexistent/database-servers.json".into(),
        };
        let facts = |missing: Option<&[&str]>| Facts {
            database_servers: BTreeMap::from([(
                "orbit-omega".into(),
                Some(BTreeMap::from([("pg".into(), true), ("vk".into(), true)])),
            )]),
            database_rules_missing: BTreeMap::from([(
                "orbit-omega".into(),
                missing.map(|m| m.iter().map(|slug| (*slug).to_owned()).collect()),
            )]),
            ..Facts::default()
        };
        let steps = std::slice::from_ref(&step);
        assert!(drift(steps, &facts(Some(&[]))).is_empty());
        assert!(in_place(&step, &facts(Some(&[]))));
        assert_eq!(
            drift(steps, &facts(Some(&["vk"]))),
            vec!["database server vk bridge rule".to_owned()]
        );
        assert!(!in_place(&step, &facts(Some(&["vk"]))));
        assert_eq!(
            drift(steps, &facts(None)),
            vec!["database server bridge rules".to_owned()]
        );
        assert!(!in_place(&step, &facts(None)));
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
            Step::Script {
                name: "fetch",
                body: "exit 1",
                args: vec![],
                user: None,
            },
        ];
        let facts = Facts {
            packages: ["curl", "docker-ce"].map(String::from).into(),
            units: [("x.service".to_string(), running(0))].into(),
            clock: Clock::now(),
            ..Facts::default()
        };
        assert_eq!(drift(&steps, &facts), Vec::<String>::new());

        // Each kind of drift is named by its step; the script is never run.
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
        assert!(paths.contains(&"/etc/orbit/caddy/sites/websocket-registry.caddy".to_string()));
        assert!(paths.contains(&"/opt/orbit-runtime/current".to_string()));
        assert!(paths.contains(&"/etc/orbit/websocket/env".to_string()));
        assert!(paths.iter().all(|p| p.starts_with('/')));
    }

    #[test]
    fn a_secret_file_is_checked_without_reading_it() {
        let dir = temp("secret");
        let (user, group) = me();
        let p = dir.join("secret").to_str().unwrap().to_string();
        fs::write(&p, "anything").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        let step = Step::SecretFile {
            owned: Owned::new(&p, &user, &group, 0o600),
            template: "{{secret}}".into(),
        };
        assert!(drift(std::slice::from_ref(&step), &Facts::default()).is_empty());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            drift(std::slice::from_ref(&step), &Facts::default()),
            [format!("secret file {p}")]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    fn running(started_us: u64) -> Unit {
        Unit {
            running: true,
            need_reload: false,
            started_us,
        }
    }

    #[test]
    fn show_output_reads_running_reload_and_start() {
        let text = "Id=a.service\nUnitFileState=enabled\nActiveState=active\nNeedDaemonReload=no\n\
                    ExecMainStartTimestampMonotonic=5000000\n\n\
                    Id=b.service\nUnitFileState=disabled\nActiveState=active\nNeedDaemonReload=no\n\n\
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
        assert!(!units["a.service"].need_reload);
        assert!(units["docker.service"].need_reload);
        assert_eq!(units["c.service"].started_us, 0);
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
        let folder = tools.join("mailpit/1.34.1-abc");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(tools.join("bin")).unwrap();
        let check = |version: &str, sha: &str| {
            release_in_place(&root, "orbit", "mailpit", version, sha, "mailpit")
        };
        assert!(!check("1.34.1", "aa"), "no link yet");
        fs::write(folder.join("mailpit"), "bin").unwrap();
        fs::write(folder.join(".orbit-version"), "1.34.1\n").unwrap();
        fs::write(folder.join(".orbit-sha256"), "aa\n").unwrap();
        std::os::unix::fs::symlink(folder.join("mailpit"), tools.join("bin/mailpit")).unwrap();
        assert!(check("1.34.1", "aa"));
        assert!(!check("1.35.0", "aa"), "a new pin drifts");
        assert!(!check("1.34.1", "bb"), "a new tarball drifts");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn instance_host_drift_detects_missing_egress_table_stopped_squid_edited_config_and_dnsmasq() {
        let dir = temp("egress-drift");
        let (user, group) = me();
        let s = roles::tests::settings("orbit-omega");
        let Some(Step::InstanceHost(mut host)) =
            roles::instances::install(&s, roles::runtime::Flavor::Development)
                .into_iter()
                .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no instance host step");
        };
        let unit_dir = dir.join("systemd");
        fs::create_dir_all(&unit_dir).unwrap();
        host.egress.ruleset_path = dir.join("egress.nft").display().to_string();
        host.egress.config_path = dir.join("squid.conf").display().to_string();
        let table_unit_file = unit_dir.join(&host.egress.table_unit);
        let proxy_unit_file = unit_dir.join(&host.egress.unit);
        let write_0644 = |path: &Path, content: &str| {
            fs::write(path, content).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        };
        write_0644(
            &table_unit_file,
            &roles::egress::render_table_unit(&host.egress),
        );
        write_0644(
            &proxy_unit_file,
            &roles::egress::render_proxy_unit(&host.egress),
        );
        let ruleset = roles::egress::render_ruleset(&host.egress, &host.bridge, "10.253.2.1");
        write_0644(Path::new(&host.egress.ruleset_path), &ruleset);
        let applied = roles::egress::LiveTable {
            present: true,
            comment: roles::egress::table_comment(&ruleset).map(str::to_owned),
        };
        write_0644(
            Path::new(&host.egress.config_path),
            &roles::egress::render_squid(&host.egress, "10.253.2.1", "10.253.2.0/24"),
        );

        let clock = Clock::now();
        let later = u64::try_from(clock.monotonic_us + 60_000_000).unwrap();
        let healthy = Facts {
            units: [
                (host.egress.table_unit.clone(), running(later)),
                (host.egress.unit.clone(), running(later)),
            ]
            .into(),
            nft_tables: [(host.egress.table.clone(), applied)].into(),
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
                [
                    (
                        "environment.NO_PROXY".to_owned(),
                        "localhost,127.0.0.1,::1,10.253.2.1".to_owned(),
                    ),
                    (
                        "environment.no_proxy".to_owned(),
                        "localhost,127.0.0.1,::1,10.253.2.1".to_owned(),
                    ),
                ]
                .into(),
            )]
            .into(),
            clock,
            ..Facts::default()
        };
        let unit_dir_str = unit_dir.display().to_string();
        assert_eq!(
            instance_host_drift(&host, &healthy, &unit_dir_str, &user, &group),
            Vec::<String>::new()
        );

        // 0. A Conn Server restart a session deferred keeps the role drifted until a refresh restarts it once idle.
        let deferrals = dir.join("conn-deferred").display().to_string();
        use crate::executor::instance::conn::{self, ProxyRefresh};
        conn::record_deferral(
            &deferrals,
            &host.project,
            "instance-7",
            ProxyRefresh::Deferred,
        )
        .unwrap();
        let mut deferred = healthy.clone();
        deferred.conn_deferred = [(
            host.project.clone(),
            conn::deferred(&deferrals, &host.project),
        )]
        .into();
        assert_eq!(
            instance_host_drift(&host, &deferred, &unit_dir_str, &user, &group),
            vec!["conn-server instance-7 NO_PROXY deferred".to_owned()]
        );
        conn::record_deferral(
            &deferrals,
            &host.project,
            "instance-7",
            ProxyRefresh::Restarted,
        )
        .unwrap();
        deferred.conn_deferred = [(
            host.project.clone(),
            conn::deferred(&deferrals, &host.project),
        )]
        .into();
        assert_eq!(
            instance_host_drift(&host, &deferred, &unit_dir_str, &user, &group),
            Vec::<String>::new()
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

        // 1. Deleted egress nft table shows as drift even while both units stay active.
        let mut missing_table = healthy.clone();
        missing_table.nft_tables.insert(
            host.egress.table.clone(),
            roles::egress::LiveTable::default(),
        );
        assert_eq!(
            instance_host_drift(&host, &missing_table, &unit_dir_str, &user, &group),
            vec![format!("egress table inet {}", host.egress.table)]
        );

        // 1b. A live table holding older rules than the file (a converge wrote the file and
        // stopped before applying it) shows as drift, though the file and both units are in place.
        let mut old_rules = healthy.clone();
        old_rules.nft_tables.insert(
            host.egress.table.clone(),
            roles::egress::LiveTable {
                present: true,
                comment: Some(roles::egress::ruleset_comment("older rules")),
            },
        );
        assert_eq!(
            instance_host_drift(&host, &old_rules, &unit_dir_str, &user, &group),
            vec![format!("egress ruleset inet {}", host.egress.table)]
        );

        // 2. Stopped Squid shows as drift.
        let mut stopped_squid = healthy.clone();
        stopped_squid.units.remove(&host.egress.unit);
        assert_eq!(
            instance_host_drift(&host, &stopped_squid, &unit_dir_str, &user, &group),
            vec![format!("service {}", host.egress.unit)]
        );

        // 3. Bridge without raw.dnsmasq=port=0 shows as drift.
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

        // 4. Stale default profile NO_PROXY (missing ::1 and gateway) shows as drift.
        let mut stale_profile = healthy.clone();
        stale_profile
            .profiles
            .get_mut(&host.project)
            .unwrap()
            .insert("environment.NO_PROXY".into(), "localhost,127.0.0.1".into());
        assert_eq!(
            instance_host_drift(&host, &stale_profile, &unit_dir_str, &user, &group),
            vec![format!("profile {}/default", host.project)]
        );

        // 5. Edited Squid config shows as drift.
        write_0644(Path::new(&host.egress.config_path), "# tampered\n");
        assert_eq!(
            instance_host_drift(&host, &healthy, &unit_dir_str, &user, &group),
            vec![format!("file {}", host.egress.config_path)]
        );

        // Watched paths include all four egress files.
        let paths = watched_paths(&[Step::InstanceHost(host.clone())]);
        assert!(paths.contains(&host.egress.ruleset_path));
        assert!(paths.contains(&host.egress.config_path));
        assert!(paths.contains(&unit_file(&host.egress.table_unit)));
        assert!(paths.contains(&unit_file(&host.egress.unit)));

        fs::remove_dir_all(&dir).unwrap();
    }
}
