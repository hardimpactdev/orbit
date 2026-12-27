//! The records of ended Schedule runs in the node's Instance containers (both development
//! Instances and production release containers).
//!
//! Each Schedule's `ExecStopPost` records how a run ended in the guest's runs folder ([`folder`]). The guest's reporter
//! ([`super::reporter`]) sends the records to the agent's socket as they land; the agent identifies the container by the
//! caller's cgroup ([`caller`]) and keeps each run in a durable queue on the node ([`accept`]) until the Hub
//! acknowledges it. The agent never reads a container on a schedule. Stopping a release moves the records it still holds
//! into the same queue ([`drain_stopped`]).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::DateTime;
use orbit_incus::{FilePath, Local, LocalCommand};
use orbit_proto::{ScheduleRun, ScheduleRunStatus, ScheduleRunTrigger, ScheduleTimerState};

use super::super::instance::{self, incus};
use super::super::roles::{Settings, instances, runtime::Flavor};
use super::spec;

/// How long one container file call may take.
const SECS: u64 = 30;
/// The most run lines one report may carry: one per Schedule of the container.
pub const MAX_REPORT_LINES: usize = 1000;

/// The folder of the run records in a container whose names start with `prefix`. `ExecStopPost` writes here.
pub fn folder(prefix: &str) -> String {
    format!("/var/lib/{prefix}/schedule-runs")
}

/// Where a run that goes on keeps its start until `ExecStopPost` adds it to the record. A start left by a machine that
/// stopped is gone with `/run`.
pub fn starts_folder(prefix: &str) -> String {
    format!("/run/{prefix}-schedule-starts")
}

/// The folder the guest's reporter moves each record into before it sends it, and where a record stays until the agent
/// has queued it. The records leave [`folder`] at once, so the reporter's trigger never fires again for a record the
/// agent could not take.
pub fn held_folder(prefix: &str) -> String {
    format!("/var/lib/{prefix}/schedule-runs-held")
}

/// One ended run as a container holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The Incus project and container holding the record (dev instance or production release).
    pub project: String,
    pub container: String,
    /// The record's text ([`spec::render`] writes the service that leaves it).
    pub record: String,
    pub run: ScheduleRun,
    queued_at: Option<PathBuf>,
}

/// Parses one line `<id> <record> <is-enabled> <is-active>`. Answers `None` for a line that is not a whole, valid record.
#[cfg(test)]
pub fn parse(instance_id: u64, line: &str) -> Option<Ended> {
    parse_in("", "", Some(instance_id), line)
}

fn observed_timer_state(enabled: &str, active: &str) -> ScheduleTimerState {
    if enabled == "enabled" && active == "active" {
        ScheduleTimerState::Enabled
    } else {
        ScheduleTimerState::Disabled
    }
}

fn parse_in(project: &str, container: &str, instance_id: Option<u64>, line: &str) -> Option<Ended> {
    let (id, rest) = line.split_once(' ')?;
    let mut parts: Vec<&str> = rest.split(' ').collect();
    let (active, enabled) = (parts.pop()?, parts.pop()?);
    let record = parts.join(" ");
    let (seconds, result, code, status, start, trigger) = match parts.as_slice() {
        [seconds, result, code, status, start, trigger] => {
            (seconds, result, code, status, *start, *trigger)
        }
        // A service that no converge has given the start hook yet ([`super::converge_reporter`]).
        [seconds, result, code, status] => (seconds, result, code, status, "-", "-"),
        _ => return None,
    };
    let token =
        |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !spec::valid_id(id) || ![result, code, status].iter().all(|t| token(t)) {
        return None;
    }
    let finished_at = DateTime::from_timestamp(seconds.parse().ok()?, 0)?;
    let started_at = match start {
        "-" => None,
        start => Some(DateTime::from_timestamp(start.parse().ok()?, 0)?),
    };
    let trigger = match trigger {
        "-" => None,
        "timer" => Some(ScheduleRunTrigger::Timer),
        "manual" => Some(ScheduleRunTrigger::Manual),
        _ => return None,
    };
    Some(Ended {
        project: project.to_owned(),
        container: container.to_owned(),
        record,
        queued_at: None,
        run: ScheduleRun {
            instance_id,
            schedule_id: id.to_owned(),
            started_at,
            trigger,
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
            timer_state: Some(observed_timer_state(enabled, active)),
        },
    })
}

