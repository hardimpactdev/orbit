//! The records of ended Schedule runs in the node's Instance containers (both development
//! Instances and production release containers).
//!
//! Each Schedule's `ExecStopPost` records how a run ended in the guest's runs folder ([`folder`]). The guest's reporter
//! ([`super::reporter`]) sends the records to the agent's socket as they land; the agent identifies the container by the
//! caller's cgroup ([`caller`]) and keeps each run in a durable queue on the node ([`accept`]) until the Gateway
//! acknowledges it. The agent never reads a container on a schedule. Stopping a release moves the records it still holds
//! into the same queue ([`drain_stopped`]).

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

/// How long one container file call may take.
const SECS: u64 = 30;
/// The most run lines one report may carry: one per Schedule of the container.
pub const MAX_REPORT_LINES: usize = 1000;

/// Prints `<is-enabled> <is-active>` for timer `$1`.
const TIMER_STATE: &str = r#"e=$(systemctl is-enabled -- "$1" 2>/dev/null)
a=$(systemctl is-active -- "$1" 2>/dev/null)
echo "${e:--} ${a:--}""#;

/// The folder of the run records in a container whose names start with `prefix`. `ExecStopPost` writes here.
pub fn folder(prefix: &str) -> String {
    format!("/var/lib/{prefix}/schedule-runs")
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
    /// The record's text, `<unix seconds> <SERVICE_RESULT> <EXIT_CODE> <EXIT_STATUS>`.
    pub record: String,
    pub run: ScheduleRun,
    queued_at: Option<PathBuf>,
}

/// Parses one line `<id> <record> <is-enabled> <is-active>`. Answers `None` for a line that is not a whole, valid record.
#[cfg(test)]
pub fn parse(instance_id: u64, line: &str) -> Option<Ended> {
    parse_in("", "", instance_id, line)
}

fn parse_in(project: &str, container: &str, instance_id: u64, line: &str) -> Option<Ended> {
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
    let (project, container, instance_id) =
        if let Some(container) = root.strip_prefix(&format!("lxc.payload.{dev}_")) {
            let id: u64 = container.strip_prefix("instance-")?.parse().ok()?;
            (id > 0 && container == instance::container_name(id)).then_some(())?;
            (dev, container, id)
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
        let Some(ended) = parse_in(&caller.project, &caller.container, caller.instance_id, line)
        else {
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

/// The Incus calls that move a stopped release's records into the queue. Fakeable in unit tests.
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

fn queue(s: &Settings) -> PathBuf {
    PathBuf::from(s.lib()).join("agent/schedule-runs")
}

/// The runs the node holds for the Gateway.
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
    let name = format!(
        "{}-{}-{}.json",
        ended.container,
        ended.run.schedule_id,
        ended.run.finished_at.timestamp()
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
    let mut found = Vec::new();
    for folder in [folder(&s.prefix), held_folder(&s.prefix)] {
        for entry in backend.list_files(project, container, &folder)? {
            if spec::valid_id(&entry) {
                found.push((format!("{folder}/{entry}"), entry));
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let live = backend.list(project).ok().and_then(|list| {
        release_containers(&list)
            .into_iter()
            .find(|(instance, _, running)| *instance == id && *running)
            .map(|(_, name, _)| name)
    });
    for (path, entry) in found {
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
        let Some(record) = parse_in(project, container, id, &line) else {
            continue;
        };
        enqueue(queue, &record)?;
        backend.delete_file(project, container, &path)?;
    }
    Ok(())
}

/// Removes a queued run once the Gateway holds it.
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
        assert_eq!(queued[0].run.instance_id, 9);
        assert_eq!(queued[0].run.status, ScheduleRunStatus::Success);
        assert_eq!(queued[0].run.exit_code, Some(0));
        assert_eq!(queued[1].run.status, ScheduleRunStatus::Error);
        assert_eq!(queued[1].run.exit_code, Some(3));
        assert_eq!(queued[1].run.timer_state, "enabled");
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
        /// `(project, container) -> path -> content`
        files: RefCell<HashMap<(String, String), HashMap<String, String>>>,
        /// `(project, container) -> timer_unit -> "enabled active" | "disabled inactive"`
        timers: HashMap<(String, String), HashMap<String, String>>,
    }

    impl Backend for FakeBackend {
        fn list(&self, project: &str) -> Result<String, String> {
            self.lists
                .get(project)
                .cloned()
                .unwrap_or_else(|| Err(format!("project {project} missing")))
        }

        fn exec(&self, project: &str, container: &str, argv: &[&str]) -> Result<String, String> {
            if argv.get(2).copied() != Some(TIMER_STATE) {
                return Err(format!("unexpected exec: {argv:?}"));
            }
            let unit = argv.get(4).copied().unwrap_or_default();
            Ok(self
                .timers
                .get(&(project.to_owned(), container.to_owned()))
                .and_then(|t| t.get(unit))
                .cloned()
                .unwrap_or_else(|| "disabled inactive".into()))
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

    /// A parked release's written and held records go into the queue with the live release's timer state, its partial
    /// record stays, and the queue keeps them until the Gateway acknowledges them.
    #[test]
    fn a_stopped_release_queues_its_runs_until_the_gateway_acknowledges_them() {
        let s = crate::executor::tests::ctx().roles;
        let prod = instances::project(&s, Flavor::Production);
        let live = "instance-7-aaaaaaaaaaaa";
        let parked = "instance-7-bbbbbbbbbbbb";
        let (runs, held) = (folder(&s.prefix), held_folder(&s.prefix));
        let mut backend = FakeBackend::default();
        backend.lists.insert(
            prod.clone(),
            Ok(format!(
                "prepare-instance-7,RUNNING\n{live},RUNNING\n{parked},STOPPED\n"
            )),
        );
        backend.files.borrow_mut().insert(
            (prod.clone(), parked.into()),
            HashMap::from([
                (
                    format!("{runs}/{OTHER}"),
                    "1765000100 exit-code exited 2".into(),
                ),
                (format!("{runs}/.{OTHER}"), "partial".into()),
                (format!("{held}/{ID}"), "1765000050 success exited 0".into()),
            ]),
        );
        backend.timers.insert(
            (prod.clone(), live.into()),
            HashMap::from([(
                format!("orbit-schedule-{OTHER}.timer"),
                "enabled active".into(),
            )]),
        );

        let pending = tempfile::tempdir().expect("queue directory");
        drain_with(&backend, &s, pending.path(), &prod, parked, 7).expect("queue parked runs");
        let mut queued = read_queue(pending.path()).expect("durable runs");
        queued.sort_by_key(|a| a.run.finished_at);
        assert_eq!(queued.len(), 2, "only complete runs are queued");
        assert_eq!(queued[0].run.schedule_id, ID);
        assert_eq!(queued[0].run.status, ScheduleRunStatus::Success);
        assert_eq!(queued[0].run.timer_state, "disabled");
        assert_eq!(queued[1].run.schedule_id, OTHER);
        assert_eq!(queued[1].run.instance_id, 7);
        assert_eq!(queued[1].run.exit_code, Some(2));
        // The live release holds the enabled timer even though the run came from the parked release.
        assert_eq!(queued[1].run.timer_state, "enabled");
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
