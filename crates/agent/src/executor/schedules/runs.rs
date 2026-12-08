//! The records of ended Schedule runs in the node's Instance containers (both development
//! Instances and production release containers).
//!
//! Each Schedule records its result in the guest. The observer reads running containers and sends results to the
//! Gateway. Stopping a release moves its remaining records to a local queue so the observer can deliver them after
//! the container stops. A result stays queued until the Gateway acknowledges it.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::DateTime;
use orbit_incus::{FilePath, Local};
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
    queued_at: Option<PathBuf>,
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
        queued_at: None,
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

#[derive(Default)]
struct Incus(Local);

fn file<'a>(project: &'a str, container: &'a str, path: &'a str) -> Result<FilePath<'a>, String> {
    FilePath::new(project, container, path).map_err(incus::incus_error)
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(SECS)
}

impl Backend for Incus {
    fn list(&self, project: &str) -> Result<String, String> {
        incus::command(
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
        incus::exec(project, container, SECS, argv)
    }

    fn list_files(&self, project: &str, container: &str, dir: &str) -> Result<Vec<String>, String> {
        self.0
            .list_files(file(project, container, dir)?, deadline())
            .map_err(incus::incus_error)
    }

    fn read_file(
        &self,
        project: &str,
        container: &str,
        path: &str,
    ) -> Result<Option<String>, String> {
        let mut bytes = Vec::new();
        let found = self
            .0
            .get_file(file(project, container, path)?, &mut bytes, deadline())
            .map_err(incus::incus_error)?;
        found
            .map(|_| String::from_utf8(bytes).map_err(|error| error.utf8_error().to_string()))
            .transpose()
    }

    fn delete_file(&self, project: &str, container: &str, path: &str) -> Result<(), String> {
        self.0
            .delete_file(file(project, container, path)?, deadline())
            .map(drop)
            .map_err(incus::incus_error)
    }
}

/// The observer reads running containers and the node's queue of runs from stopped releases.
pub fn collect(s: &Settings) -> Result<Vec<Ended>, String> {
    let mut queued = read_queue(&queue(s))?;
    match collect_with(&Incus::default(), s) {
        Ok(running) => queued.extend(running),
        Err(error) if queued.is_empty() => return Err(error),
        Err(error) => tracing::debug!(%error, "read running Schedule records"),
    }
    Ok(queued)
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
            for (id, name, running) in &containers {
                if !running {
                    continue;
                }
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

fn queue(s: &Settings) -> PathBuf {
    PathBuf::from(s.lib()).join("agent/schedule-runs")
}

fn read_queue(queue: &Path) -> Result<Vec<Ended>, String> {
    let entries = match fs::read_dir(queue) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("read Schedule run queue: {error}")),
    };
    let mut queued = Vec::new();
    for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        match serde_json::from_slice::<ScheduleRun>(&bytes) {
            Ok(run) => queued.push(Ended {
                project: String::new(),
                container: String::new(),
                running: false,
                record: String::new(),
                run,
                queued_at: Some(path),
            }),
            Err(error) => tracing::warn!(%error, "read queued Schedule run"),
        }
    }
    Ok(queued)
}

/// Moves the final Schedule records of a stopped release into the node's durable queue.
pub fn drain_stopped(s: &Settings, project: &str, container: &str, id: u64) -> Result<(), String> {
    drain_with(&Incus::default(), s, &queue(s), project, container, id)
}

fn drain_with(
    backend: &dyn Backend,
    s: &Settings,
    queue: &Path,
    project: &str,
    container: &str,
    id: u64,
) -> Result<(), String> {
    let folder = folder(&s.prefix);
    let entries = backend.list_files(project, container, &folder)?;
    if entries.is_empty() {
        return Ok(());
    }
    let live = backend.list(project).ok().and_then(|list| {
        release_containers(&list)
            .into_iter()
            .find(|(instance, _, running)| *instance == id && *running)
            .map(|(_, name, _)| name)
    });
    for entry in entries.into_iter().filter(|entry| spec::valid_id(entry)) {
        let path = format!("{folder}/{entry}");
        let Some(content) = backend.read_file(project, container, &path)? else {
            continue;
        };
        let timer = live.as_ref().and_then(|live| {
            let unit = format!("{}-schedule-{entry}.timer", s.prefix);
            backend
                .exec(project, live, &["sh", "-c", TIMER_STATE, "sh", &unit])
                .ok()
        });
        let line = format!(
            "{entry} {} {}",
            content.trim(),
            timer.as_deref().map_or("disabled -", str::trim)
        );
        let Some(record) = parse_in(project, container, false, id, &line) else {
            continue;
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(queue)
            .map_err(|error| format!("create Schedule run queue: {error}"))?;
        let parent = queue
            .parent()
            .ok_or("the Schedule run queue has no parent")?;
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("sync Schedule run queue parent: {error}"))?;
        let name = format!(
            "{container}-{entry}-{}.json",
            record.run.finished_at.timestamp()
        );
        let bytes = serde_json::to_vec(&record.run).map_err(|error| error.to_string())?;
        orbit_host::file_publish(
            &queue.join(name),
            &bytes,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        )
        .map_err(|error| format!("queue Schedule run: {error}"))?;
        backend.delete_file(project, container, &path)?;
    }
    Ok(())
}

/// Deletes the record of `ended` when it still holds the run that was reported.
pub fn acknowledge(s: &Settings, ended: &Ended) -> Result<(), String> {
    if let Some(path) = &ended.queued_at {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("remove queued Schedule run: {error}")),
        };
    }
    acknowledge_with(&Incus::default(), s, ended)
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
    use std::collections::HashMap;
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
    fn a_stopped_release_queues_its_runs_until_the_gateway_acknowledges_them() {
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
        assert_eq!(ended.len(), 1, "only the live release is read: {ended:?}");
        let pending = tempfile::tempdir().expect("queue directory");
        drain_with(&backend, &s, pending.path(), &prod, parked, 7).expect("queue parked runs");
        let queued = read_queue(pending.path()).expect("durable runs");
        assert_eq!(queued.len(), 1, "only a complete run is queued");
        let live_run = ended.iter().find(|e| e.run.schedule_id == ID).unwrap();
        assert_eq!(live_run.project, prod);
        assert_eq!(live_run.container, live);
        assert!(live_run.running);
        assert_eq!(live_run.run.instance_id, 7);
        assert_eq!(live_run.run.status, ScheduleRunStatus::Success);
        assert_eq!(live_run.run.timer_state, "enabled");

        let parked_run = &queued[0];
        assert_eq!(parked_run.run.schedule_id, OTHER);
        assert!(!parked_run.running);
        assert_eq!(parked_run.run.instance_id, 7);
        assert_eq!(parked_run.run.status, ScheduleRunStatus::Error);
        assert_eq!(parked_run.run.exit_code, Some(2));
        // Live release holds the enabled timer even though the run came from the parked release.
        assert_eq!(parked_run.run.timer_state, "enabled");

        // Acknowledge removes both records from their respective release containers.
        acknowledge_with(&backend, &s, live_run).unwrap();
        acknowledge(&s, parked_run).unwrap();
        assert!(
            read_queue(pending.path())
                .expect("queue after acknowledgement")
                .is_empty()
        );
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
}