/// The container that sent a report, as the kernel names its cgroup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub project: String,
    pub container: String,
    pub instance_id: u64,
}

/// The Instance container whose top-level cgroup is `root` (`lxc.payload.<project>_<container>`): a development
/// container `instance-<id>` or a release container `instance-<id>-<sha12>`. Anything else is no caller.
pub fn caller(s: &Settings, root: &str) -> Option<Caller> {
    let dev = instances::project(s, Flavor::Development);
    let prod = instances::project(s, Flavor::Production);
    // A nested Instance's development container is in the node's nested project.
    let nested = instances::hosts_nested(s).then(|| instances::nested_project(s));
    let dev_container = |project: String| {
        let container = root.strip_prefix(&format!("lxc.payload.{project}_"))?;
        let id: u64 = container.strip_prefix("instance-")?.parse().ok()?;
        (id > 0 && container == instance::container_name(id)).then_some((project, container, id))
    };
    let (project, container, instance_id) =
        if let Some(found) = dev_container(dev).or_else(|| nested.and_then(dev_container)) {
            found
        } else {
            let container = root.strip_prefix(&format!("lxc.payload.{prod}_"))?;
            (prod, container, release_instance_id(container)?)
        };
    Some(Caller {
        project,
        container: container.to_owned(),
        instance_id,
    })
}

/// Takes a report from `caller`: each line `<id> <record> <is-enabled> <is-active>`. Every valid run goes into the
/// node's durable queue; the answer holds `<id> <record>` for each one, so the guest deletes exactly what the agent now
/// holds. Invalid lines are left out of the answer and stay in the guest.
pub fn accept(s: &Settings, caller: &Caller, report: &str) -> Result<String, String> {
    accept_in(&queue(s), caller, report)
}

pub(crate) fn accept_in(queue: &Path, caller: &Caller, report: &str) -> Result<String, String> {
    let mut held = String::new();
    for line in report.lines().take(MAX_REPORT_LINES) {
        let Some(ended) = parse_in(
            &caller.project,
            &caller.container,
            Some(caller.instance_id),
            line,
        ) else {
            continue;
        };
        enqueue(queue, &ended)?;
        held.push_str(&format!("{} {}\n", ended.run.schedule_id, ended.record));
    }
    Ok(held)
}

/// The production release container `instance-<id>-<sha12>`'s Instance id, or `None` for preparation containers
/// (`prepare-instance-<id>`) and any other name.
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

/// Enqueues a host service's completed run in the same queue as Instance runs.
pub(super) fn enqueue_host(
    settings: &Settings,
    id: &str,
    content: &str,
    enabled: &str,
    active: &str,
) -> Result<(), String> {
    let line = format!("{id} {} {enabled} {active}", content.trim());
    let Some(mut ended) = parse_in("", "node", None, &line) else {
        return Err("invalid Node Schedule run record".into());
    };
    if enabled == "-" || active == "-" {
        ended.run.timer_state = None;
    }
    enqueue(&queue(settings), &ended)
}

