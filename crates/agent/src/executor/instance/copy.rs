//! A stopped copy of a default's seed, readied before its first start. The seed keeps the default's units enabled, so at
//! boot the copy would run them with the default's settings: a queue worker on the default's database, FrankenPHP on the
//! default's address, the default's Schedules. Before the first start every unit of the prefix that starts at boot is
//! disabled: its link in a target's `.wants` folder goes. The unit files stay; the `processes` phase removes the ones the
//! copy does not keep, and the `processes` and `start` phases enable the copy's own.
//!
//! The seed also holds the default's credentials: its GitHub write token and its Conn Server state, with the sessions
//! that server issued. They go too, so the copy holds only what its own create gives it.
//!
//! Ported from Orbit's `swamp/ansible/tasks/instance-container-phase.yml` ("Prepare the copy before its first start").

use serde_json::json;

use super::conn;
use super::incus::{self, host_error};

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
    /// Removes the file or link at `path` itself, or the folder at `path` with its tree.
    fn remove(&mut self, path: &str) -> Result<(), String>;
}

/// Removes another Instance's credentials from the copy of Instance `id`: the GitHub token at `token` and every other
/// Instance's Conn Server state. Answers the paths it removed. A repeat removes nothing.
pub fn remove_credentials(
    fs: &mut impl Stopped,
    token: &str,
    id: u64,
) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    let (dir, file) = token
        .rsplit_once('/')
        .ok_or("the token path has no folder")?;
    if fs.list(dir)?.iter().any(|n| n == file) {
        fs.remove(token)?;
        removed.push(token.to_owned());
    }
    for name in fs.list(conn::STATE_PARENT)? {
        if conn::foreign_state(&name, id) {
            let path = format!("{}/{name}", conn::STATE_PARENT);
            fs.remove(&path)?;
            removed.push(path);
        }
    }
    Ok(removed)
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

/// A stopped container through the Incus file API: nothing in it runs.
pub struct Container<'a> {
    pub project: &'a str,
    pub name: &'a str,
}

impl Stopped for Container<'_> {
    fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
        // `orbit-incus` has no folder listing; `incus query` reads it through the API as Orbit does. It refuses
        // `--project`, so the project goes in the query.
        let route = format!(
            "/1.0/instances/{}/files?project={}&path={dir}",
            self.name, self.project
        );
        match incus::command(60, &["incus", "query", "--", &route]) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{dir}: {e}")),
            Err(e) if e.to_lowercase().contains("not found") => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        orbit_host::file_ensure(
            &orbit_host::NodeSystem::new(),
            &json!({"state": "absent", "recursive": true, "path": path,
                "at": {"instance": {"project": self.project, "name": self.name}}}),
        )
        .map(drop)
        .map_err(host_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fake {
        dirs: BTreeMap<String, Vec<String>>,
    }

    impl Stopped for Fake {
        fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
            Ok(self.dirs.get(dir).cloned().unwrap_or_default())
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            let (dir, name) = path.rsplit_once('/').ok_or("no folder")?;
            let names = self.dirs.get_mut(dir).ok_or("no such folder")?;
            let at = names.iter().position(|n| n == name).ok_or("no such link")?;
            names.remove(at);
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
        let removed = remove_credentials(&mut copy, "/var/lib/orbit/github/token", id).unwrap();
        println!("removed: {removed:?}");
        assert!(!removed.is_empty());
        assert!(
            remove_credentials(&mut copy, "/var/lib/orbit/github/token", id)
                .unwrap()
                .is_empty()
        );
    }

    const TOKEN: &str = "/var/lib/orbit/github/token";

    fn seed_credentials() -> Fake {
        let mut fake = Fake::default();
        fake.dirs.insert(
            "/var/lib/orbit/github".into(),
            ["token", "notes"].map(String::from).into(),
        );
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
    fn a_copy_keeps_none_of_the_defaults_credentials() {
        let mut fake = seed_credentials();
        let removed = remove_credentials(&mut fake, TOKEN, 9).unwrap();
        assert_eq!(
            removed,
            [
                TOKEN,
                "/home/agent/.conn/instance-5",
                "/home/agent/.conn/instance-5.project",
            ]
        );
        assert_eq!(fake.dirs["/var/lib/orbit/github"], ["notes"]);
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
        assert!(remove_credentials(&mut fake, TOKEN, 9).unwrap().is_empty());
        assert!(
            remove_credentials(&mut Fake::default(), TOKEN, 9)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn only_the_configured_prefix_is_touched() {
        let mut fake = seed();
        assert!(disable_boot_units(&mut fake, "omega").unwrap().is_empty());
    }
}
