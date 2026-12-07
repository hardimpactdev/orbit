//! The records of ended Schedule runs in the node's Instance containers.
//!
//! Each Schedule's service ends with an `ExecStopPost` that writes `<runs>/<id>` as root (see `spec::stop_post`):
//! `<unix seconds> <SERVICE_RESULT> <EXIT_CODE> <EXIT_STATUS>`. [`collect`] reads every record of every running
//! container in one `incus exec` each, with the timer's state; the observer reports each one to the Gateway
//! (`schedule_runs`) and [`acknowledge`] removes it once the Gateway holds it. A record that changed since it was read
//! (a newer run ended) stays for the next read.
//!
//! The old agent reported the same facts from its `schedules-complete` `ExecStopPost`, over TLS to
//! `POST /schedules/{id}/complete` (`apps/agent/src/commands/schedules/runtime.rs`). The container cannot reach NATS, so
//! the record waits in the container and the agent carries it.

use chrono::DateTime;
use orbit_proto::{ScheduleRun, ScheduleRunStatus};

use super::super::instance::{self, incus};
use super::super::route;
use super::spec;
use crate::executor::roles::{Settings, instances, runtime::Flavor};

/// How long one read in a container may take.
const SECS: u64 = 30;

/// Prints `<id> <record> <is-enabled> <is-active>` for each record in `$1`; `$2` is the units' prefix.
const READ: &str = r#"[ -d "$1" ] || exit 0
for f in "$1"/*; do
  [ -f "$f" ] || continue
  id=${f##*/}
  e=$(systemctl is-enabled -- "$2$id.timer" 2>/dev/null)
  a=$(systemctl is-active -- "$2$id.timer" 2>/dev/null)
  echo "$id $(cat -- "$f") ${e:--} ${a:--}"
done"#;

/// Deletes the record `$1` when it still holds `$2`.
const ACKNOWLEDGE: &str = r#"[ "$(cat -- "$1" 2>/dev/null)" != "$2" ] || rm -f -- "$1""#;

/// The folder of the run records in a container whose names start with `prefix`.
pub fn folder(prefix: &str) -> String {
    format!("/var/lib/{prefix}/schedule-runs")
}

/// One ended run as a container holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The Incus project holding the container (`<prefix>-instances` or `<prefix>-releases`).
    pub project: String,
    /// The container name (`instance-<id>` or `instance-<id>-<sha12>`).
    pub container: String,
    /// The record's text, which [`acknowledge`] compares before it deletes the record.
    pub record: String,
    pub run: ScheduleRun,
}

/// Parses one line of [`READ`]. Answers `None` for a line that is not a whole, valid record.
pub fn parse(project: &str, container: &str, instance_id: u64, line: &str) -> Option<Ended> {
    let parts: Vec<&str> = line.split(' ').collect();
    let [id, seconds, result, code, status, enabled, active] = parts.as_slice() else {
        return None;
    };
    let token =
        |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !spec::valid_id(id) || ![result, code, status].iter().all(|t| token(t)) {
        return None;
    }
    let finished_at = DateTime::from_timestamp(seconds.parse().ok()?, 0)?;
    Some(Ended {
        project: project.to_owned(),
        container: container.to_owned(),
        record: format!("{seconds} {result} {code} {status}"),
        run: ScheduleRun {
            instance_id,
            schedule_id: (*id).to_owned(),
            finished_at,
            status: if *result == "success" {
                ScheduleRunStatus::Success
            } else {
                ScheduleRunStatus::Error
            },
            result: (*result).to_owned(),
            exit_code: if *code == "exited" {
                status.parse().ok()
            } else {
                None
            },
            timer_state: if *enabled == "enabled" && *active == "active" {
                "enabled"
            } else {
                "disabled"
            }
            .to_owned(),
        },
    })
}

/// The Instance ids of the running development containers in `list`, `incus list --format csv --columns ns` output.
fn running(list: &str) -> Vec<u64> {
    list.lines()
        .filter_map(|line| {
            let (name, status) = line.split_once(',')?;
            (status == "RUNNING").then_some(())?;
            name.strip_prefix("instance-")?.parse().ok()
        })
        .collect()
}