/// The Incus calls that move a stopped release's records into the queue.
trait Backend {
    fn timer_states(
        &self,
        project: &str,
        container: &str,
        units: &[String],
    ) -> Result<BTreeMap<String, ScheduleTimerState>, String>;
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

fn timer_states(output: &str) -> BTreeMap<String, ScheduleTimerState> {
    output
        .split("\n\n")
        .filter_map(|unit| {
            let fields = unit
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect::<BTreeMap<_, _>>();
            let id = fields.get("Id")?;
            let enabled = fields.get("UnitFileState")?;
            let active = fields.get("ActiveState")?;
            if enabled.is_empty() || active.is_empty() {
                return None;
            }
            Some(((*id).to_owned(), observed_timer_state(enabled, active)))
        })
        .collect()
}

impl Backend for Incus {
    fn timer_states(
        &self,
        project: &str,
        container: &str,
        units: &[String],
    ) -> Result<BTreeMap<String, ScheduleTimerState>, String> {
        let argv = [
            "systemctl",
            "show",
            "--property=Id,UnitFileState,ActiveState",
            "--",
        ]
        .map(str::to_owned)
        .into_iter()
        .chain(units.iter().cloned())
        .collect::<Vec<_>>();
        let output = self
            .0
            .exec(
                project,
                container,
                &LocalCommand {
                    argv: &argv,
                    uid: 0,
                    gid: 0,
                    cwd: "/",
                    stdin: None,
                    max_output: MAX_REPORT_LINES * 256,
                },
                deadline(),
            )
            .map_err(|error| error.code.to_owned())?;
        let output = String::from_utf8_lossy(&output.stdout);
        Ok(timer_states(&output))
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

fn queue(s: &Settings) -> PathBuf {
    PathBuf::from(s.lib()).join("agent/schedule-runs")
}

/// The runs the node holds for the Hub.
pub fn pending(s: &Settings) -> Result<Vec<Ended>, String> {
    read_queue(&queue(s))
}

pub(crate) fn read_queue(queue: &Path) -> Result<Vec<Ended>, String> {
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
                record: String::new(),
                run,
                queued_at: Some(path),
            }),
            Err(error) => tracing::warn!(%error, "read queued Schedule run"),
        }
    }
    Ok(queued)
}

/// Writes one run into the queue, durably, before anything that holds it elsewhere lets it go. The same run sent twice
/// lands in the same file.
fn enqueue(queue: &Path, ended: &Ended) -> Result<(), String> {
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
    // A run by hand and one from the timer may end in the same second.
    let name = format!(
        "{}-{}-{}-{}.json",
        ended.container,
        ended.run.schedule_id,
        ended.run.finished_at.timestamp(),
        ended
            .run
            .trigger
            .map_or("unknown", ScheduleRunTrigger::as_str)
    );
    let bytes = serde_json::to_vec(&ended.run).map_err(|error| error.to_string())?;
    orbit_host::file_publish(
        &queue.join(name),
        &bytes,
        orbit_host::FileMode {
            owner: None,
            mode: 0o600,
        },
    )
    .map_err(|error| format!("queue Schedule run: {error}"))
}

/// Moves the final Schedule records of a stopped release into the node's durable queue: those `ExecStopPost` wrote and
/// those its reporter held.
pub fn drain_stopped(
    ctx: &crate::executor::Context,
    settings: &Settings,
    project: &str,
    container: &str,
    id: u64,
    live: Option<&str>,
) -> Result<(), String> {
    let result = drain_with(
        &Incus::default(),
        settings,
        &queue(settings),
        project,
        container,
        id,
        live,
    );
    // A later file read can fail after earlier records have already reached the queue.
    if !matches!(result, Ok(0)) {
        ctx.schedule_runs_queued.notify_one();
    }
    result.map(|_| ())
}

