//! The records of ended Schedule runs in the node's Instance containers (both development
//! Instances and production release containers).
//!
//! Each Schedule's service ends with an `ExecStopPost` that writes `<runs>/<id>` as root (see `spec::stop_post`):
//! `<unix seconds> <SERVICE_RESULT> <EXIT_CODE> <EXIT_STATUS>`. [`collect`] scans running development
//! containers, running production release containers (live or draining), and parked production
//! releases that still hold a pending run record; the observer reports each one to the Gateway
//! (`schedule_runs`) and [`acknowledge`] removes it once the Gateway holds it. A record that changed
//! since it was read (a newer run ended) stays for the next read.
//!
//! The old agent reported the same facts from its `schedules-complete` `ExecStopPost`, over TLS to
//! `POST /schedules/{id}/complete` (`apps/agent/src/commands/schedules/runtime.rs`). The container cannot reach NATS, so
//! the record waits in the container and the agent carries it.

use std::collections::HashMap;

use chrono::DateTime;
use orbit_proto::{ScheduleRun, ScheduleRunStatus};

use super::super::instance::{self, incus};
use super::super::roles::{Settings, instances, runtime::Flavor};
use super::spec;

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

/// Prints `<is-enabled> <is-active>` for timer `$1`.
const TIMER_STATE: &str = r#"e=$(systemctl is-enabled -- "$1" 2>/dev/null)
a=$(systemctl is-active -- "$1" 2>/dev/null)
echo "${e:--} ${a:--}""#;

/// Deletes the record `$1` when it still holds `$2`.
const ACKNOWLEDGE: &str = r#"[ "$(cat -- "$1" 2>/dev/null)" != "$2" ] || rm -f -- "$1""#;

/// The folder of the run records in a container whose names start with `prefix`.
pub fn folder(prefix: &str) -> String {
    format!("/var/lib/{prefix}/schedule-runs")
}

/// One ended run as a container holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The Incus project and container holding the record (dev instance or production release).
    pub project: String,
    pub container: String,
    /// Whether the container was running when read (stopped/parked releases acknowledge via Incus files API).
    pub running: bool,
    /// The record's text, which [`acknowledge`] compares before it deletes the record.
    pub record: String,
    pub run: ScheduleRun,
}

/// Parses one line of [`READ`]. Answers `None` for a line that is not a whole, valid record.
#[cfg(test)]
pub fn parse(instance_id: u64, line: &str) -> Option<Ended> {
    parse_in("", "", true, instance_id, line)
}

