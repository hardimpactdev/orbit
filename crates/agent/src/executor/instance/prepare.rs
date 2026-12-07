//! Stopped-copy preparation before its first boot: purges every boot-enabled `<prefix>` unit,
//! timer, wants link, Process environment file, Schedule script, and Schedule run record inherited
//! from the default's seed snapshot, so the copy never runs the default's Schedules or Processes
//! against the default's `.env` before its own `.env`, Processes, and Schedules are installed.
//!
//! Ported from Orbit (`hardimpactdev/orbit` branch `feat/gateway-rust-migration`,
//! `apps/agent/crates/instance/src/prepare.rs`, `purge`). Unlike Orbit's `prepare`, Omega has no
//! nested-fleet tunnel unit (`TUNNEL_UNIT`), no `orbit-node-service-*` units, and installs the
//! copy's own Processes and Schedules after boot, so every inherited `<prefix>` Process and
//! Schedule artifact goes before the first boot.

use super::incus;
use crate::executor::schedules::runs;

/// Filesystem operations on a stopped copy's root filesystem through Incus.
pub(super) trait CopyFiles {
    /// Entry names in `folder`, or `None` when `folder` does not exist.
    fn list(&mut self, folder: &str) -> Result<Option<Vec<String>>, String>;
    /// Unlinks a file or symbolic link without following a final link.
    fn delete(&mut self, path: &str) -> Result<bool, String>;
}

struct IncusCopyFiles<'a> {
    project: &'a str,
    name: &'a str,
}

impl CopyFiles for IncusCopyFiles<'_> {
    fn list(&mut self, folder: &str) -> Result<Option<Vec<String>>, String> {
        incus::list_dir(self.project, self.name, folder)
    }

    fn delete(&mut self, path: &str) -> Result<bool, String> {
        incus::delete_file(self.project, self.name, path)
    }
}

/// Purges every boot-enabled `<prefix>` unit, timer, wants link, Process environment file,
/// Schedule script, and Schedule run record from the stopped copy `name`.
pub(super) fn purge_seed_units(project: &str, name: &str, prefix: &str) -> Result<usize, String> {
    let mut files = IncusCopyFiles { project, name };
    purge_with(&mut files, prefix)
}