fn drain_with(
    backend: &dyn Backend,
    s: &Settings,
    queue: &Path,
    project: &str,
    container: &str,
    id: u64,
    live: Option<&str>,
) -> Result<usize, String> {
    let mut found = Vec::new();
    for folder in [folder(&s.prefix), held_folder(&s.prefix)] {
        for entry in backend.list_files(project, container, &folder)? {
            if spec::valid_id(&entry) {
                found.push((format!("{folder}/{entry}"), entry));
            }
        }
    }
    if found.is_empty() {
        return Ok(0);
    }
    let timer_name = |entry: &str| format!("{}-schedule-{entry}.timer", s.prefix);
    let units = found
        .iter()
        .map(|(_, entry)| timer_name(entry.as_str()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let states = live
        .and_then(|live| backend.timer_states(project, live, &units).ok())
        .unwrap_or_default();
    let mut count = 0;
    for (path, entry) in found {
        let Some(content) = backend.read_file(project, container, &path)? else {
            continue;
        };
        let line = format!("{entry} {} - -", content.trim());
        let Some(mut record) = parse_in(project, container, Some(id), &line) else {
            continue;
        };
        record.run.timer_state = states.get(&timer_name(&entry)).copied();
        enqueue(queue, &record)?;
        backend.delete_file(project, container, &path)?;
        count += 1;
    }
    Ok(count)
}

/// Removes a queued run once the Hub holds it.
pub fn acknowledge(ended: &Ended) -> Result<(), String> {
    let Some(path) = &ended.queued_at else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove queued Schedule run: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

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
        assert_eq!(ok.run.instance_id, Some(7));
        assert_eq!(ok.run.schedule_id, ID);
        assert_eq!(ok.run.finished_at.timestamp(), 1_765_000_000);
        assert_eq!(ok.run.status, ScheduleRunStatus::Success);
        assert_eq!(ok.run.exit_code, Some(0));
        assert_eq!(ok.run.timer_state, Some(ScheduleTimerState::Enabled));

        let failed = parse(
            7,
            &format!("{ID} 1765000000 exit-code exited 3 disabled inactive"),
        )
        .unwrap();
        assert_eq!(failed.run.status, ScheduleRunStatus::Error);
        assert_eq!(failed.run.result, "exit-code");
        assert_eq!(failed.run.exit_code, Some(3));
        assert_eq!(failed.run.timer_state, Some(ScheduleTimerState::Disabled));

        // The start and what started it.
        assert_eq!((ok.run.started_at, ok.run.trigger), (None, None));
        for (word, trigger) in [
            ("timer", ScheduleRunTrigger::Timer),
            ("manual", ScheduleRunTrigger::Manual),
        ] {
            let record = format!("1765000300 success exited 0 1765000000 {word}");
            let run = parse(7, &format!("{ID} {record} enabled active")).unwrap();
            assert_eq!(run.record, record);
            assert_eq!(run.run.started_at.unwrap().timestamp(), 1_765_000_000);
            assert_eq!(run.run.finished_at.timestamp(), 1_765_000_300);
            assert_eq!(run.run.trigger, Some(trigger));
        }

        // A signal or the timeout ends the run without an exit status.
        let killed = parse(
            7,
            &format!("{ID} 1765000000 timeout killed TERM enabled inactive"),
        )
        .unwrap();
        assert_eq!(killed.run.status, ScheduleRunStatus::Error);
        assert_eq!(killed.run.exit_code, None);
        assert_eq!(killed.run.timer_state, Some(ScheduleTimerState::Disabled));

        for bad in [
            format!("{ID} 1765000000 success exited 0 enabled"),
            "not-a-uuid 1765000000 success exited 0 enabled active".to_owned(),
            format!("{ID} soon success exited 0 enabled active"),
            format!("{ID} 1765000000 suc;cess exited 0 enabled active"),
            format!("{ID} 1765000000 success exited 0 soon timer enabled active"),
            format!("{ID} 1765000000 success exited 0 1765000000 cron enabled active"),
            String::new(),
        ] {
            assert_eq!(parse(7, &bad), None, "{bad}");
        }
    }

    /// Only a top-level Instance container cgroup of this node's two projects names a caller.
    #[test]
    fn the_caller_is_a_development_or_release_container_of_the_node() {
        let s = crate::executor::tests::ctx().roles;
        let dev = instances::project(&s, Flavor::Development);
        let prod = instances::project(&s, Flavor::Production);
        assert_eq!(
            caller(&s, &format!("lxc.payload.{dev}_instance-42")),
            Some(Caller {
                project: dev.clone(),
                container: "instance-42".into(),
                instance_id: 42,
            })
        );
        assert_eq!(
            caller(&s, &format!("lxc.payload.{prod}_instance-7-abcdef012345")),
            Some(Caller {
                project: prod.clone(),
                container: "instance-7-abcdef012345".into(),
                instance_id: 7,
            })
        );
        for root in [
            format!("lxc.payload.{dev}_instance-042"),
            format!("lxc.payload.{dev}_instance-0"),
            format!("lxc.payload.{dev}_instance-4-abcdef012345"),
            format!("lxc.payload.{prod}_instance-7"),
            format!("lxc.payload.{prod}_prepare-instance-7"),
            format!("lxc.payload.{prod}_instance-7-ABCDEF012345"),
            "lxc.payload.other_instance-42".to_owned(),
            "user.slice".to_owned(),
        ] {
            assert_eq!(caller(&s, &root), None, "{root}");
        }
    }

    /// On a nested-fleet node a development container of the nested project is a caller too; elsewhere it is not.
    #[test]
    fn a_nested_instance_is_a_caller_only_where_the_node_hosts_nested_fleets() {
        let mut s = crate::executor::tests::ctx().roles;
        let nested = instances::nested_project(&s);
        let root = format!("lxc.payload.{nested}_instance-42");
        assert_eq!(caller(&s, &root), None);
        s.role_settings = Some(orbit_proto::RoleSettings {
            nested_fleet: Some(true),
            ..orbit_proto::RoleSettings::default()
        });
        assert_eq!(
            caller(&s, &root),
            Some(Caller {
                project: nested,
                container: "instance-42".into(),
                instance_id: 42,
            })
        );
    }

    /// A report's valid runs go into the queue under the caller's Instance; the answer names exactly those, so the guest
    /// deletes only what the node holds. Success, failure with its exit code, and a signal each keep their result.
    #[test]
    fn a_report_queues_each_valid_run_and_answers_what_it_holds() {
        let queue = tempfile::tempdir().expect("queue");
        let caller = Caller {
            project: "orbit-instances".into(),
            container: "instance-9".into(),
            instance_id: 9,
        };
        let report = format!(
            "{ID} 1765000000 success exited 0 enabled active\n\
             {OTHER} 1765000060 exit-code exited 3 enabled active\n\
             garbage line\n"
        );
        let held = accept_in(queue.path(), &caller, &report).expect("accept");
        assert_eq!(
            held,
            format!("{ID} 1765000000 success exited 0\n{OTHER} 1765000060 exit-code exited 3\n")
        );
        let mut queued = read_queue(queue.path()).expect("queue");
        queued.sort_by_key(|a| a.run.finished_at);
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[0].run.instance_id, Some(9));
        assert_eq!(queued[0].run.status, ScheduleRunStatus::Success);
        assert_eq!(queued[0].run.exit_code, Some(0));
        assert_eq!(queued[1].run.status, ScheduleRunStatus::Error);
        assert_eq!(queued[1].run.exit_code, Some(3));
        assert_eq!(queued[1].run.timer_state, Some(ScheduleTimerState::Enabled));
        // The same run again lands in the same file.
        accept_in(queue.path(), &caller, &report).expect("accept again");
        assert_eq!(read_queue(queue.path()).expect("queue").len(), 2);
        for ended in &queued {
            acknowledge(ended).expect("acknowledge");
        }
        assert!(read_queue(queue.path()).expect("queue").is_empty());
    }

    #[test]
    fn only_valid_release_containers_are_matched() {
        assert_eq!(release_instance_id("instance-7-aaaaaaaaaaaa"), Some(7));
        assert_eq!(release_instance_id("prepare-instance-7"), None);
        assert_eq!(release_instance_id("instance-7-zzzzzzzzzzzz"), None);
    }

    #[derive(Default)]
    struct FakeBackend {
        /// `(project, container) -> path -> content`
        files: RefCell<HashMap<(String, String), HashMap<String, String>>>,
        timer_reads: RefCell<Vec<Vec<String>>>,
        timer_output: String,
    }

    impl Backend for FakeBackend {
        fn timer_states(
            &self,
            _: &str,
            _: &str,
            units: &[String],
        ) -> Result<BTreeMap<String, ScheduleTimerState>, String> {
            self.timer_reads.borrow_mut().push(units.to_vec());
            Ok(timer_states(&self.timer_output))
        }

        fn list_files(
            &self,
            project: &str,
            container: &str,
            dir: &str,
        ) -> Result<Vec<String>, String> {
            let files = self.files.borrow();
            let mut names: Vec<String> = files
                .get(&(project.to_owned(), container.to_owned()))
                .map(|m| {
                    m.keys()
                        .filter_map(|path| path.strip_prefix(&format!("{dir}/")))
                        .map(str::to_owned)
                        .collect()
                })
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
            Ok(self
                .files
                .borrow()
                .get(&(project.to_owned(), container.to_owned()))
                .and_then(|m| m.get(path))
                .cloned())
        }

        fn delete_file(&self, project: &str, container: &str, path: &str) -> Result<(), String> {
            if let Some(map) = self
                .files
                .borrow_mut()
                .get_mut(&(project.to_owned(), container.to_owned()))
            {
                map.remove(path);
            }
            Ok(())
        }
    }

    /// A parked release's written and held records go into the queue, where they stay until acknowledged.
    #[test]
    fn a_stopped_release_queues_its_runs_until_the_hub_acknowledges_them() {
        let s = crate::executor::tests::ctx().roles;
        let prod = instances::project(&s, Flavor::Production);
        let parked = "instance-7-bbbbbbbbbbbb";
        let (runs, held) = (folder(&s.prefix), held_folder(&s.prefix));
        let backend = FakeBackend {
            timer_output: format!(
                "Id=orbit-schedule-{ID}.timer\nActiveState=inactive\nUnitFileState=\n\nId=orbit-schedule-{OTHER}.timer\nActiveState=active\nUnitFileState=enabled\n"
            ),
            ..Default::default()
        };
        backend.files.borrow_mut().insert(
            (prod.clone(), parked.into()),
            HashMap::from([
                (
                    format!("{runs}/{OTHER}"),
                    "1765000100 exit-code exited 2".into(),
                ),
                (format!("{runs}/.{OTHER}"), "partial".into()),
                (
                    format!("{held}/{ID}"),
                    "1765000050 success exited 0 1765000040 timer".into(),
                ),
            ]),
        );
        let pending = tempfile::tempdir().expect("queue directory");
        drain_with(
            &backend,
            &s,
            pending.path(),
            &prod,
            parked,
            7,
            Some("instance-7-aaaaaaaaaaaa"),
        )
        .expect("queue parked runs");
        assert_eq!(
            *backend.timer_reads.borrow(),
            [vec![
                format!("orbit-schedule-{ID}.timer"),
                format!("orbit-schedule-{OTHER}.timer")
            ]]
        );
        let mut queued = read_queue(pending.path()).expect("durable runs");
        queued.sort_by_key(|a| a.run.finished_at);
        assert_eq!(queued.len(), 2, "only complete runs are queued");
        assert_eq!(queued[0].run.schedule_id, ID);
        assert_eq!(queued[0].run.status, ScheduleRunStatus::Success);
        assert_eq!(queued[0].run.timer_state, None);
        assert_eq!(queued[0].run.trigger, Some(ScheduleRunTrigger::Timer));
        assert_eq!(queued[1].run.schedule_id, OTHER);
        assert_eq!(queued[1].run.instance_id, Some(7));
        assert_eq!(queued[1].run.exit_code, Some(2));
        assert_eq!(queued[1].run.timer_state, Some(ScheduleTimerState::Enabled));
        let left = backend.files.borrow()[&(prod.clone(), parked.into())].clone();
        assert_eq!(
            left.keys().collect::<Vec<_>>(),
            [&format!("{runs}/.{OTHER}")]
        );
        for ended in &queued {
            acknowledge(ended).unwrap();
        }
        assert!(read_queue(pending.path()).unwrap().is_empty());
    }
}