fn parse_in(
    project: &str,
    container: &str,
    running: bool,
    instance_id: u64,
    line: &str,
) -> Option<Ended> {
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
        running,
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

/// The running development Instance containers in `list`, `incus list --format csv --columns ns` output.
fn dev_containers(list: &str) -> Vec<(u64, String)> {
    list.lines()
        .filter_map(|line| {
            let (name, status) = line.split_once(',')?;
            (status == "RUNNING").then_some(())?;
            let id: u64 = name.strip_prefix("instance-")?.parse().ok()?;
            (id > 0).then(|| (id, name.to_owned()))
        })
        .collect()
}

/// The Instance id of a production release container `instance-<id>-<sha12>`, or `None` for
/// preparation containers (`prepare-instance-<id>`) and any other name.
fn release_instance_id(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("instance-")?;
    let (id, sha) = rest.split_once('-')?;
    let id: u64 = id.parse().ok().filter(|i| *i > 0)?;
    let valid_sha = sha.len() == 12
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid_sha.then_some(id)
}

/// Every running or stopped production release container in `list` (`(instance_id, name, running)`).
fn release_containers(list: &str) -> Vec<(u64, String, bool)> {
    list.lines()
        .filter_map(|line| {
            let (name, status) = line.split_once(',')?;
            let running = match status {
                "RUNNING" => true,
                "STOPPED" => false,
                _ => return None,
            };
            let id = release_instance_id(name)?;
            Some((id, name.to_owned(), running))
        })
        .collect()
}

/// Incus operations for reading and acknowledging Schedule run records. Fakeable in unit tests.
trait Backend {
    fn list(&self, project: &str) -> Result<String, String>;
    fn exec(&self, project: &str, container: &str, argv: &[&str]) -> Result<String, String>;
    /// Lists entry names in `dir` inside a container; `Ok(vec![])` when the directory is absent.
    fn list_files(&self, project: &str, container: &str, dir: &str) -> Result<Vec<String>, String>;
    /// Reads a file from a container; `Ok(None)` when absent.
    fn read_file(
        &self,
        project: &str,
        container: &str,
        path: &str,
    ) -> Result<Option<String>, String>;
    /// Deletes a file from a container; succeeds when already absent.
    fn delete_file(&self, project: &str, container: &str, path: &str) -> Result<(), String>;
}

fn is_not_found(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("not found") || lower.contains("no such file")
}

/// Runs `incus` commands for [`Incus`]. Tests plug in a fake CLI to exercise real command
/// construction without touching the host's Incus daemon.
trait Runner {
    fn command(&self, secs: u64, argv: &[&str]) -> Result<String, String>;
    fn exec(
        &self,
        project: &str,
        container: &str,
        secs: u64,
        argv: &[&str],
    ) -> Result<String, String>;
}

struct SystemRunner;

impl Runner for SystemRunner {
    fn command(&self, secs: u64, argv: &[&str]) -> Result<String, String> {
        incus::command(secs, argv)
    }

    fn exec(
        &self,
        project: &str,
        container: &str,
        secs: u64,
        argv: &[&str],
    ) -> Result<String, String> {
        incus::exec(project, container, secs, argv)
    }
}

/// Percent-encodes a query parameter value (as `orbit_host::at::At::state` does).
fn encode_query(value: &str, keep: &[u8]) -> String {
    use std::fmt::Write as _;
    value.bytes().fold(String::new(), |mut text, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || keep.contains(&byte) {
            text.push(char::from(byte));
        } else {
            let _ = write!(text, "%{byte:02X}");
        }
        text
    })
}

/// `/1.0/instances/<container>/files?project=<project>&path=<path>`: `incus query` refuses
/// `--project`, so the project goes in the query string alongside `path`.
fn files_url(project: &str, container: &str, path: &str) -> String {
    format!(
        "/1.0/instances/{container}/files?project={}&path={}",
        encode_query(project, b""),
        encode_query(path, b"/"),
    )
}

struct Incus<R = SystemRunner>(R);

impl<R: Runner> Backend for Incus<R> {
    fn list(&self, project: &str) -> Result<String, String> {
        self.0.command(
            SECS,
            &[
                "incus",
                "list",
                "--project",
                project,
                "--format",
                "csv",
                "--columns",
                "ns",
            ],
        )
    }

    fn exec(&self, project: &str, container: &str, argv: &[&str]) -> Result<String, String> {
        self.0.exec(project, container, SECS, argv)
    }