/// Running production release containers `(instance_id, container_name)` in `list`, `incus list --format csv --columns ns`.
fn running_releases(list: &str) -> Vec<(u64, String)> {
    list.lines()
        .filter_map(|line| {
            let (name, status) = line.split_once(',')?;
            (status == "RUNNING").then_some(())?;
            let rest = name.strip_prefix("instance-")?;
            let (id_str, sha) = rest.split_once('-')?;
            let id: u64 = id_str.parse().ok()?;
            (id > 0 && sha.len() == 12 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| (id, name.to_owned()))
        })
        .collect()
}

/// Every run record in the node's running development and live production Instance containers.
/// A container that cannot be read is left for the next read.
pub fn collect(s: &Settings) -> Result<Vec<Ended>, String> {
    let (folder, units) = (folder(&s.prefix), format!("{}-schedule-", s.prefix));
    let mut ended = Vec::new();
    let mut any_project = false;

    let dev_project = instance::project(s);
    if let Ok(list) = incus::command(
        SECS,
        &[
            "incus",
            "list",
            "--project",
            &dev_project,
            "--format",
            "csv",
            "--columns",
            "ns",
        ],
    ) {
        any_project = true;
        for id in running(&list) {
            let name = instance::container_name(id);
            match incus::exec(
                &dev_project,
                &name,
                SECS,
                &["sh", "-c", READ, "sh", &folder, &units],
            ) {
                Ok(out) => ended.extend(
                    out.lines()
                        .filter_map(|line| parse(&dev_project, &name, id, line)),
                ),
                Err(err) => tracing::debug!(%err, container = %name, "read Schedule runs"),
            }
        }
    }

    let prod_project = instances::project(s, Flavor::Production);
    let prod_root = route::production(s);
    if let Ok(list) = incus::command(
        SECS,
        &[
            "incus",
            "list",
            "--project",
            &prod_project,
            "--format",
            "csv",
            "--columns",
            "ns",
        ],
    ) {
        any_project = true;
        for (id, name) in running_releases(&list) {
            // Only collect from the currently live release container.
            let link = std::path::Path::new(&prod_root)
                .join(id.to_string())
                .join("live");
            if std::fs::read_link(&link)
                .ok()
                .and_then(|t| t.into_os_string().into_string().ok())
                .as_deref()
                != Some(name.as_str())
            {
                continue;
            }
            match incus::exec(
                &prod_project,
                &name,
                SECS,
                &["sh", "-c", READ, "sh", &folder, &units],
            ) {
                Ok(out) => ended.extend(
                    out.lines()
                        .filter_map(|line| parse(&prod_project, &name, id, line)),
                ),
                Err(err) => tracing::debug!(%err, container = %name, "read prod Schedule runs"),
            }
        }
    }

    if !any_project {
        return Err("neither instance nor release Incus project is available".into());
    }
    Ok(ended)
}

