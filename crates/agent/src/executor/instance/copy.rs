//! A stopped copy of a default's seed, readied before its first start. The seed keeps the default's units enabled, so at
//! boot the copy would run them with the default's settings: a queue worker on the default's database, FrankenPHP on the
//! default's address, the default's Schedules. Before the first start every unit of the prefix that starts at boot is
//! disabled: its link in a target's `.wants` folder goes. Inherited Schedule units, scripts and run records also go
//! before boot. The `processes` and `start` phases install and enable the copy's own Processes and web unit.
//!
//! The seed can also hold the default's Conn Server state, with the sessions that server issued. They go too,
//! so the copy holds only what its own create gives it.

use std::time::{Duration, Instant};

use orbit_incus::{FileKind, FilePath, Local};
use orbit_proto::ActionError;

use super::conn;
use super::incus::incus_error;
use crate::executor::processes::unit::marked as process_marked;
use crate::executor::schedules;

/// Where systemd links a unit enabled at boot, and the names of the prefix's units it may hold there.
const BOOT_LINKS: [(&str, &str, &str); 2] = [
    // Every service of the prefix: Processes and FrankenPHP.
    (
        "/etc/systemd/system/multi-user.target.wants",
        "-",
        ".service",
    ),
    // Schedule timers.
    (
        "/etc/systemd/system/timers.target.wants",
        "-schedule-",
        ".timer",
    ),
];

/// The files of a stopped container, read and changed without starting it.
pub trait Stopped {
    /// The names in folder `dir`; none when it is not there.
    fn list(&mut self, dir: &str) -> Result<Vec<String>, String>;
    /// The text of file `path`, or `None` when it is absent.
    fn read(&mut self, path: &str) -> Result<Option<String>, String>;
    /// Removes the file or link at `path` itself, or the folder at `path` with its tree.
    fn remove(&mut self, path: &str) -> Result<(), String>;
}

/// Removes every other Instance's Conn Server state and reports the paths removed.
pub fn remove_foreign_conn_state(fs: &mut impl Stopped, id: u64) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    for name in fs.list(conn::STATE_PARENT)? {
        if conn::foreign_state(&name, id) {
            let path = format!("{}/{name}", conn::STATE_PARENT);
            fs.remove(&path)?;
            removed.push(path);
        }
    }
    Ok(removed)
}

/// The default's personal state in its home folders: Git and GitHub credentials, SSH keys, the agent CLIs' logins,
/// sessions and logs, and shell histories. A copy for another user or node starts without them. Each goes whole, a link
/// as the link itself, never what it points to. `~/.cargo`, `~/.rustup`, `~/.cache`, `~/.conn` and `~/.orbit` stay: they
/// hold toolchains, caches, Conn state that has its own rule, and files the create installs after boot.
pub const HOME_STATE: [&str; 14] = [
    "/home/agent/.ssh",
    "/root/.ssh",
    "/home/agent/.git-credentials",
    "/root/.git-credentials",
    "/home/agent/.config/gh",
    "/root/.config/gh",
    "/home/agent/.netrc",
    "/root/.netrc",
    "/home/agent/.claude",
    "/home/agent/.claude.json",
    "/home/agent/.codex",
    "/home/agent/.bash_history",
    "/root/.bash_history",
    "/home/agent/.zsh_history",
];

/// Removes [`HOME_STATE`], the copies Claude Code leaves behind while it rewrites `~/.claude.json`
/// (`~/.claude.json.tmp.<pid>.<time>`), and the setup step logs of `prefix` ([`super::step_command::log_path`]), whose
/// output may hold the default's secrets. A repeat removes nothing.
pub fn scrub_home_state(fs: &mut impl Stopped, prefix: &str) -> Result<(), String> {
    for path in HOME_STATE {
        fs.remove(path)?;
    }
    for name in fs.list("/home/agent")? {
        if !name.contains('/') && name.starts_with(".claude.json.tmp.") {
            fs.remove(&format!("/home/agent/{name}"))?;
        }
    }
    for name in fs.list("/var/log")? {
        if super::step_command::is_log_name(prefix, &name) {
            fs.remove(&format!("/var/log/{name}"))?;
        }
    }
    Ok(())
}