/// Pure purge over [`CopyFiles`]: removes `.wants` symlinks first, then unit files, Process
/// environment files, Schedule scripts, Schedule run records, and persistent timer stamps. Fails
/// closed with `schedule.container_clone_cleanup_failed` on any unexpected read or delete error.
pub(super) fn purge_with(files: &mut impl CopyFiles, prefix: &str) -> Result<usize, String> {
    struct Prefixes {
        unit: String,
        process: String,
        schedule: String,
        stamp: String,
    }
    type Matcher = fn(&str, &Prefixes) -> bool;

    let prefixes = Prefixes {
        unit: format!("{prefix}-"),
        process: format!("{prefix}-process-"),
        schedule: format!("{prefix}-schedule-"),
        stamp: format!("stamp-{prefix}-schedule-"),
    };
    let processes_dir = format!("/etc/{prefix}/processes");
    let schedules_dir = format!("/etc/{prefix}/schedules");
    let schedule_runs_dir = runs::folder(prefix);

    let folders: [(&str, Matcher); 7] = [
        ("/etc/systemd/system/multi-user.target.wants", |item, p| {
            item.starts_with(&p.unit) && item.ends_with(".service")
        }),
        ("/etc/systemd/system/timers.target.wants", |item, p| {
            item.starts_with(&p.unit) && item.ends_with(".timer")
        }),
        ("/etc/systemd/system", |item, p| {
            (item.starts_with(&p.process) && item.ends_with(".service"))
                || (item.starts_with(&p.schedule)
                    && (item.ends_with(".service") || item.ends_with(".timer")))
        }),
        (&processes_dir, |item, _| !item.is_empty()),
        (&schedules_dir, |item, _| {
            item.ends_with(".sh") || item.ends_with(".complete")
        }),
        (&schedule_runs_dir, |item, _| !item.is_empty()),
        ("/var/lib/systemd/timers", |item, p| {
            item.starts_with(&p.stamp) && item.ends_with(".timer")
        }),
    ];

    let mut links = Vec::new();
    let mut remove = Vec::new();
    for (folder, matches) in folders {
        let Some(mut listed) = files
            .list(folder)
            .map_err(|e| format!("schedule.container_clone_cleanup_failed: {folder}: {e}"))?
        else {
            continue;
        };
        listed.sort();
        for item in listed {
            if item.contains('/') || item == "." || item == ".." {
                continue;
            }
            if matches(&item, &prefixes) {
                let path = format!("{folder}/{item}");
                if folder.ends_with(".wants") {
                    links.push(path);
                } else {
                    remove.push(path);
                }
            }
        }
    }

    // Delete wants links before the unit files they point to, matching Orbit's prepare.rs.
    let mut removed = 0;
    for path in links.iter().chain(remove.iter()) {
        if files
            .delete(path)
            .map_err(|e| format!("schedule.container_clone_cleanup_failed: {path}: {e}"))?
        {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Default)]
    struct FakeFiles {
        dirs: BTreeMap<String, Vec<String>>,
        fail_list: Option<String>,
        deleted: Vec<String>,
    }

    impl CopyFiles for FakeFiles {
        fn list(&mut self, folder: &str) -> Result<Option<Vec<String>>, String> {
            if self.fail_list.as_deref() == Some(folder) {
                return Err("incus socket failed".into());
            }
            Ok(self.dirs.get(folder).cloned())
        }

        fn delete(&mut self, path: &str) -> Result<bool, String> {
            self.deleted.push(path.to_owned());
            Ok(true)
        }
    }

    #[test]
    fn purges_schedule_process_and_web_boot_links_and_units_while_keeping_host_units() {
        let mut fake = FakeFiles::default();
        fake.dirs.insert(
            "/etc/systemd/system/multi-user.target.wants".into(),
            vec![
                "orbit-frankenphp.service".into(),
                "orbit-process-5-queue.service".into(),
                "ssh.service".into(),
            ],
        );
        fake.dirs.insert(
            "/etc/systemd/system/timers.target.wants".into(),
            vec![
                "orbit-schedule-11111111-1111-4111-8111-111111111111.timer".into(),
                "apt-daily.timer".into(),
            ],
        );
        fake.dirs.insert(
            "/etc/systemd/system".into(),
            vec![
                "orbit-frankenphp.service".into(),
                "orbit-mail-1025.socket".into(),
                "orbit-mail-1025.service".into(),
                "orbit-process-5-queue.service".into(),
                "orbit-schedule-11111111-1111-4111-8111-111111111111.service".into(),
                "orbit-schedule-11111111-1111-4111-8111-111111111111.timer".into(),
                "custom.service".into(),
            ],
        );
        fake.dirs
            .insert("/etc/orbit/processes".into(), vec!["5.env".into()]);
        fake.dirs.insert(
            "/etc/orbit/schedules".into(),
            vec![
                "11111111-1111-4111-8111-111111111111.sh".into(),
                "11111111-1111-4111-8111-111111111111.complete".into(),
                "README".into(),
            ],
        );
        fake.dirs.insert(
            "/var/lib/orbit/schedule-runs".into(),
            vec!["11111111-1111-4111-8111-111111111111".into()],
        );
        fake.dirs.insert(
            "/var/lib/systemd/timers".into(),
            vec![
                "stamp-orbit-schedule-11111111-1111-4111-8111-111111111111.timer".into(),
                "stamp-apt-daily.timer".into(),
            ],
        );

        let count = purge_with(&mut fake, "orbit").unwrap();
        assert_eq!(count, 11);
        // Wants symlinks come first, before unit files.
        assert_eq!(
            fake.deleted,
            vec![
                "/etc/systemd/system/multi-user.target.wants/orbit-frankenphp.service",
                "/etc/systemd/system/multi-user.target.wants/orbit-process-5-queue.service",
                "/etc/systemd/system/timers.target.wants/orbit-schedule-11111111-1111-4111-8111-111111111111.timer",
                "/etc/systemd/system/orbit-process-5-queue.service",
                "/etc/systemd/system/orbit-schedule-11111111-1111-4111-8111-111111111111.service",
                "/etc/systemd/system/orbit-schedule-11111111-1111-4111-8111-111111111111.timer",
                "/etc/orbit/processes/5.env",
                "/etc/orbit/schedules/11111111-1111-4111-8111-111111111111.complete",
                "/etc/orbit/schedules/11111111-1111-4111-8111-111111111111.sh",
                "/var/lib/orbit/schedule-runs/11111111-1111-4111-8111-111111111111",
                "/var/lib/systemd/timers/stamp-orbit-schedule-11111111-1111-4111-8111-111111111111.timer",
            ]
        );
    }

    #[test]
    fn respects_custom_prefix_and_missing_folders() {
        let mut fake = FakeFiles::default();
        fake.dirs.insert(
            "/etc/systemd/system/timers.target.wants".into(),
            vec![
                "orbit-omega-schedule-id.timer".into(),
                "orbit-schedule-id.timer".into(),
            ],
        );
        let count = purge_with(&mut fake, "orbit-omega").unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            fake.deleted,
            vec!["/etc/systemd/system/timers.target.wants/orbit-omega-schedule-id.timer"]
        );
    }

    #[test]
    fn fails_closed_when_listing_a_folder_errors() {
        let mut fake = FakeFiles {
            fail_list: Some("/etc/systemd/system/timers.target.wants".into()),
            ..FakeFiles::default()
        };
        let err = purge_with(&mut fake, "orbit").unwrap_err();
        assert!(
            err.starts_with("schedule.container_clone_cleanup_failed:"),
            "{err}"
        );
    }
}
