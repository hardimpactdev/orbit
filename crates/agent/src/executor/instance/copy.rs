//! A stopped copy of a default's seed, readied before its first start. The seed keeps the default's units enabled, so at
//! boot the copy would run them with the default's settings: a queue worker on the default's database, FrankenPHP on the
//! default's address, the default's Schedules. Before the first start every unit of the prefix that starts at boot is
//! disabled: its link in a target's `.wants` folder goes. Inherited Schedule units, scripts and run records also go
//! before boot. The `processes` and `start` phases install and enable the copy's own Processes and web unit.
//!
//! The default's development mail sockets go as well: they would listen from the first boot and forward to where the
//! default's mail went when it took the seed. The copy's `mail` phase installs its own, if there is a Mailpit to use.
//!
//! The seed can also hold the default's Conn Server state, with the sessions that server issued. They go too,
//! so the copy holds only what its own create gives it.

use std::time::{Duration, Instant};

use orbit_incus::{FileKind, FilePath, Local};
use orbit_proto::ActionError;

use super::incus::incus_error;
use super::{conn, mail};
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
    /// Whether `path` itself is a regular file, not a link to one.
    fn is_file(&mut self, path: &str) -> Result<bool, String> {
        Ok(self.read(path)?.is_some())
    }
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
/// (`~/.claude.json.tmp.<pid>.<time>`). A repeat removes nothing.
pub fn scrub_home_state(fs: &mut impl Stopped) -> Result<(), String> {
    for path in HOME_STATE {
        fs.remove(path)?;
    }
    for name in fs.list("/home/agent")? {
        if !name.contains('/') && name.starts_with(".claude.json.tmp.") {
            fs.remove(&format!("/home/agent/{name}"))?;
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

/// Disables inherited boot units and removes Schedule, Process and mail artifacts while the container is stopped.
pub fn prepare_boot_units(fs: &mut impl Stopped, prefix: &str) -> Result<(), ActionError> {
    let t = std::time::Instant::now();
    disable_boot_units(fs, prefix)
        .and_then(|_| purge_schedules(fs, prefix))
        .and_then(|_| purge_processes(fs, prefix))
        .and_then(|_| purge_mail(fs, prefix))
        .map_err(|error| ActionError::coded("schedule.container_clone_cleanup_failed", error))?;
    tracing::info!(units_ms = t.elapsed().as_millis(), "copy boot cleanup");
    Ok(())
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

/// Removes the inherited development mail proxies of each port, with the link that starts them at boot. A port where
/// either unit is not Orbit's stays as the default had it, as [`mail::proxy`] would leave it.
fn purge_mail(fs: &mut impl Stopped, prefix: &str) -> Result<(), String> {
    for port in mail::PORTS {
        let base = mail::unit_base(prefix, port);
        let units = [".socket", ".service"].map(|kind| format!("/etc/systemd/system/{base}{kind}"));
        let mut ours = Vec::new();
        let mut foreign = false;
        for path in units {
            if fs.is_file(&path)? {
                match fs.read(&path)? {
                    Some(text) if text.starts_with(mail::MARKER) => ours.push(path),
                    _ => foreign = true,
                }
            } else {
                // A link, such as a masked unit; nothing at all is nobody's.
                foreign |= fs
                    .list("/etc/systemd/system")?
                    .iter()
                    .any(|name| path.ends_with(&format!("/{name}")));
            }
        }
        if foreign || ours.is_empty() {
            continue;
        }
        // The link first: a run cut off here leaves a socket that does not start, and its files for the next run.
        fs.remove(&format!("{}/{base}.socket", mail::WANTS))?;
        for path in ours {
            fs.remove(&path)?;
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

    fn is_file(&mut self, path: &str) -> Result<bool, String> {
        let path = FilePath::new(self.project, self.name, path).map_err(incus_error)?;
        Ok(Local::default()
            .stat_file(path, Instant::now() + Duration::from_secs(60))
            .map_err(incus_error)?
            .is_some_and(|info| info.kind == FileKind::File))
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
pub(super) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use crate::executor::roles::mailpit::tests::target;

    /// A stopped container's files in a folder, with real links.
    #[derive(Debug)]
    pub struct Tree(pub tempfile::TempDir);

    impl Tree {
        /// A seed of a default whose mail proxies forward to `target`, as [`mail::proxy`] writes and enables them.
        pub fn with_mail(target: orbit_proto::MailTarget) -> Self {
            let tree = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(tree.at(mail::WANTS)).unwrap();
            for (unit, content) in mail::units("orbit", target) {
                std::fs::write(tree.at(&format!("/etc/systemd/system/{unit}")), content).unwrap();
                if unit.ends_with(".socket") {
                    tree.link(&unit, &format!("../{unit}"));
                }
            }
            tree
        }

        fn at(&self, path: &str) -> PathBuf {
            self.0.path().join(path.trim_start_matches('/'))
        }

        fn link(&self, unit: &str, to: &str) {
            let link = self.at(&format!("{}/{unit}", mail::WANTS));
            std::os::unix::fs::symlink(to, link).unwrap();
        }

        /// The addresses systemd listens on after a boot: those of every socket unit enabled in `sockets.target`.
        pub fn listening(&self) -> Vec<String> {
            let mut all: Vec<String> = std::fs::read_dir(self.at(mail::WANTS))
                .unwrap()
                .filter_map(|link| std::fs::read_to_string(link.unwrap().path()).ok())
                .flat_map(|unit| {
                    unit.lines()
                        .filter_map(|line| line.strip_prefix("ListenStream="))
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .collect();
            all.sort();
            all
        }
    }

    impl Stopped for Tree {
        fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
            let Ok(entries) = std::fs::read_dir(self.at(dir)) else {
                return Ok(Vec::new());
            };
            Ok(entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect())
        }
        fn read(&mut self, path: &str) -> Result<Option<String>, String> {
            Ok(std::fs::read_to_string(self.at(path)).ok())
        }
        fn is_file(&mut self, path: &str) -> Result<bool, String> {
            Ok(std::fs::symlink_metadata(self.at(path)).is_ok_and(|m| m.is_file()))
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            let path = self.at(path);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
                Ok(_) => std::fs::remove_file(path),
                Err(_) => Ok(()),
            }
            .map_err(|e| e.to_string())
        }
    }

    #[test]
    fn a_copy_boots_without_the_seeds_mail_sockets() {
        let mut tree = Tree::with_mail(target("10.44.0.17", 1025));
        assert_eq!(tree.listening(), ["127.0.0.1:1025", "127.0.0.1:2525"]);
        for _ in 0..2 {
            prepare_boot_units(&mut tree, "orbit").unwrap();
            assert!(tree.listening().is_empty());
            // Neither a unit nor a link is left; the folder of the links is systemd's.
            assert_eq!(
                tree.list("/etc/systemd/system").unwrap(),
                ["sockets.target.wants"]
            );
            assert!(tree.list(mail::WANTS).unwrap().is_empty());
        }
    }

    /// A Project's own units under those names, whole or in part, and a unit it masked are not Orbit's to remove.
    #[test]
    fn a_copy_keeps_mail_units_that_are_not_orbits() {
        let mut tree = Tree::with_mail(target("10.44.0.17", 1025));
        let own = "[Socket]\nListenStream=127.0.0.1:2525\n";
        let socket = "/etc/systemd/system/orbit-mail-2525.socket";
        std::fs::write(tree.at(socket), own).unwrap();
        prepare_boot_units(&mut tree, "orbit").unwrap();
        assert_eq!(tree.listening(), ["127.0.0.1:2525"]);
        assert_eq!(tree.read(socket).unwrap().as_deref(), Some(own));

        let mut masked = Tree::with_mail(target("10.44.0.17", 1025));
        let service = "/etc/systemd/system/orbit-mail-1025.service";
        std::fs::remove_file(masked.at(service)).unwrap();
        std::os::unix::fs::symlink("/dev/null", masked.at(service)).unwrap();
        prepare_boot_units(&mut masked, "orbit").unwrap();
        assert_eq!(masked.listening(), ["127.0.0.1:1025"]);
        assert!(!masked.is_file(service).unwrap());
    }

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
        scrub_home_state(&mut fake).unwrap();
        scrub_home_state(&mut fake).unwrap();
        assert!(fake.files.is_empty(), "{:?}", fake.files);
        assert_eq!(fake.dirs["/home/agent"], kept);
        assert!(!fake.dirs.contains_key("/home/agent/.claude"));
        assert!(!fake.dirs.contains_key("/home/agent/.codex"));
    }

    #[test]
    fn only_the_configured_prefix_is_touched() {
        let mut fake = seed();
        assert!(disable_boot_units(&mut fake, "alt").unwrap().is_empty());
    }
}