/// Removes the boot link of every unit of `prefix`; answers the links it removed. A repeat removes nothing.
pub fn disable_boot_units(fs: &mut impl Stopped, prefix: &str) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    for (dir, infix, suffix) in BOOT_LINKS {
        let start = format!("{prefix}{infix}");
        for name in fs.list(dir)? {
            let ours = !name.contains('/')
                && name.len() > start.len() + suffix.len()
                && name.starts_with(&start)
                && name.ends_with(suffix);
            if ours {
                let path = format!("{dir}/{name}");
                fs.remove(&path)?;
                removed.push(path);
            }
        }
    }
    Ok(removed)
}

/// Disables inherited boot units and removes Schedule and Process artifacts while the container is stopped.
pub fn prepare_boot_units(fs: &mut impl Stopped, prefix: &str) -> Result<(), ActionError> {
    disable_boot_units(fs, prefix)
        .and_then(|_| purge_schedules(fs, prefix))
        .and_then(|_| purge_processes(fs, prefix))
        .map_err(|error| ActionError::coded("schedule.container_clone_cleanup_failed", error))
}

/// Removes inherited `<prefix>-process-<id>-<name>.service` unit files carrying Orbit's process marker and their
/// environment folders while the copy is stopped, so `processes` does not have to disable/delete/reload them after
/// boot.
fn purge_processes(fs: &mut impl Stopped, prefix: &str) -> Result<(), String> {
    let unit_prefix = format!("{prefix}-process-");
    let env_root = format!("/etc/{prefix}/processes");
    for name in fs.list("/etc/systemd/system")? {
        let Some((id, process_name)) = name
            .strip_prefix(&unit_prefix)
            .and_then(|rest| rest.strip_suffix(".service"))
            .and_then(|rest| rest.split_once('-'))
        else {
            continue;
        };
        let Some(id) = id.parse::<u64>().ok().filter(|id| *id > 0) else {
            continue;
        };
        if !orbit_proto::is_process_name(process_name) {
            continue;
        }
        let path = format!("/etc/systemd/system/{name}");
        if fs
            .read(&path)?
            .is_some_and(|text| process_marked(&text, id))
        {
            fs.remove(&path)?;
            fs.remove(&format!("{env_root}/{id}"))?;
        }
    }
    Ok(())
}

fn purge_schedules(fs: &mut impl Stopped, prefix: &str) -> Result<(), String> {
    let schedule = schedules::unit_prefix(prefix);
    let stamp = format!("stamp-{schedule}");
    for (dir, prefix, suffixes) in [
        (
            "/etc/systemd/system",
            schedule.as_str(),
            [".service", ".timer"].as_slice(),
        ),
        (
            "/var/lib/systemd/timers",
            stamp.as_str(),
            [".timer"].as_slice(),
        ),
    ] {
        for name in fs.list(dir)? {
            if suffixes.iter().any(|suffix| {
                name.strip_prefix(prefix)
                    .and_then(|name| name.strip_suffix(suffix))
                    .is_some_and(schedules::spec::valid_id)
            }) {
                fs.remove(&format!("{dir}/{name}"))?;
            }
        }
    }
    for dir in [
        schedules::scripts_dir(prefix),
        schedules::candidates_dir(prefix),
        schedules::runs::folder(prefix),
        schedules::runs::held_folder(prefix),
    ] {
        fs.remove(&dir)?;
    }
    Ok(())
}

/// A stopped container through the Incus file API: nothing in it runs.
pub struct Container<'a> {
    pub project: &'a str,
    pub name: &'a str,
}

