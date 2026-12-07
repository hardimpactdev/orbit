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

/// What the drift check reads once for all roles: installed packages and unit states.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// Packages dpkg lists as installed.
    pub packages: BTreeSet<String>,
    /// The units every `Service` step names, by `Id`.
    pub units: BTreeMap<String, Unit>,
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
    /// Reads the units every `Service` step in `plans` names, with one `systemctl show` call.
    /// `packages` comes from the caller, which reads dpkg's status once for the Tool versions too.
    pub fn read(packages: BTreeSet<String>, plans: &[&[Step]]) -> Self {
        let units: BTreeSet<&str> = plans
            .iter()
            .flat_map(|steps| steps.iter())
            .filter_map(|step| match step {
                Step::Service { unit, .. }
                | Step::Caddy(super::caddy::Publish::Service { unit, .. }) => Some(unit.as_str()),
                _ => None,
            })
            .collect();
        Self {
            packages,
            units: read_units(&units.into_iter().collect::<Vec<_>>()),
            clock: Clock::now(),
        }
    }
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
/// folder and link a plan writes.
pub fn watched_paths(steps: &[Step]) -> Vec<String> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Dir(o) | Step::File { owned: o, .. } | Step::SecretFile { owned: o, .. } => {
                Some(o.path.clone())
            }
            Step::Caddy(
                super::caddy::Publish::Caddyfile { owned, .. }
                | super::caddy::Publish::Site { owned, .. },
            ) => Some(owned.path.clone()),
            Step::Link { path, .. } => Some(path.clone()),
            Step::ReverbRelease(r) => Some(r.install.clone()),
            _ => None,
        })
        .collect()
}

/// The steps of an applied plan whose result is no longer in place, by description. Scripts and
/// waits are not read: their result is covered by the plan digest of the last apply. A secret
/// file is checked for presence, owner and mode only; its content is never read.
pub fn drift(steps: &[Step], facts: &Facts) -> Vec<String> {
    steps
        .iter()
        .filter(|step| !in_place(step, facts))
        .map(runner::describe)
        .collect()
}

fn in_place(step: &Step, facts: &Facts) -> bool {
    match step {
        Step::Packages(names) => names
            .iter()
            .all(|entry| entry.split('|').any(|p| facts.packages.contains(p))),
        Step::User { name, .. } => runner::uid(name).is_ok(),
        Step::Dir(o) => Path::new(&o.path).is_dir() && owned_as(o),
        Step::File { owned, content, .. } => {
            fs::read(&owned.path).is_ok_and(|have| have == content.as_bytes()) && owned_as(owned)
        }
        Step::SecretFile { owned, .. } => owned_as(owned),
        Step::Link { path, target } => fs::read_link(path).is_ok_and(|t| t == Path::new(target)),
        Step::Service {
            unit, restart_when, ..
        } => facts.units.get(unit).is_some_and(|u| {
            u.running && !stale(u, &restart_paths(unit, restart_when), &facts.clock)
        }),
        Step::RemoveUnit { unit } => !Path::new(&format!("/etc/systemd/system/{unit}")).exists(),
        Step::Remove { path } => fs::symlink_metadata(path).is_err(),
        Step::RemoveUser { name } => runner::uid(name).is_err(),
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
        | Step::Script { .. }
        | Step::InstanceHost(_)
        | Step::InstanceImage(_)
        | Step::BridgeFirewall(_)
        | Step::DatabaseRemove { .. }
        | Step::WaitHttp { .. } => true,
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
    matches!((runner::uid(&o.owner), crate::executor::group_id(&o.group)), (Ok(uid), Ok(gid))
        if meta.uid() == uid && meta.gid() == gid && meta.mode() & 0o7777 == o.mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The current user and group names, so owner checks pass without root.
    fn me() -> (String, String) {
        // SAFETY: getpwuid/getgrgid return null or pointers to static records we copy at once.
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            let gr = libc::getgrgid(libc::getgid());
            let name =
                |p: *const libc::c_char| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
            (name((*pw).pw_name), name((*gr).gr_name))
        }
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-check-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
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
}
