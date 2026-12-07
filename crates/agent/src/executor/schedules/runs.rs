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
use super::spec;
use crate::executor::roles::Settings;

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
    /// The record's text, which [`acknowledge`] compares before it deletes the record.
    pub record: String,
    pub run: ScheduleRun,
}

/// Parses one line of [`READ`]. Answers `None` for a line that is not a whole, valid record.
pub fn parse(instance_id: u64, line: &str) -> Option<Ended> {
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

/// The Instance ids of the running containers in `list`, `incus list --format csv --columns ns` output.
fn running(list: &str) -> Vec<u64> {
    list.lines()
        .filter_map(|line| {
            let (name, status) = line.split_once(',')?;
            (status == "RUNNING").then_some(())?;
            name.strip_prefix("instance-")?.parse().ok()
        })
        .collect()
}

/// Every run record on the host itself (Node Schedules, `instance_id == 0`) and in the node's running Instance
/// containers. A missing Incus installation or unreadable container never blocks host records.
pub fn collect(s: &Settings) -> Result<Vec<Ended>, String> {
    let (folder, units) = (folder(&s.prefix), format!("{}-schedule-", s.prefix));
    let mut ended = Vec::new();
    // 1. Host Node Schedules.
    if std::path::Path::new(&folder).is_dir()
        && let Ok(out) = std::process::Command::new("sh")
            .args(["-c", READ, "sh", &folder, &units])
            .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        ended.extend(text.lines().filter_map(|line| parse(0, line)));
    }
    // 2. Running Instance containers (optional: services nodes may have no Incus project).
    let project = instance::project(s);
    if let Ok(list) = incus::command(
        SECS,
        &[
            "incus",
            "list",
            "--project",
            &project,
            "--format",
            "csv",
            "--columns",
            "ns",
        ],
    ) {
        for id in running(&list) {
            let name = instance::container_name(id);
            match incus::exec(
                &project,
                &name,
                SECS,
                &["sh", "-c", READ, "sh", &folder, &units],
            ) {
                Ok(out) => ended.extend(out.lines().filter_map(|line| parse(id, line))),
                Err(err) => tracing::debug!(%err, container = %name, "read Schedule runs"),
            }
        }
    }
    Ok(ended)
}

/// Deletes the record of `ended` when it still holds the run that was reported.
pub fn acknowledge(s: &Settings, ended: &Ended) -> Result<(), String> {
    let path = format!("{}/{}", folder(&s.prefix), ended.run.schedule_id);
    if ended.run.instance_id == 0 {
        let out = std::process::Command::new("sh")
            .args(["-c", ACKNOWLEDGE, "sh", &path, &ended.record])
            .output()
            .map_err(|e| format!("acknowledge host schedule run: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        return Err("acknowledge host schedule run failed".into());
    }
    incus::exec(
        &instance::project(s),
        &instance::container_name(ended.run.instance_id),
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
            assert_eq!(parse(7, &bad), None, "{bad}");
        }
    }

    #[test]
    fn only_running_instance_containers_are_read() {
        let list = "instance-4,RUNNING\ninstance-5,STOPPED\nother,RUNNING\ninstance-x,RUNNING\ninstance-12,RUNNING\n";
        assert_eq!(running(list), [4, 12]);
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
        let ended: Vec<Ended> = out.lines().filter_map(|l| parse(3, l)).collect();
        assert_eq!(ended.len(), 1, "{out}");
        assert_eq!(ended[0].run.timer_state, "enabled");
        // A newer run ended after the read: its record stays.
        std::fs::write(&record, "1765000100 exit-code exited 1\n").unwrap();
        sh(ACKNOWLEDGE, &[record.to_str().unwrap(), &ended[0].record]);
        assert!(record.exists());
        let newer = parse(3, sh(READ, &[folder, "orbit-schedule-"]).trim()).unwrap();
        sh(ACKNOWLEDGE, &[record.to_str().unwrap(), &newer.record]);
        assert!(!record.exists());
        assert_eq!(sh(READ, &[folder, "orbit-schedule-"]), "");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