impl Stopped for Container<'_> {
    fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
        let path = FilePath::new(self.project, self.name, dir).map_err(incus_error)?;
        Local::default()
            .list_files(path, Instant::now() + Duration::from_secs(60))
            .map_err(incus_error)
    }

    fn read(&mut self, path: &str) -> Result<Option<String>, String> {
        let path = FilePath::new(self.project, self.name, path).map_err(incus_error)?;
        let mut bytes = Vec::new();
        Ok(Local::default()
            .get_file(path, &mut bytes, Instant::now() + Duration::from_secs(60))
            .map_err(incus_error)?
            .map(|_| String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        self.remove_on(
            &Local::default(),
            path,
            Instant::now() + Duration::from_secs(300),
        )
    }
}

impl Container<'_> {
    fn remove_on(&self, client: &Local, path: &str, deadline: Instant) -> Result<(), String> {
        let path = FilePath::new(self.project, self.name, path).map_err(incus_error)?;
        let Some(info) = client.stat_file(path, deadline).map_err(incus_error)? else {
            return Ok(());
        };
        let removed = if info.kind == FileKind::Directory {
            client.delete_tree(path, deadline)
        } else {
            client.delete_file(path, deadline)
        };
        removed.map(drop).map_err(incus_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn stopped_copy_deletes_a_directory_tree_and_only_the_symlink_itself() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        let copy = Container {
            project: "orbit-dev",
            name: "demo",
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        for (path, target, kind, headers) in [
            (
                "/var/state",
                "%2Fvar%2Fstate",
                "directory",
                ["Content-Length: 0", "X-Incus-force: true"].as_slice(),
            ),
            (
                "/etc/link",
                "%2Fetc%2Flink",
                "symlink",
                ["Content-Length: 0"].as_slice(),
            ),
            // A linked `~/.claude` goes as the link: no recursive delete follows it.
            (
                "/home/agent/.claude",
                "%2Fhome%2Fagent%2F.claude",
                "symlink",
                ["Content-Length: 0"].as_slice(),
            ),
        ] {
            let url = format!("/1.0/instances/demo/files?project=orbit-dev&path={target} HTTP/1.0");
            let head = format!(
                "HTTP/1.0 200 OK\r\nX-Incus-type: {kind}\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\nContent-Length: 0\r\n\r\n",
            );
            fake.file_exchange(&format!("HEAD {url}"), &[], b"", head.as_bytes());
            fake.file_exchange(
                &format!("DELETE {url}"),
                headers,
                b"",
                b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
            );
            copy.remove_on(&client, path, deadline)
                .expect("remove copy entry");
        }
        fake.assert_file_exchanges_finished();
    }

    #[derive(Default)]
    struct Fake {
        dirs: BTreeMap<String, Vec<String>>,
        files: BTreeMap<String, String>,
        /// Folders that must never be listed.
        unlisted: Vec<String>,
    }

    impl Stopped for Fake {
        fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
            assert!(!self.unlisted.iter().any(|d| d == dir), "listed {dir}");
            Ok(self.dirs.get(dir).cloned().unwrap_or_default())
        }
        fn read(&mut self, path: &str) -> Result<Option<String>, String> {
            Ok(self.files.get(path).cloned())
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            self.files.remove(path);
            if self.dirs.remove(path).is_none()
                && let Some((dir, name)) = path.rsplit_once('/')
                && let Some(names) = self.dirs.get_mut(dir)
            {
                names.retain(|entry| entry != name);
            }
            Ok(())
        }
    }

    fn seed() -> Fake {
        let mut fake = Fake::default();
        fake.dirs.insert(
            BOOT_LINKS[0].0.into(),
            [
                "orbit-process-7-queue.service",
                "orbit-frankenphp.service",
                "ssh.service",
                "orbitx.service",
                "orbit-.service",
            ]
            .map(String::from)
            .into(),
        );
        fake.dirs.insert(
            BOOT_LINKS[1].0.into(),
            ["orbit-schedule-3.timer", "apt-daily.timer"]
                .map(String::from)
                .into(),
        );
        fake
    }

    #[test]
    fn a_copy_starts_none_of_the_seeds_units_at_boot() {
        let mut fake = seed();
        let removed = disable_boot_units(&mut fake, "orbit").unwrap();
        assert_eq!(
            removed,
            [
                "/etc/systemd/system/multi-user.target.wants/orbit-process-7-queue.service",
                "/etc/systemd/system/multi-user.target.wants/orbit-frankenphp.service",
                "/etc/systemd/system/timers.target.wants/orbit-schedule-3.timer",
            ]
        );
        assert_eq!(
            fake.dirs[BOOT_LINKS[0].0],
            ["ssh.service", "orbitx.service", "orbit-.service"]
        );
        assert_eq!(fake.dirs[BOOT_LINKS[1].0], ["apt-daily.timer"]);
    }

    #[test]
    fn stopped_copy_purges_inherited_schedules_before_boot() {
        let mut fake = seed();
        let id = "11111111-1111-4111-8111-111111111111";
        let timer = format!("orbit-schedule-{id}.timer");
        let service = format!("orbit-schedule-{id}.service");
        fake.dirs
            .get_mut(BOOT_LINKS[1].0)
            .unwrap()
            .push(timer.clone());
        fake.dirs.insert(
            "/etc/systemd/system".into(),
            vec![
                timer.clone(),
                service,
                "orbit-schedule-reports.service".into(),
            ],
        );
        fake.dirs.insert(
            "/var/lib/systemd/timers".into(),
            vec![format!("stamp-{timer}"), "stamp-apt-daily.timer".into()],
        );
        for folder in [
            schedules::scripts_dir("orbit"),
            schedules::candidates_dir("orbit"),
            schedules::runs::folder("orbit"),
            schedules::runs::held_folder("orbit"),
        ] {
            fake.dirs.insert(folder, vec![id.into()]);
        }

        prepare_boot_units(&mut fake, "orbit").unwrap();
        prepare_boot_units(&mut fake, "orbit").unwrap();
        assert_eq!(fake.dirs[BOOT_LINKS[1].0], ["apt-daily.timer"]);
        assert_eq!(
            fake.dirs["/etc/systemd/system"],
            ["orbit-schedule-reports.service"]
        );
        assert_eq!(
            fake.dirs["/var/lib/systemd/timers"],
            ["stamp-apt-daily.timer"]
        );
        assert_eq!(fake.dirs.len(), 4);
    }

    #[test]
    fn a_repeat_or_missing_folders_change_nothing() {
        let mut fake = seed();
        disable_boot_units(&mut fake, "orbit").unwrap();
        assert!(disable_boot_units(&mut fake, "orbit").unwrap().is_empty());
        assert!(
            disable_boot_units(&mut Fake::default(), "orbit")
                .unwrap()
                .is_empty()
        );
    }

    /// Against the node's Incus: `ORBIT_COPY_PROOF=<project>/<container>` names a stopped copy of a seed and
    /// `ORBIT_COPY_PROOF_ID` the copy's Instance id.
    #[test]
    #[ignore = "needs a stopped Incus container named in ORBIT_COPY_PROOF"]
    fn a_real_stopped_copy_loses_its_boot_links() {
        let target = std::env::var("ORBIT_COPY_PROOF").unwrap();
        let (project, name) = target.split_once('/').unwrap();
        let mut copy = Container { project, name };
        let removed = disable_boot_units(&mut copy, "orbit").unwrap();
        println!("removed: {removed:?}");
        assert!(!removed.is_empty());
        assert!(disable_boot_units(&mut copy, "orbit").unwrap().is_empty());
        let id = std::env::var("ORBIT_COPY_PROOF_ID")
            .unwrap()
            .parse()
            .unwrap();
        let removed = remove_foreign_conn_state(&mut copy, id).unwrap();
        println!("removed: {removed:?}");
        assert!(!removed.is_empty());
        assert!(remove_foreign_conn_state(&mut copy, id).unwrap().is_empty());
    }

    fn seed_credentials() -> Fake {
        let mut fake = Fake::default();
        fake.dirs.insert(
            conn::STATE_PARENT.into(),
            [
                "instance-5",
                "instance-5.project",
                "instance-9",
                "instance-9.project",
                "instance-",
                "instance-x",
                "settings.json",
            ]
            .map(String::from)
            .into(),
        );
        fake
    }

    #[test]
    fn a_copy_keeps_none_of_the_defaults_conn_state() {
        let mut fake = seed_credentials();
        let removed = remove_foreign_conn_state(&mut fake, 9).unwrap();
        assert_eq!(
            removed,
            [
                "/home/agent/.conn/instance-5",
                "/home/agent/.conn/instance-5.project",
            ]
        );
        assert_eq!(
            fake.dirs[conn::STATE_PARENT],
            [
                "instance-9",
                "instance-9.project",
                "instance-",
                "instance-x",
                "settings.json"
            ]
        );
        assert!(remove_foreign_conn_state(&mut fake, 9).unwrap().is_empty());
        assert!(
            remove_foreign_conn_state(&mut Fake::default(), 9)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stopped_copy_purges_inherited_marked_processes_and_keeps_unmarked_units() {
        let mut fake = seed();
        fake.dirs.insert(
            "/etc/systemd/system".into(),
            vec![
                "orbit-process-7-queue.service".into(),
                "orbit-process-9-foreign.service".into(),
                "orbit-frankenphp.service".into(),
            ],
        );
        fake.files.insert(
            "/etc/systemd/system/orbit-process-7-queue.service".into(),
            "[Unit]\nX-Orbit-Process-ID=7\n".into(),
        );
        fake.files.insert(
            "/etc/systemd/system/orbit-process-9-foreign.service".into(),
            "[Unit]\nDescription=Not Orbit\n".into(),
        );
        fake.dirs
            .insert("/etc/orbit/processes/7".into(), vec!["abc.env".into()]);

        prepare_boot_units(&mut fake, "orbit").unwrap();
        assert_eq!(
            fake.dirs["/etc/systemd/system"],
            [
                "orbit-process-9-foreign.service",
                "orbit-frankenphp.service"
            ]
        );
        assert!(!fake.dirs.contains_key("/etc/orbit/processes/7"));
    }

    #[test]
    fn a_copy_keeps_none_of_the_defaults_home_credentials_and_keeps_its_toolchains() {
        let mut fake = Fake::default();
        let kept = [
            ".cargo",
            ".rustup",
            ".cache",
            ".conn",
            ".orbit",
            ".profile",
            ".claude.json.backup",
        ];
        let mut home: Vec<String> = kept.map(String::from).into();
        home.extend([".claude.json.tmp.123.456".into(), ".claude.json".into()]);
        fake.dirs.insert("/home/agent".into(), home);
        fake.dirs.insert(
            "/var/log".into(),
            [
                "orbit-step-migrate.log",
                "orbit-step-x.txt",
                "orbit-step-build.debug.log",
                "alt-step-a.log",
            ]
            .map(String::from)
            .into(),
        );
        for path in HOME_STATE {
            fake.files.insert(path.into(), "secret".into());
        }
        // Whatever the agent CLIs' folders hold, a guide link or a real `skills` folder included, they go whole: the
        // scrub never lists them, so a linked folder is never followed.
        for dir in ["/home/agent/.claude", "/home/agent/.codex"] {
            fake.dirs.insert(
                dir.into(),
                ["CLAUDE.md", "AGENTS.md", "skills", "auth.json"]
                    .map(String::from)
                    .into(),
            );
            fake.unlisted.push(dir.into());
        }
        scrub_home_state(&mut fake, "orbit").unwrap();
        scrub_home_state(&mut fake, "orbit").unwrap();
        assert!(fake.files.is_empty(), "{:?}", fake.files);
        assert_eq!(fake.dirs["/home/agent"], kept);
        assert!(!fake.dirs.contains_key("/home/agent/.claude"));
        assert!(!fake.dirs.contains_key("/home/agent/.codex"));
        assert_eq!(
            fake.dirs["/var/log"],
            [
                "orbit-step-x.txt",
                "orbit-step-build.debug.log",
                "alt-step-a.log"
            ]
        );
    }

    #[test]
    fn only_the_configured_prefix_is_touched() {
        let mut fake = seed();
        assert!(disable_boot_units(&mut fake, "alt").unwrap().is_empty());
    }
}