    fn list_files(&self, project: &str, container: &str, dir: &str) -> Result<Vec<String>, String> {
        let url = files_url(project, container, dir);
        match self.0.command(SECS, &["incus", "query", "--", &url]) {
            Ok(out) => serde_json::from_str(&out).map_err(|e| format!("parse file list: {e}")),
            Err(err) if is_not_found(&err) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    fn read_file(
        &self,
        project: &str,
        container: &str,
        path: &str,
    ) -> Result<Option<String>, String> {
        let url = files_url(project, container, path);
        match self.0.command(SECS, &["incus", "query", "--", &url]) {
            Ok(out) => Ok(Some(out)),
            Err(err) if is_not_found(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn delete_file(&self, project: &str, container: &str, path: &str) -> Result<(), String> {
        let url = files_url(project, container, path);
        match self
            .0
            .command(SECS, &["incus", "query", "-X", "DELETE", "--", &url])
        {
            Ok(_) => Ok(()),
            Err(err) if is_not_found(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Every run record in the node's development Instance containers and production release
/// containers (live releases and parked releases that still hold a pending run). A container
/// that cannot be read is left for the next read.
pub fn collect(s: &Settings) -> Result<Vec<Ended>, String> {
    collect_with(&Incus(SystemRunner), s)
}

fn collect_with(backend: &dyn Backend, s: &Settings) -> Result<Vec<Ended>, String> {
    let dev_project = instances::project(s, Flavor::Development);
    let prod_project = instances::project(s, Flavor::Production);
    let (folder, units) = (folder(&s.prefix), format!("{}-schedule-", s.prefix));
    let mut ended = Vec::new();
    let mut dev_err = None;
    let mut prod_err = None;

    match backend.list(&dev_project) {
        Ok(list) => {
            for (id, name) in dev_containers(&list) {
                match backend.exec(
                    &dev_project,
                    &name,
                    &["sh", "-c", READ, "sh", &folder, &units],
                ) {
                    Ok(out) => ended.extend(
                        out.lines()
                            .filter_map(|line| parse_in(&dev_project, &name, true, id, line)),
                    ),
                    Err(err) => tracing::warn!(%err, container = %name, "read Schedule runs"),
                }
            }
        }
        Err(err) => {
            tracing::debug!(%err, project = %dev_project, "list development containers");
            dev_err = Some(err);
        }
    }

    match backend.list(&prod_project) {
        Ok(list) => {
            let containers = release_containers(&list);
            let mut live_running: HashMap<u64, String> = HashMap::new();
            for (id, name, running) in &containers {
                if !running {
                    continue;
                }
                live_running.entry(*id).or_insert_with(|| name.clone());
                match backend.exec(
                    &prod_project,
                    name,
                    &["sh", "-c", READ, "sh", &folder, &units],
                ) {
                    Ok(out) => ended.extend(
                        out.lines()
                            .filter_map(|line| parse_in(&prod_project, name, true, *id, line)),
                    ),
                    Err(err) => tracing::warn!(%err, container = %name, "read Schedule runs"),
                }
            }
            for (id, name, running) in &containers {
                if *running {
                    continue;
                }
                let entries = match backend.list_files(&prod_project, name, &folder) {
                    Ok(entries) => entries,
                    Err(err) => {
                        tracing::warn!(%err, container = %name, "list parked Schedule runs");
                        continue;
                    }
                };
                for entry in entries {
                    if !spec::valid_id(&entry) {
                        continue;
                    }
                    let path = format!("{folder}/{entry}");
                    let content = match backend.read_file(&prod_project, name, &path) {
                        Ok(Some(content)) => content,
                        Ok(None) => continue,
                        Err(err) => {
                            tracing::warn!(%err, container = %name, schedule = %entry, "read parked Schedule run");
                            continue;
                        }
                    };
                    let timer = match live_running.get(id) {
                        Some(live) => {
                            let unit = format!("{units}{entry}.timer");
                            backend
                                .exec(&prod_project, live, &["sh", "-c", TIMER_STATE, "sh", &unit])
                                .map(|o| o.trim().to_owned())
                                .unwrap_or_else(|_| "disabled -".to_owned())
                        }
                        None => "disabled -".to_owned(),
                    };
                    let line = format!("{entry} {} {timer}", content.trim());
                    if let Some(record) = parse_in(&prod_project, name, false, *id, &line) {
                        ended.push(record);
                    }
                }
            }
        }
        Err(err) => {
            tracing::debug!(%err, project = %prod_project, "list release containers");
            prod_err = Some(err);
        }
    }

    if let (Some(err), Some(_)) = (dev_err, prod_err) {
        return Err(err);
    }
    Ok(ended)
}

/// Deletes the record of `ended` when it still holds the run that was reported.
pub fn acknowledge(s: &Settings, ended: &Ended) -> Result<(), String> {
    acknowledge_with(&Incus(SystemRunner), s, ended)
}

fn acknowledge_with(backend: &dyn Backend, s: &Settings, ended: &Ended) -> Result<(), String> {
    let path = format!("{}/{}", folder(&s.prefix), ended.run.schedule_id);
    let fallback_project;
    let project = if ended.project.is_empty() {
        fallback_project = instance::project(s);
        fallback_project.as_str()
    } else {
        ended.project.as_str()
    };
    let fallback_container;
    let container = if ended.container.is_empty() {
        fallback_container = instance::container_name(ended.run.instance_id);
        fallback_container.as_str()
    } else {
        ended.container.as_str()
    };
    if ended.running
        && backend
            .exec(
                project,
                container,
                &["sh", "-c", ACKNOWLEDGE, "sh", &path, &ended.record],
            )
            .is_ok()
    {
        return Ok(());
    }
    // Stopped/parked release container (or one stopped between collect and acknowledge): verify the
    // record still matches before deleting via Incus files API.
    if backend
        .read_file(project, container, &path)?
        .as_deref()
        .map(str::trim)
        == Some(ended.record.as_str())
    {
        backend.delete_file(project, container, &path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::process::Command;

    const ID: &str = "123e4567-e89b-42d3-a456-426614174000";
    const OTHER: &str = "223e4567-e89b-42d3-a456-426614174000";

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
    fn only_running_dev_and_valid_release_containers_are_matched() {
        let dev = "instance-4,RUNNING\ninstance-5,STOPPED\nother,RUNNING\ninstance-x,RUNNING\ninstance-12,RUNNING\n";
        assert_eq!(
            dev_containers(dev),
            [(4, "instance-4".into()), (12, "instance-12".into())]
        );

        let prod = concat!(
            "prepare-instance-4,RUNNING\n",
            "instance-4-abcdef012345,RUNNING\n",
            "instance-4-0123456789ab,STOPPED\n",
            "instance-4-short,RUNNING\n",
            "instance-4-ABCDEF012345,RUNNING\n",
            "instance-9-fedcba987654,FROZEN\n",
        );
        assert_eq!(
            release_containers(prod),
            [
                (4, "instance-4-abcdef012345".into(), true),
                (4, "instance-4-0123456789ab".into(), false),
            ]
        );
    }

    #[derive(Default)]
    struct FakeBackend {
        lists: HashMap<String, Result<String, String>>,
        /// `(project, container) -> schedule_id -> record`
        files: RefCell<HashMap<(String, String), HashMap<String, String>>>,
        /// `(project, container) -> timer_unit -> "enabled active" | "disabled inactive"`
        timers: HashMap<(String, String), HashMap<String, String>>,
        execs: RefCell<Vec<(String, String, Vec<String>)>>,
    }

    impl Backend for FakeBackend {
        fn list(&self, project: &str) -> Result<String, String> {
            self.lists
                .get(project)
                .cloned()
                .unwrap_or_else(|| Err(format!("project {project} missing")))
        }

        fn exec(&self, project: &str, container: &str, argv: &[&str]) -> Result<String, String> {
            self.execs.borrow_mut().push((
                project.to_owned(),
                container.to_owned(),
                argv.iter().map(|s| (*s).to_owned()).collect(),
            ));
            let script = argv.get(2).copied().unwrap_or_default();
            if script == READ {
                let prefix = argv.get(5).copied().unwrap_or_default();
                let files = self.files.borrow();
                let Some(map) = files.get(&(project.to_owned(), container.to_owned())) else {
                    return Ok(String::new());
                };
                let mut lines = Vec::new();
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for id in keys {
                    let record = &map[id];
                    let timer = self
                        .timers
                        .get(&(project.to_owned(), container.to_owned()))
                        .and_then(|t| t.get(&format!("{prefix}{id}.timer")))
                        .map(String::as_str)
                        .unwrap_or("disabled inactive");
                    lines.push(format!("{id} {record} {timer}"));
                }
                return Ok(lines.join("\n"));
            }
            if script == TIMER_STATE {
                let unit = argv.get(4).copied().unwrap_or_default();
                let state = self
                    .timers
                    .get(&(project.to_owned(), container.to_owned()))
                    .and_then(|t| t.get(unit))
                    .map(String::as_str)
                    .unwrap_or("disabled inactive");
                return Ok(state.to_owned());
            }
            if script == ACKNOWLEDGE {
                let path = argv.get(4).copied().unwrap_or_default();
                let want = argv.get(5).copied().unwrap_or_default();
                let id = path.rsplit('/').next().unwrap_or_default();
                let mut files = self.files.borrow_mut();
                if let Some(map) = files.get_mut(&(project.to_owned(), container.to_owned()))
                    && map.get(id).map(String::as_str) == Some(want)
                {
                    map.remove(id);
                }
                return Ok(String::new());
            }
            Err(format!("unexpected exec: {argv:?}"))
        }

        fn list_files(
            &self,
            project: &str,
            container: &str,
            _dir: &str,
        ) -> Result<Vec<String>, String> {
            let files = self.files.borrow();
            let mut names: Vec<String> = files
                .get(&(project.to_owned(), container.to_owned()))
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            names.sort();
            Ok(names)
        }

        fn read_file(
            &self,
            project: &str,
            container: &str,
            path: &str,
        ) -> Result<Option<String>, String> {
            let id = path.rsplit('/').next().unwrap_or_default();
            Ok(self
                .files
                .borrow()
                .get(&(project.to_owned(), container.to_owned()))
                .and_then(|m| m.get(id))
                .cloned())
        }

        fn delete_file(&self, project: &str, container: &str, path: &str) -> Result<(), String> {
            let id = path.rsplit('/').next().unwrap_or_default();
            if let Some(map) = self
                .files
                .borrow_mut()
                .get_mut(&(project.to_owned(), container.to_owned()))
            {
                map.remove(id);
            }
            Ok(())
        }
    }

    /// Production-only node (no dev project): collects runs from both the live release container
    /// and a parked release with a pending run, ignores prepare-instance-*, and acknowledges both
    /// in their own project and container (preserving newer records).
    #[test]
    fn collects_and_acknowledges_live_and_parked_production_release_runs() {
        let s = crate::executor::tests::ctx().roles;
        let prod = instances::project(&s, Flavor::Production);
        let live = "instance-7-aaaaaaaaaaaa";
        let parked = "instance-7-bbbbbbbbbbbb";
        let mut backend = FakeBackend::default();
        // Dev project absent on an app-prod node.
        backend.lists.insert(
            prod.clone(),
            Ok(format!(
                "prepare-instance-7,RUNNING\n{live},RUNNING\n{parked},STOPPED\n"
            )),
        );
        backend.files.borrow_mut().insert(
            (prod.clone(), live.into()),
            HashMap::from([(ID.into(), "1765000200 success exited 0".into())]),
        );
        backend.files.borrow_mut().insert(
            (prod.clone(), parked.into()),
            HashMap::from([
                (OTHER.into(), "1765000100 exit-code exited 2".into()),
                (format!(".{OTHER}"), "partial".into()),
            ]),
        );
        backend.timers.insert(
            (prod.clone(), live.into()),
            HashMap::from([
                (
                    format!("orbit-schedule-{ID}.timer"),
                    "enabled active".into(),
                ),
                (
                    format!("orbit-schedule-{OTHER}.timer"),
                    "enabled active".into(),
                ),
            ]),
        );

        let ended = collect_with(&backend, &s).unwrap();
        assert_eq!(ended.len(), 2, "{ended:?}");
        let live_run = ended.iter().find(|e| e.run.schedule_id == ID).unwrap();
        assert_eq!(live_run.project, prod);
        assert_eq!(live_run.container, live);
        assert!(live_run.running);
        assert_eq!(live_run.run.instance_id, 7);
        assert_eq!(live_run.run.status, ScheduleRunStatus::Success);
        assert_eq!(live_run.run.timer_state, "enabled");

        let parked_run = ended.iter().find(|e| e.run.schedule_id == OTHER).unwrap();
        assert_eq!(parked_run.project, prod);
        assert_eq!(parked_run.container, parked);
        assert!(!parked_run.running);
        assert_eq!(parked_run.run.instance_id, 7);
        assert_eq!(parked_run.run.status, ScheduleRunStatus::Error);
        assert_eq!(parked_run.run.exit_code, Some(2));
        // Live release holds the enabled timer even though the run came from the parked release.
        assert_eq!(parked_run.run.timer_state, "enabled");

        // Acknowledge removes both records from their respective release containers.
        acknowledge_with(&backend, &s, live_run).unwrap();
        acknowledge_with(&backend, &s, parked_run).unwrap();
        assert!(
            !backend.files.borrow()[&(prod.clone(), live.into())].contains_key(ID),
            "live run record must be deleted"
        );
        assert!(
            !backend.files.borrow()[&(prod.clone(), parked.into())].contains_key(OTHER),
            "parked run record must be deleted"
        );
        // Never touched prepare-instance-7.
        assert!(
            !backend
                .execs
                .borrow()
                .iter()
                .any(|(_, c, _)| c == "prepare-instance-7")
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

    /// Exercises the real [`Incus`] backend's command construction for parked production releases:
    /// refuses `--project` on `incus query` (matching real Incus), requires `?project=` in the
    /// query URL, and verifies collect + acknowledge end to end.
    #[test]
    fn incus_query_puts_project_in_url_and_never_passes_project_flag() {
        struct FakeCli {
            prod_project: String,
            parked: String,
            folder: String,
            files: RefCell<HashMap<String, String>>,
            commands: RefCell<Vec<Vec<String>>>,
        }

        impl Runner for FakeCli {
            fn command(&self, _secs: u64, argv: &[&str]) -> Result<String, String> {
                self.commands
                    .borrow_mut()
                    .push(argv.iter().map(|a| (*a).to_owned()).collect());
                match argv {
                    ["incus", "list", "--project", project, ..] => {
                        if *project == self.prod_project {
                            Ok(format!("{},STOPPED\n", self.parked))
                        } else {
                            Err("Error: Project not found".into())
                        }
                    }
                    ["incus", "query", rest @ ..] => {
                        assert!(
                            !rest.contains(&"--project"),
                            "incus query refuses --project: {argv:?}"
                        );
                        let (method, url) = match rest {
                            ["--", url] => ("GET", *url),
                            ["-X", "DELETE", "--", url] => ("DELETE", *url),
                            other => panic!("unexpected incus query args: {other:?}"),
                        };
                        let prefix = format!(
                            "/1.0/instances/{}/files?project={}&path=",
                            self.parked, self.prod_project
                        );
                        let path = url
                            .strip_prefix(&prefix)
                            .unwrap_or_else(|| panic!("bad query URL {url}, expected {prefix}..."));
                        match method {
                            "GET" if path == self.folder => {
                                let mut names: Vec<String> =
                                    self.files.borrow().keys().cloned().collect();
                                names.sort();
                                Ok(serde_json::to_string(&names).unwrap())
                            }
                            "GET" => {
                                let id = path
                                    .strip_prefix(&format!("{}/", self.folder))
                                    .expect("file path under folder");
                                self.files
                                    .borrow()
                                    .get(id)
                                    .cloned()
                                    .ok_or_else(|| "Error: not found".into())
                            }
                            "DELETE" => {
                                let id = path
                                    .strip_prefix(&format!("{}/", self.folder))
                                    .expect("file path under folder");
                                self.files.borrow_mut().remove(id);
                                Ok(String::new())
                            }
                            _ => unreachable!(),
                        }
                    }
                    other => panic!("unexpected incus command: {other:?}"),
                }
            }

            fn exec(
                &self,
                _project: &str,
                _container: &str,
                _secs: u64,
                argv: &[&str],
            ) -> Result<String, String> {
                panic!("parked container must not use incus exec: {argv:?}")
            }
        }

        let s = crate::executor::tests::ctx().roles;
        let prod_project = instances::project(&s, Flavor::Production);
        let parked = "instance-7-bbbbbbbbbbbb".to_owned();
        let cli = FakeCli {
            prod_project: prod_project.clone(),
            parked: parked.clone(),
            folder: folder(&s.prefix),
            files: RefCell::new(HashMap::from([(
                OTHER.into(),
                "1765000100 exit-code exited 2\n".into(),
            )])),
            commands: RefCell::new(Vec::new()),
        };
        let backend = Incus(cli);

        let ended = collect_with(&backend, &s).unwrap();
        assert_eq!(ended.len(), 1, "{ended:?}");
        assert_eq!(ended[0].run.schedule_id, OTHER);
        assert_eq!(ended[0].run.exit_code, Some(2));
        assert!(!ended[0].running);

        acknowledge_with(&backend, &s, &ended[0]).unwrap();
        assert!(
            backend.0.files.borrow().is_empty(),
            "acknowledged run record must be deleted"
        );
        let queries: Vec<Vec<String>> = backend
            .0
            .commands
            .borrow()
            .iter()
            .filter(|c| c.get(1).map(String::as_str) == Some("query"))
            .cloned()
            .collect();
        // list_files + read_file (collect) + read_file + delete_file (acknowledge)
        assert_eq!(queries.len(), 4, "{queries:?}");
        assert!(queries.iter().all(|q| !q.iter().any(|a| a == "--project")));
        assert!(
            queries[3].iter().any(|a| a == "DELETE"),
            "acknowledge must DELETE via query: {:?}",
            queries[3]
        );
    }
}