/// Deletes the record of `ended` when it still holds the run that was reported.
pub fn acknowledge(s: &Settings, ended: &Ended) -> Result<(), String> {
    let path = format!("{}/{}", folder(&s.prefix), ended.run.schedule_id);
    incus::exec(
        &ended.project,
        &ended.container,
        SECS,
        &["sh", "-c", ACKNOWLEDGE, "sh", &path, &ended.record],
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const ID: &str = "123e4567-e89b-42d3-a456-426614174000";

    #[test]
    fn records_parse_into_runs() {
        let ok = parse(
            "orbit-instances",
            "instance-7",
            7,
            &format!("{ID} 1765000000 success exited 0 enabled active"),
        )
        .unwrap();
        assert_eq!(ok.record, "1765000000 success exited 0");
        assert_eq!(ok.run.instance_id, 7);
        assert_eq!(ok.run.schedule_id, ID);
        assert_eq!(ok.run.finished_at.timestamp(), 1_765_000_000);
        assert_eq!(ok.run.status, ScheduleRunStatus::Success);
        assert_eq!(ok.run.exit_code, Some(0));
        assert_eq!(ok.run.timer_state, "enabled");

        let failed = parse(
            "orbit-instances",
            "instance-7",
            7,
            &format!("{ID} 1765000000 exit-code exited 3 disabled inactive"),
        )
        .unwrap();
        assert_eq!(failed.run.status, ScheduleRunStatus::Error);
        assert_eq!(failed.run.result, "exit-code");
        assert_eq!(failed.run.exit_code, Some(3));
        assert_eq!(failed.run.timer_state, "disabled");

        // A signal or the timeout ends the run without an exit status.
        let killed = parse(
            "orbit-instances",
            "instance-7",
            7,
            &format!("{ID} 1765000000 timeout killed TERM enabled inactive"),
        )
        .unwrap();
        assert_eq!(killed.run.status, ScheduleRunStatus::Error);
        assert_eq!(killed.run.exit_code, None);
        assert_eq!(killed.run.timer_state, "disabled");

        for bad in [
            format!("{ID} 1765000000 success exited 0 enabled"),
            "not-a-uuid 1765000000 success exited 0 enabled active".to_owned(),
            format!("{ID} soon success exited 0 enabled active"),
            format!("{ID} 1765000000 suc;cess exited 0 enabled active"),
            String::new(),
        ] {
            assert_eq!(parse("orbit-instances", "instance-7", 7, &bad), None, "{bad}");
        }
    }

    #[test]
    fn only_running_instance_containers_are_read() {
        let list = "instance-4,RUNNING\ninstance-5,STOPPED\nother,RUNNING\ninstance-x,RUNNING\ninstance-12,RUNNING\n";
        assert_eq!(running(list), [4, 12]);
        let releases = "prepare-instance-4,RUNNING\ninstance-4-aabbccddeeff,RUNNING\ninstance-5-001122334455,FROZEN\ninstance-6-short,RUNNING\n";
        assert_eq!(
            running_releases(releases),
            vec![(4, "instance-4-aabbccddeeff".to_owned())]
        );
    }

    /// The container scripts on a folder: the read prints each record with the timer's state, and the acknowledge
    /// deletes a record only while it still holds the reported run.
    #[test]
    fn the_read_and_acknowledge_scripts_keep_a_newer_record() {
        let root =
            std::env::temp_dir().join(format!("orbit-schedule-runs-{}", uuid::Uuid::new_v4()));
        let (runs, bin) = (root.join("runs"), root.join("bin"));
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let systemctl = bin.join("systemctl");
        std::fs::write(
            &systemctl,
            "#!/bin/sh\ncase \"$1\" in is-enabled) echo enabled;; is-active) echo active;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(
            &systemctl,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let record = runs.join(ID);
        std::fs::write(&record, "1765000000 success exited 0\n").unwrap();
        std::fs::write(runs.join(format!(".{ID}")), "partial").unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let sh = |script: &str, args: &[&str]| {
            let out = Command::new("sh")
                .args(["-c", script, "sh"])
                .args(args)
                .env("PATH", &path)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        let folder = runs.to_str().unwrap();
        let out = sh(READ, &[folder, "orbit-schedule-"]);
        let ended: Vec<Ended> = out
            .lines()
            .filter_map(|l| parse("orbit-instances", "instance-3", 3, l))
            .collect();
        assert_eq!(ended.len(), 1, "{out}");
        assert_eq!(ended[0].run.timer_state, "enabled");
        // A newer run ended after the read: its record stays.
        std::fs::write(&record, "1765000100 exit-code exited 1\n").unwrap();
        sh(ACKNOWLEDGE, &[record.to_str().unwrap(), &ended[0].record]);
        assert!(record.exists());
        let newer = parse(
            "orbit-instances",
            "instance-3",
            3,
            sh(READ, &[folder, "orbit-schedule-"]).trim(),
        )
        .unwrap();
        sh(ACKNOWLEDGE, &[record.to_str().unwrap(), &newer.record]);
        assert!(!record.exists());
        assert_eq!(sh(READ, &[folder, "orbit-schedule-"]), "");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
