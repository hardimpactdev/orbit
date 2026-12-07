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
    /// Units that are enabled (or static) and active.
    pub running_units: BTreeSet<String>,
}

impl Facts {
    /// Reads the units every `Service` step in `plans` names, with one `systemctl show` call.
    /// `packages` comes from the caller, which reads dpkg's status once for the Tool versions too.
    pub fn read(packages: BTreeSet<String>, plans: &[&[Step]]) -> Self {
        let units: BTreeSet<&str> = plans
            .iter()
            .flat_map(|steps| steps.iter())
            .filter_map(|step| match step {
                Step::Service { unit, .. } => Some(unit.as_str()),
                _ => None,
            })
            .collect();
        Self {
            packages,
            running_units: running_units(&units.into_iter().collect::<Vec<_>>()),
        }
    }
}

/// Units that `systemctl show` reports both enabled (or static) and active.
fn running_units(units: &[&str]) -> BTreeSet<String> {
    if units.is_empty() {
        return BTreeSet::new();
    }
    let out = Command::new("systemctl")
        .args(["show", "--property=Id,UnitFileState,ActiveState", "--"])
        .args(units)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(out) => parse_show(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => BTreeSet::new(),
    }
}

/// Parses `systemctl show` output: one block of `Key=value` lines per unit, blank-line separated.
fn parse_show(text: &str) -> BTreeSet<String> {
    text.split("\n\n")
        .filter_map(|block| {
            let fields: BTreeMap<&str, &str> =
                block.lines().filter_map(|l| l.split_once('=')).collect();
            let enabled = matches!(
                fields.get("UnitFileState").copied(),
                Some("enabled" | "enabled-runtime" | "static" | "alias")
            );
            let active = fields.get("ActiveState").copied() == Some("active");
            (enabled && active).then(|| fields.get("Id").map(|id| id.to_string()))?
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
            Step::Link { path, .. } => Some(path.clone()),
            Step::RuntimeBuild(b) => Some(format!("{}/current", b.root)),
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
        Step::Service { unit, .. } => facts.running_units.contains(unit),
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
        Step::RuntimeBuild(b) => {
            fs::read_link(format!("{}/current", b.root)).is_ok_and(|t| t == Path::new(&b.version))
                && Path::new(&format!(
                    "{}/{}/php/{}/bin/php",
                    b.root, b.version, b.php_version
                ))
                .is_file()
        }
        // Container hosts, the PostgreSQL server's removal, cached fetches, scripts and waits are
        // not read: the plan digest of the last apply covers them.
        Step::Fetch { .. }
        | Step::Script { .. }
        | Step::InstanceHost(_)
        | Step::PostgresRemove { .. }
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
                reload: false,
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
            running_units: ["x.service".to_string()].into(),
        };
        assert_eq!(drift(&steps, &facts), Vec::<String>::new());

        // Each kind of drift is named by its step; the script is never run.
        fs::write(path("conf"), "edited").unwrap();
        fs::set_permissions(path("d"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(path("current")).unwrap();
        std::os::unix::fs::symlink("v0", path("current")).unwrap();
        let facts = Facts {
            packages: ["docker-ce".to_string()].into(),
            running_units: BTreeSet::new(),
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

    #[test]
    fn show_output_keeps_enabled_active_units() {
        let text = "Id=a.service\nUnitFileState=enabled\nActiveState=active\n\n\
                    Id=b.service\nUnitFileState=disabled\nActiveState=active\n\n\
                    Id=c.service\nUnitFileState=enabled\nActiveState=failed\n\n\
                    Id=docker.service\nUnitFileState=static\nActiveState=active\n\n\
                    Id=gone.service\nUnitFileState=\nActiveState=inactive\n";
        assert_eq!(
            parse_show(text),
            ["a.service", "docker.service"].map(String::from).into()
        );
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
